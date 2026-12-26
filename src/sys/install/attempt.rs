//! A hub-started update outlives its caller. Its private request becomes the completed
//! receipt by one atomic rename. Only the attempt ID travels on systemd's command line.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sys::{fs, unique_stem};

pub(crate) const ENV: &str = "CATALY_UPDATE_ATTEMPT";

const FILE_MAX: u64 = 512 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Request {
    Owner(String),
    Auto(String),
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Attempt {
    pub(crate) request: Request,
    pub(crate) result: Option<Completion>,
}

/// Only the hub during a Core handoff needs this field. The 0.3.0 updater reads
/// the ordinary Attempt and drops the extra field when publishing its result.
#[derive(Serialize, Deserialize)]
struct CoreHandoff {
    #[serde(flatten)]
    attempt: Attempt,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    core_settings_migrated: bool,
}

/// IR req. 34. Text is already localized and masked by the CLI, for display only.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Completion {
    Done,
    Held,
    SwitchedBack(String),
    NeedsAttention(String),
}

impl Completion {
    /// Only failures which may have switched the installation need a post-restart notice.
    pub(crate) fn failure(&self) -> Option<&str> {
        match self {
            Self::Done | Self::Held => None,
            Self::SwitchedBack(text) | Self::NeedsAttention(text) => Some(text),
        }
    }
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit() || b == b'-')
}

pub(crate) fn directory(log: &Path) -> PathBuf {
    log.with_extension("results")
}

pub(crate) fn start(log: &Path, request: Request) -> Result<String, String> {
    let dir = directory(log);
    fs::ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    let id = format!("{}-{}", std::process::id(), unique_stem());
    let bytes = serde_json::to_vec(&Attempt {
        request,
        result: None,
    })
    .map_err(|e| e.to_string())?;
    fs::create_atomic(&dir.join(format!("{id}.json")), &bytes).map_err(|e| e.to_string())?;
    Ok(id)
}

pub(crate) fn read(path: &Path) -> Result<Option<Attempt>, String> {
    fs::read_private(path, FILE_MAX)
        .map_err(|e| e.to_string())?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())))
        .transpose()
}

/// Run under the hub lock, before the updater can receive a successful status.
pub(super) fn migrate_core_settings(
    path: &Path,
    running: &str,
    config: &Path,
) -> Result<(), String> {
    use crate::config::file;

    let before = file::snapshot_bounded(path, FILE_MAX)?;
    let Some(bytes) = &before.bytes else {
        return Ok(());
    };
    let mut handoff: CoreHandoff =
        serde_json::from_slice(bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    if handoff.core_settings_migrated
        || handoff.attempt.result.is_some()
        || !matches!(&handoff.attempt.request, Request::Auto(version) if version == running)
    {
        return Ok(());
    }
    file::preserve_core_settings(config)?;
    // A crash before this write retries the same idempotent edit. Afterwards, even
    // a restart before finish must respect new opt-ins. Never replace a changed receipt.
    handoff.core_settings_migrated = true;
    let bytes = serde_json::to_vec(&handoff).map_err(|e| e.to_string())?;
    file::publish_in_place(path, &before, &bytes)
}

pub(crate) fn finish(log: &Path, id: &str, result: Completion) -> Result<(), String> {
    if !valid_id(id) {
        return Err("invalid update attempt ID".into());
    }
    let dir = directory(log);
    fs::check_private_dir(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{id}.json"));
    let Some(mut attempt) = read(&path)?.filter(|a| a.result.is_none()) else {
        return Err(format!("{} is not a pending update", path.display()));
    };
    attempt.result = Some(result);
    let bytes = serde_json::to_vec(&attempt).map_err(|e| e.to_string())?;
    fs::write_atomic(&path, &bytes).map_err(|e| e.to_string())
}
