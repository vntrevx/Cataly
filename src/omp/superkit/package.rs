//! Install a verified archive without replacing any directory a running OMP may read.

use std::collections::BTreeSet;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::fs::{self, File};
#[cfg(windows)]
use std::io::SeekFrom;
use std::io::{self, Read, Seek};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use omp_rpc::{AvailableCommandsUpdateEvent, SlashCommandSource};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::config::sha256_hex;
use crate::sys::command::{self, Finished, Output, Spec};
use crate::sys::fs::{check_private_dir, create_atomic, ensure_private_dir, read_private};
use crate::sys::release::Version;

pub(super) const ARCHIVE_MAX: u64 = 8 * 1024 * 1024;
pub(super) const LICENSE_MAX: u64 = 8 * 1024;
// SHA-256 of the MIT permission, condition and warranty paragraphs as added immediately after
// v0.5.4. Only the copyright lines above them may change; other terms need a Cataly review.
const MIT_TERMS: &str = "f9c4c77baa3828004ee54b8a4f2db2e88ed44a6237a493965bf551fac0fcb62d";
const UNPACKED_MAX: u64 = 64 * 1024 * 1024;
const ENTRIES_MAX: usize = 4096;
const POINTER_MAX: u64 = 4096;
const IO_CAP: u64 = 2 * 1024 * 1024;
const FRONTEND_REFS: &str = "skills/frontend/references/";

#[derive(Debug)]
pub(crate) struct Package {
    pub(crate) path: PathBuf,
    pub(crate) id: String,
    pub(crate) tag: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Revision {
    pub(super) tag: String,
    pub(super) commit: String,
    pub(super) digest: String,
}

pub(super) fn hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn version(tag: &str) -> Option<Version> {
    let v = Version::parse(tag.strip_prefix('v')?)?;
    (v.stable() && tag == format!("v{v}")).then_some(v)
}

/// The exact MIT text with one or more `Copyright (c) <year[-year]> <holder>` lines.
fn mit(license: &[u8]) -> bool {
    if license.len() as u64 > LICENSE_MAX {
        return false;
    }
    let Some(text) = license
        .strip_prefix(b"MIT License\n\n")
        .and_then(|rest| std::str::from_utf8(rest).ok())
    else {
        return false;
    };
    let Some((notices, terms)) = text.split_once("\n\n") else {
        return false;
    };
    notices.split('\n').all(copyright) && sha256_hex(terms.as_bytes()) == MIT_TERMS
}

fn copyright(line: &str) -> bool {
    let Some((years, holder)) = line
        .strip_prefix("Copyright (c) ")
        .and_then(|rest| rest.split_once(' '))
    else {
        return false;
    };
    let year = |y: &str| y.len() == 4 && y.bytes().all(|b| b.is_ascii_digit());
    let years = match years.split_once('-') {
        Some((from, to)) => year(from) && year(to),
        None => year(years),
    };
    years && !holder.is_empty() && holder.trim() == holder && !holder.chars().any(char::is_control)
}

fn verified_path(root: &Path, id: &str) -> Result<PathBuf, String> {
    if !hex(id, 64) {
        return Err("invalid Superkit archive digest".into());
    }
    Ok(root.join(id))
}

fn installed(root: &Path, id: &str) -> Result<Option<Package>, String> {
    let dir = verified_path(root, id)?;
    match fs::symlink_metadata(&dir) {
        Ok(_) => check_private_dir(&dir).map_err(|e| e.to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    let path = dir.join("omp-superkit");
    let archive = dir.join("package.zip");
    let license = dir.join("LICENSE");
    #[cfg(unix)]
    if !path.join("index.ts").is_file() || !archive.is_file() || !license.is_file() {
        return Err("managed Superkit cache is incomplete".into());
    }
    #[cfg(windows)]
    {
        check_private_dir(&path).map_err(|e| e.to_string())?;
        for member in [path.join("index.ts"), archive, license] {
            if crate::sys::fs::open_checked_private(&member)
                .map_err(|e| e.to_string())?
                .is_none()
            {
                return Err("managed Superkit cache is incomplete".into());
            }
        }
    }
    Ok(Some(Package {
        tag: manifest(&path)?,
        path,
        id: id.into(),
    }))
}

pub(super) fn active(root: &Path) -> Result<Option<(Revision, Package)>, String> {
    let Some(bytes) =
        read_private(&root.join("active.json"), POINTER_MAX).map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let revision: Revision = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if version(&revision.tag).is_none() || !hex(&revision.commit, 40) {
        return Err("invalid active Superkit release identity".into());
    }
    let package = installed(root, &revision.digest)?.ok_or("active Superkit package is missing")?;
    check_provenance(root, &package, &revision)?;
    Ok(Some((revision, package)))
}

fn provenance(root: &Path, package: &Package) -> Result<Revision, String> {
    let dir = verified_path(root, &package.id)?;
    let record =
        read_private(&dir.join("provenance.json"), POINTER_MAX).map_err(|e| e.to_string())?;
    let revision: Revision = if let Some(record) = record {
        serde_json::from_slice(&record).map_err(|e| e.to_string())?
    } else {
        // Older versions also verified and cached this exact compiled-in archive.
        let seed = super::release::seed_revision();
        if package.tag != seed.tag || package.id != seed.digest {
            return Err("managed Superkit cache has no verified release provenance".into());
        }
        seed
    };
    if revision.tag != package.tag || revision.digest != package.id || !hex(&revision.commit, 40) {
        return Err("managed Superkit cache has different release provenance".into());
    }
    Ok(revision)
}

fn check_provenance(root: &Path, package: &Package, expected: &Revision) -> Result<(), String> {
    if provenance(root, package)? != *expected {
        return Err("managed Superkit cache does not match the pinned release".into());
    }
    Ok(())
}

// A cache can contain several installed revisions and no active pointer (worker).
// Never authorize a directory by its digest-shaped name alone.
#[cfg(windows)]
pub(crate) fn purge_active(root: &Path) -> Result<Option<Vec<u8>>, String> {
    active(root)?
        .map(|(revision, _)| serde_json::to_vec(&revision).map_err(|e| e.to_string()))
        .transpose()
}

/// Expected paths and file hashes for a single immutable installation. The caller walks
/// actual entries under directory pins; no path from the archive is a deletion target.
#[cfg(windows)]
pub(crate) struct PurgeInventory {
    dir: PathBuf,
    entries: std::collections::BTreeMap<PathBuf, Option<String>>,
}

#[cfg(windows)]
impl PurgeInventory {
    pub(crate) fn directory(&self, path: &Path) -> bool {
        matches!(self.entries.get(path), Some(None))
    }

    pub(crate) fn matches_file(&self, path: &Path) -> Result<bool, String> {
        if let Some(Some(digest)) = self.entries.get(path) {
            return Ok(sha256_hex(&read_runtime(path)?) == *digest);
        }
        if path.parent() == Some(self.dir.as_path())
            && path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix("probe-"))
                .is_some_and(|id| hex(id, 64))
        {
            return receipt_ok(Some(path));
        }
        Ok(false)
    }
}

#[cfg(windows)]
pub(crate) fn purge_inventory(root: &Path, id: &str) -> Result<PurgeInventory, String> {
    let package = installed(root, id)?.ok_or("missing Superkit package")?;
    let revision = provenance(root, &package)?;
    let dir = root.join(id);
    let read = |name: &str, limit| {
        read_private(&dir.join(name), limit)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("missing Superkit {name}"))
    };
    let license = read("LICENSE", LICENSE_MAX)?;
    let bytes = read("package.zip", ARCHIVE_MAX)?;
    if !mit(&license) || sha256_hex(&bytes) != id {
        return Err("unrecognized Superkit licence or archive".into());
    }
    let mut entries = std::collections::BTreeMap::new();
    entries.insert(dir.join("package.zip"), Some(id.to_owned()));
    let license_digest = sha256_hex(&license);
    entries.insert(dir.join("LICENSE"), Some(license_digest.clone()));
    let record = serde_json::to_vec(&revision).map_err(|e| e.to_string())?;
    entries.insert(dir.join("provenance.json"), Some(sha256_hex(&record)));
    // install() supplies this copy if the archive doesn't contain it.
    entries.insert(package.path.join("LICENSE"), Some(license_digest));
    let mut zip = zip::ZipArchive::new(io::Cursor::new(bytes)).map_err(|e| e.to_string())?;
    if !(1..=ENTRIES_MAX).contains(&zip.len()) {
        return Err("invalid Superkit ZIP member count".into());
    }
    let mut remaining = UNPACKED_MAX;
    let mut contents = Vec::new();
    for index in 0..zip.len() {
        let member = zip.by_index(index).map_err(|e| e.to_string())?;
        let name = member.name().map_err(|e| e.to_string())?;
        let canonical = member_path(&name).ok_or("invalid Superkit ZIP member")?;
        let path = dir.join(canonical);
        for parent in path.ancestors().skip(1).take_while(|p| *p != dir) {
            if entries.contains_key(parent) {
                break;
            }
            entries.insert(parent.to_owned(), None);
        }
        let digest = if member.is_dir() {
            None
        } else {
            contents.clear();
            let size = member
                .take(remaining + 1)
                .read_to_end(&mut contents)
                .map_err(|e| e.to_string())?;
            remaining = remaining
                .checked_sub(size as u64)
                .ok_or("oversized Superkit ZIP")?;
            Some(sha256_hex(&contents))
        };
        entries.insert(path, digest);
    }
    Ok(PurgeInventory { dir, entries })
}

struct Stage(PathBuf);

impl Stage {
    fn new(root: &Path) -> Result<Self, String> {
        #[cfg(unix)]
        use std::os::unix::fs::DirBuilderExt as _;

        ensure_private_dir(root).map_err(|e| e.to_string())?;
        let path = root.join(format!(".stage-{}", crate::host::random_hex(16)));
        #[cfg(unix)]
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| e.to_string())?;
        #[cfg(windows)]
        crate::sys::fs::create_private_dir(&path).map_err(|e| e.to_string())?;
        Ok(Self(path))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) struct SessionProbe {
    pub(super) deadline: Instant,
    pub(super) cancel: watch::Receiver<bool>,
}

async fn captured(
    argv: &[String],
    cwd: &Path,
    env: &[(&str, &str)],
    session: Option<SessionProbe>,
) -> Result<Finished, String> {
    let (timeout, cancel) = match session {
        Some(probe) if *probe.cancel.borrow() => {
            return Err("managed Superkit verification cancelled".into());
        }
        Some(probe) => (
            probe.deadline.saturating_duration_since(Instant::now()),
            Some(probe.cancel),
        ),
        None => (Duration::from_secs(15), None),
    };
    if timeout.is_zero() {
        return Err("managed Superkit verification timed out".into());
    }
    // The command, not an outer timeout, owns its child through termination and pipe drain.
    let child = command::spawn(&Spec {
        argv,
        cwd: Some(cwd),
        env,
        timeout,
        kill_grace: Duration::from_secs(1),
        output_cap: IO_CAP,
        output: Output::Capture,
    })
    .map_err(|e| e.to_string())?;
    let result = child.wait(cancel).await;
    if result.timed_out {
        return Err("managed Superkit verification timed out".into());
    }
    if !result.success() || result.truncated {
        return Err(format!(
            "Superkit preparation command failed ({:?}): {}",
            result.exit,
            String::from_utf8_lossy(&result.stderr)
                .lines()
                .next()
                .unwrap_or_default()
        ));
    }
    Ok(result)
}

/// Only create regular files and directories under the official wrapper, with one disk-write budget
/// shared by every member. Declared ZIP sizes are only consistency checks, never the budget.
fn extract_zip(root: &Path, input: impl Read + Seek, limit: u64) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(input).map_err(|e| e.to_string())?;
    if !(1..=ENTRIES_MAX).contains(&archive.len()) {
        return Err("invalid Superkit ZIP member count".into());
    }
    archive
        .validate_header_consistency()
        .map_err(|e| e.to_string())?;
    let mut names = BTreeSet::new();
    let mut remaining = limit;
    for index in 0..archive.len() {
        let mut member = archive.by_index(index).map_err(|e| e.to_string())?;
        let name = member.name().map_err(|e| e.to_string())?;
        let directory = member.is_dir();
        let mode = member.unix_mode().unwrap_or_default();
        let kind = mode & 0o170_000;
        let canonical = member_path(&name)
            .filter(|p| names.insert(p.to_ascii_lowercase()))
            .ok_or_else(|| format!("unsafe or duplicate Superkit ZIP member: {name}"))?;
        let path = root.join(canonical);
        if directory && matches!(kind, 0 | 0o040_000) && member.size() == 0 {
            member_dir(&path)?;
            continue;
        }
        if directory || !matches!(kind, 0 | 0o100_000) {
            return Err(format!("unsafe or duplicate Superkit ZIP member: {name}"));
        }
        // Windows has no Unix execute bit to inspect after extraction. Check the original
        // member mode instead, before the source verifier trusts the generated data layout.
        #[cfg(windows)]
        if mode & 0o111 != 0
            && canonical
                .strip_prefix("omp-superkit/")
                .is_some_and(generated_data)
        {
            return Err(format!(
                "Superkit runtime member has no pinned source: {name}"
            ));
        }
        let parent = path
            .parent()
            .ok_or("missing Superkit ZIP member directory")?;
        member_dir(parent)?;
        #[cfg(unix)]
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600 | (mode & 0o100))
            .open(&path)
            .map_err(|e| e.to_string())?;
        #[cfg(windows)]
        let mut output = crate::sys::fs::create_private(&path).map_err(|e| e.to_string())?;
        let written =
            io::copy(&mut (&mut member).take(remaining), &mut output).map_err(|e| e.to_string())?;
        remaining -= written;
        // Probe EOF without writing another byte, even when the limit was reached exactly.
        let mut extra = [0; 1];
        if member.read(&mut extra).map_err(|e| e.to_string())? != 0 {
            return Err(format!(
                "expanded Superkit ZIP exceeds its {limit}-byte limit"
            ));
        }
        if written != member.size() {
            return Err("Superkit ZIP member size does not match its contents".into());
        }
    }
    if !root.join("omp-superkit/index.ts").is_file() {
        return Err("Superkit ZIP is missing its entry point".into());
    }
    Ok(())
}

fn member_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        fs::create_dir_all(path).map_err(|e| e.to_string())
    }
    #[cfg(windows)]
    ensure_private_dir(path).map_err(|e| e.to_string())
}

fn member_path(name: &str) -> Option<&str> {
    let canonical = name.strip_suffix('/').unwrap_or(name);
    (name.starts_with("omp-superkit/")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-._".contains(&b))
        && canonical.split('/').all(member_component))
    .then_some(canonical)
}

fn member_component(part: &str) -> bool {
    if matches!(part, "" | "." | "..") {
        return false;
    }
    #[cfg(windows)]
    {
        // Win32 aliases these names even when a file has an extension.
        let base = part
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if part.ends_with('.')
            || matches!(base.as_str(), "NUL" | "CON" | "PRN" | "AUX")
            || base
                .strip_prefix("COM")
                .or_else(|| base.strip_prefix("LPT"))
                .is_some_and(|n| n.len() == 1 && n.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
    }
    true
}

// These generated references are not tracked upstream. Their integrity rests on the official
// release asset digest; only the publisher's documented data/reference layout is admitted here.
pub(super) fn generated_data(name: &str) -> bool {
    let Some(relative) = name.strip_prefix(FRONTEND_REFS) else {
        return false;
    };
    let parts = relative.split('/').collect::<Vec<_>>();
    match parts.as_slice() {
        ["design", doc]
        | ["designpowers", "vendor", "agents", doc]
        | ["ui-ux-db", "references", doc] => {
            Path::new(doc).extension().is_some_and(|ext| ext == "md")
        }
        ["designpowers", "vendor", "skills", _, "reference.md"]
        | ["designpowers", "vendor", "LICENSE"] => true,
        ["ui-ux-db", "data", csv] | ["ui-ux-db", "data", "stacks", csv] => {
            Path::new(csv).extension().is_some_and(|ext| ext == "csv")
        }
        _ => false,
    }
}

fn manifest(path: &Path) -> Result<String, String> {
    #[derive(Deserialize)]
    struct Manifest {
        name: String,
        version: String,
        omp: Entries,
    }
    #[derive(Deserialize)]
    struct Entries {
        extensions: Vec<String>,
    }
    let bytes = read_runtime(&path.join("package.json"))?;
    let package: Manifest = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if package.name != "omp-superkit" || package.omp.extensions != ["./index.ts"] {
        return Err("unexpected Superkit package name or OMP entry point".into());
    }
    let tag = format!("v{}", package.version);
    version(&tag)
        .map(|_| tag)
        .ok_or_else(|| "invalid Superkit package version".into())
}

pub(super) fn read_runtime(path: &Path) -> Result<Vec<u8>, String> {
    read_private(path, UNPACKED_MAX)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("missing Superkit runtime member: {}", path.display()))
}

async fn probe(
    package: &Path,
    stage: &Path,
    omp: &Path,
    path: Option<&str>,
    session: Option<SessionProbe>,
) -> Result<(), String> {
    let home = stage.join("probe");
    ensure_private_dir(&home).map_err(|e| e.to_string())?;
    let home = home
        .to_str()
        .ok_or("the Superkit probe home must be UTF-8")?;
    let agent = format!("{home}/agent");
    let mut env = vec![
        ("HOME", home),
        #[cfg(windows)]
        ("USERPROFILE", home),
        ("PI_CODING_AGENT_DIR", &agent),
        ("XDG_CONFIG_HOME", home),
        ("XDG_STATE_HOME", home),
        ("XDG_CACHE_HOME", home),
        ("XDG_DATA_HOME", home),
        ("OPENAI_API_KEY", "offline-superkit-probe"),
    ];
    env.extend(path.map(|v| ("PATH", v)));
    let argv = [
        omp.display().to_string(),
        "--mode=rpc-ui".into(),
        "--offline".into(),
        "--no-session".into(),
        "--no-extensions".into(),
        "--model=openai/gpt-4o".into(),
        format!("--extension={}", package.display()),
    ];
    let report = captured(&argv, Path::new(home), &env, session).await?;
    prove_inventory(&report.stdout)
}

fn prove_inventory(stdout: &[u8]) -> Result<(), String> {
    let mut advertised = false;
    for frame in stdout
        .split(|&b| b == b'\n')
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
    {
        // Even an extension error without the SDK's path and event fields invalidates the proof.
        let kind = crate::omp::rpc::frame_type(&frame);
        if kind == "extension_error" {
            return Err(format!(
                "stock OMP reported a Superkit extension error: {}",
                frame.get("error").unwrap_or(&serde_json::Value::Null)
            ));
        }
        if !advertised
            && kind == "available_commands_update"
            && let Ok(update) = AvailableCommandsUpdateEvent::deserialize(frame)
        {
            advertised = [
                ("super", SlashCommandSource::Extension),
                ("skill:super", SlashCommandSource::Skill),
            ]
            .iter()
            .all(|(name, source)| {
                update
                    .commands
                    .iter()
                    .any(|c| c.name == *name && c.source == *source)
            });
        }
    }
    if !advertised {
        return Err("stock OMP did not advertise Superkit's command and packaged skill".into());
    }
    Ok(())
}

// Probe receipts are separate from the immutable revision, and identify the OMP executable
// that actually ran. Different hub and worker OMP versions need separate proofs.
fn receipt(root: &Path, id: &str, omp: &Path) -> Result<Option<PathBuf>, String> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;

    let mut file = fs::File::open(omp).map_err(|e| format!("OMP executable: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("OMP executable: {e}"))?;
    if !meta.is_file() {
        return Err("OMP must resolve to a regular executable".into());
    }
    let mut magic = [0; 4];
    file.read_exact(&mut magic)
        .map_err(|e| format!("OMP executable: {e}"))?;
    // A script or other launcher can select a different OMP without changing its own file.
    #[cfg(unix)]
    if !matches!(
        &magic,
        b"\x7fELF" | b"\xcf\xfa\xed\xfe" | b"\xfe\xed\xfa\xcf"
    ) {
        return Ok(None);
    }
    #[cfg(unix)]
    let identity = format!(
        "{}:{}:{}:{}:{}",
        omp.display(),
        meta.dev(),
        meta.ino(),
        meta.mtime(),
        meta.mtime_nsec()
    );
    #[cfg(windows)]
    let identity = {
        if !magic.starts_with(b"MZ") {
            return Ok(None);
        }
        // A DOS header is not enough: require a PE image, not a text or command launcher.
        let mut offset = [0; 4];
        file.seek(SeekFrom::Start(0x3c))
            .and_then(|_| file.read_exact(&mut offset))
            .and_then(|()| file.seek(SeekFrom::Start(u64::from(u32::from_le_bytes(offset)))))
            .and_then(|_| file.read_exact(&mut magic))
            .map_err(|e| format!("OMP executable: {e}"))?;
        if magic != *b"PE\0\0" {
            return Ok(None);
        }
        let identity =
            winapi_util::file::information(&file).map_err(|e| format!("OMP executable: {e}"))?;
        format!(
            "{}:{}:{}:{:?}:{:?}:{}",
            omp.display(),
            identity.volume_serial_number(),
            identity.file_index(),
            identity.creation_time(),
            identity.last_write_time(),
            meta.len(),
        )
    };
    Ok(Some(verified_path(root, id)?.join(format!(
        "probe-{}",
        sha256_hex(identity.as_bytes())
    ))))
}

pub(super) async fn cached_remote(
    root: &Path,
    tag: &str,
    id: &str,
    omp: &Path,
    path: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let Some(package) = installed(root, id)? else {
        return Ok(None);
    };
    if provenance(root, &package)?.tag != tag {
        return Err("managed Superkit cache does not match the hub tag".into());
    }
    prove_cached(root, &package, omp, path, None).await?;
    Ok(Some(package.path))
}

pub(super) async fn install(
    root: &Path,
    revision: &Revision,
    archive: &[u8],
    license: &[u8],
    (omp, omp_path): (&Path, Option<&str>),
    verify: impl AsyncFnOnce(&Path) -> Result<(), String>,
) -> Result<Package, String> {
    let id = revision.digest.as_str();
    let dest = verified_path(root, id)?;
    if archive.len() as u64 > ARCHIVE_MAX || sha256_hex(archive) != id {
        return Err("Superkit archive failed SHA-256 or size verification".into());
    }
    if !mit(license) {
        return Err("Superkit release is missing its expected MIT licence".into());
    }
    let marker = receipt(root, id, omp)?;
    if let Some(package) = installed(root, id)? {
        check_provenance(root, &package, revision)?;
        prove_cached(root, &package, omp, omp_path, None).await?;
        return Ok(package);
    }
    let stage = Stage::new(root)?;
    let archive_path = stage.0.join("package.zip");
    create_atomic(&archive_path, archive).map_err(|e| e.to_string())?;
    create_atomic(&stage.0.join("LICENSE"), license).map_err(|e| e.to_string())?;
    // Move stage ownership into the blocking task so cancellation cannot leave a partial tree.
    let stage = crate::sys::blocking(move || {
        let input = File::open(archive_path).map_err(|e| e.to_string())?;
        extract_zip(&stage.0, input, UNPACKED_MAX)?;
        Ok::<_, String>(stage)
    })
    .await
    .map_err(|e| e.to_string())??;
    let path = stage.0.join("omp-superkit");
    if manifest(&path)? != revision.tag {
        return Err("the Superkit package version disagrees with its release tag".into());
    }
    verify(&path).await?;
    let notice = path.join("LICENSE");
    match read_private(&notice, LICENSE_MAX).map_err(|e| e.to_string())? {
        Some(bytes) if bytes == license => {}
        Some(_) => {
            return Err("the packaged Superkit licence disagrees with the pinned commit".into());
        }
        None => {
            create_atomic(&notice, license).map_err(|e| e.to_string())?;
        }
    }
    probe(&path, &stage.0, omp, omp_path, None).await?;
    fs::remove_dir_all(stage.0.join("probe")).map_err(|e| e.to_string())?;
    let proof = serde_json::to_vec(revision).map_err(|e| e.to_string())?;
    create_atomic(&stage.0.join("provenance.json"), &proof).map_err(|e| e.to_string())?;
    if let Some(name) = marker.as_deref().and_then(Path::file_name) {
        create_atomic(&stage.0.join(name), b"ok").map_err(|e| e.to_string())?;
    }
    match fs::rename(&stage.0, &dest) {
        Ok(()) => {}
        // Another worker connection can prepare this same archive. Its complete directory wins.
        Err(e) => {
            let present = installed(root, id)?.ok_or_else(|| e.to_string())?;
            check_provenance(root, &present, revision)?;
            if let Some(marker) = marker {
                crate::sys::fs::write_atomic(&marker, b"ok").map_err(|e| e.to_string())?;
            }
        }
    }
    installed(root, id)?.ok_or_else(|| "verified Superkit package was not installed".into())
}

fn receipt_ok(marker: Option<&Path>) -> Result<bool, String> {
    let Some(marker) = marker else {
        return Ok(false);
    };
    read_private(marker, 8)
        .map(|bytes| bytes.as_deref() == Some(b"ok"))
        .map_err(|e| e.to_string())
}

pub(super) fn has_receipt(root: &Path, package: &Package, omp: &Path) -> Result<bool, String> {
    receipt_ok(receipt(root, &package.id, omp)?.as_deref())
}

pub(super) async fn prove_cached(
    root: &Path,
    package: &Package,
    omp: &Path,
    path: Option<&str>,
    session: Option<SessionProbe>,
) -> Result<(), String> {
    let marker = receipt(root, &package.id, omp)?;
    if receipt_ok(marker.as_deref())? {
        return Ok(());
    }
    let stage = Stage::new(root)?;
    probe(&package.path, &stage.0, omp, path, session).await?;
    if let Some(marker) = marker {
        crate::sys::fs::write_atomic(&marker, b"ok").map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write as _};

    const TERMS: &str = "\
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the \"Software\"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED \"AS IS\", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
";

    fn notice(copyrights: &str, terms: &str) -> Vec<u8> {
        format!("MIT License\n\n{copyrights}\n{terms}").into_bytes()
    }

    #[test]
    fn the_mit_licence_accepts_only_changed_copyright_lines() {
        let first = notice("Copyright (c) 2026 omp-superkit contributors\n", TERMS);
        let current = notice(
            "Copyright (c) 2026 dbc-hbin\nCopyright (c) 2026 omp-superkit contributors\n",
            TERMS,
        );
        // Upstream LICENSE at 24b58d4 (after v0.5.4) and at 919ab98 (v0.7.6).
        assert_eq!(
            sha256_hex(&first),
            "8060cb81165c0232d36e7d6ccd0078bcee9951e35df98f80c222ec6ea645793d"
        );
        assert_eq!(
            sha256_hex(&current),
            "8b455fd5f4d6c98a8ede458cf522f28b4da4e3e4154f9046fb42e884d8e1cc7d"
        );
        assert!(mit(&first) && mit(&current));
        assert!(mit(&notice(
            "Copyright (c) 2024-2026 Ada Lovelace\n",
            TERMS
        )));

        let refused = [
            notice("", TERMS),
            notice("Copyright (c) 2026 a\n\n", TERMS),
            notice("Copyright 2026 dbc-hbin\n", TERMS),
            notice("Copyright (c) 26 dbc-hbin\n", TERMS),
            notice("Copyright (c) 2026 \n", TERMS),
            notice("Copyright (c) 2026 a\nAll rights reserved.\n", TERMS),
            notice("Copyright (c) 2026 a\n", &TERMS.replace("sell", "lend")),
            notice(
                "Copyright (c) 2026 a\n",
                &format!("{TERMS}\nThe Software may not be used commercially.\n"),
            ),
            notice("Copyright (c) 2026 a\n", TERMS.trim_end()),
            notice("Copyright (c) 2026 a\n", &TERMS.replace('\n', "\r\n")),
            format!("ISC License\n\nCopyright (c) 2026 a\n\n{TERMS}").into_bytes(),
            b"Apache License\nVersion 2.0, January 2004\n".to_vec(),
            Vec::new(),
        ];
        for license in &refused {
            assert!(!mit(license), "{}", String::from_utf8_lossy(license));
        }
        let holder = "a".repeat(usize::try_from(LICENSE_MAX).unwrap());
        assert!(!mit(&notice(
            &format!("Copyright (c) 2026 {holder}\n"),
            TERMS
        )));
    }

    fn stage_cached(root: &Path, revision: &Revision) -> PathBuf {
        let dir = root.join(&revision.digest);
        let package = dir.join("omp-superkit");
        ensure_private_dir(&dir).unwrap();
        member_dir(&package).unwrap();
        create_atomic(&package.join("index.ts"), b"").unwrap();
        create_atomic(
            &package.join("package.json"),
            &serde_json::to_vec(&serde_json::json!({
                "name": "omp-superkit",
                "version": revision.tag.trim_start_matches('v'),
                "omp": {"extensions": ["./index.ts"]},
            }))
            .unwrap(),
        )
        .unwrap();
        create_atomic(&dir.join("package.zip"), b"").unwrap();
        create_atomic(&dir.join("LICENSE"), b"").unwrap();
        package
    }

    #[tokio::test]
    async fn a_non_seed_cache_cannot_activate_without_its_matching_provenance() {
        let root = crate::sys::fs::tests::scratch("superkit-cache-provenance");
        let revision = Revision {
            tag: "v0.5.5".into(),
            commit: "a".repeat(40),
            digest: "6".repeat(64),
        };
        let package = stage_cached(&root, &revision);
        let dir = package.parent().unwrap();
        let record = serde_json::to_vec(&revision).unwrap();
        create_atomic(&root.join("active.json"), &record).unwrap();
        assert!(
            active(&root)
                .unwrap_err()
                .contains("no verified release provenance")
        );
        let no_omp = root.join("not-installed");
        let error = cached_remote(&root, &revision.tag, &revision.digest, &no_omp, None)
            .await
            .unwrap_err();
        assert!(error.contains("no verified release provenance"));

        create_atomic(&dir.join("provenance.json"), &record).unwrap();
        let error = cached_remote(&root, "v0.5.6", &revision.digest, &no_omp, None)
            .await
            .unwrap_err();
        assert!(error.contains("does not match the hub tag"));
        assert_eq!(active(&root).unwrap().unwrap().1.path, package);
    }

    #[tokio::test]
    async fn a_failed_probe_can_use_a_replacement_when_in_flight_verification_finishes() {
        use super::super::{Activation, replacement};
        use crate::omp::tools::Role;
        use crate::store::lead::{LeadWrite, SuperkitSource};
        use futures_util::FutureExt as _;

        let (store, writer, state) = crate::store::tests::open_temp("superkit-activation");
        store
            .lead(LeadWrite::Superkit {
                source: SuperkitSource {
                    relay: "discord".into(),
                    room: "room".into(),
                    message: "request".into(),
                },
                enabled: true,
                sent_ms: crate::sys::now_ms(),
            })
            .await
            .unwrap();

        let root = state.join("superkit");
        let previous = Revision {
            tag: "v0.5.5".into(),
            commit: "a".repeat(40),
            digest: "6".repeat(64),
        };
        let next = Revision {
            tag: "v0.5.6".into(),
            commit: "b".repeat(40),
            digest: "7".repeat(64),
        };
        let stage_revision = |revision: &Revision| {
            let path = stage_cached(&root, revision);
            let record = serde_json::to_vec(revision).unwrap();
            create_atomic(&path.parent().unwrap().join("provenance.json"), &record).unwrap();
            record
        };
        let active_path = root.join("active.json");
        create_atomic(&active_path, &stage_revision(&previous)).unwrap();
        let next_record = stage_revision(&next);
        let omp = std::env::current_exe().unwrap();
        let marker = receipt(&root, &next.digest, &omp).unwrap().unwrap();
        let old = active(&root).unwrap().unwrap().1;
        let activation = Activation::default();
        let mut updates = activation.0.subscribe();
        assert!(
            replacement(&store, &state, Role::Lane, &omp, &old, &mut updates)
                .now_or_never()
                .unwrap()
                .is_none(),
            "an ordinary release check must not hold up a failed probe"
        );

        activation.verifying();
        {
            let chosen = replacement(&store, &state, Role::Lane, &omp, &old, &mut updates);
            tokio::pin!(chosen);
            assert!(
                chosen.as_mut().now_or_never().is_none(),
                "stock fallback ran before the in-flight verification finished"
            );
            create_atomic(&marker, b"ok").unwrap();
            crate::sys::fs::write_atomic(&active_path, &next_record).unwrap();
            activation.finished();
            let package = chosen.await.unwrap();
            assert_eq!(package.tag, next.tag);
            assert_eq!(package.id, next.digest);
        }

        activation.verifying();
        activation.finished();
        fs::remove_file(marker).unwrap();
        assert!(
            replacement(&store, &state, Role::Lane, &omp, &old, &mut updates)
                .await
                .is_none(),
            "an active replacement needs proof for this OMP"
        );
        drop(store);
        writer.join().unwrap().unwrap();
    }

    #[test]
    fn a_launcher_script_cannot_reuse_an_otherwise_successful_probe() {
        let root = crate::sys::fs::tests::scratch("superkit-launcher");
        let script = root.join("omp");
        fs::write(&script, "#!/bin/sh\nexec \"$OMP_RUNTIME\" \"$@\"\n").unwrap();
        assert_eq!(receipt(&root, &"7".repeat(64), &script).unwrap(), None);
    }

    #[test]
    fn an_advertised_command_does_not_hide_an_initialization_failure() {
        let commands = br#"{"type":"available_commands_update","commands":[{"name":"super","source":"extension"},{"name":"skill:super","source":"skill"}]}"#;
        assert!(prove_inventory(commands).is_ok());
        let mut failing = br#"{"type":"extension_error","error":"module unavailable"}"#.to_vec();
        failing.push(b'\n');
        failing.extend(commands);
        assert!(
            prove_inventory(&failing)
                .unwrap_err()
                .contains("module unavailable")
        );
        assert!(prove_inventory(b"{\"type\":\"ready\"}").is_err());
    }

    #[test]
    fn extraction_caps_bytes_written_across_normal_deflated_members() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("omp-superkit/index.ts", options).unwrap();
        zip.write_all(b"index").unwrap();
        zip.start_file("omp-superkit/package.json", options)
            .unwrap();
        zip.write_all(b"manifest").unwrap();
        let bytes = zip.finish().unwrap().into_inner();

        let normal = crate::sys::fs::tests::scratch("superkit-zip-normal");
        extract_zip(&normal, Cursor::new(bytes.as_slice()), 13).unwrap();
        assert_eq!(
            fs::read(normal.join("omp-superkit/index.ts")).unwrap(),
            b"index"
        );
        assert_eq!(
            fs::read(normal.join("omp-superkit/package.json")).unwrap(),
            b"manifest"
        );

        let limited = crate::sys::fs::tests::scratch("superkit-zip-limited");
        let error = extract_zip(&limited, Cursor::new(bytes), 10).unwrap_err();
        assert!(error.contains("10-byte limit"), "{error}");
        assert_eq!(
            fs::read(limited.join("omp-superkit/package.json")).unwrap(),
            b"manif"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_extraction_refuses_device_aliases_and_executable_generated_data() {
        // The published archive carries Unix modes; zip's Windows writer defaults to DOS metadata.
        let options = zip::write::SimpleFileOptions::default().system(zip::System::Unix);
        for (member, mode, expected) in [
            ("omp-superkit/nuL.txt", 0o644, "unsafe or duplicate"),
            ("omp-superkit/docs./readme.md", 0o644, "unsafe or duplicate"),
            (
                "omp-superkit/skills/frontend/references/design/sample.md",
                0o755,
                "has no pinned source",
            ),
        ] {
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            zip.start_file("omp-superkit/index.ts", options).unwrap();
            zip.write_all(b"index").unwrap();
            zip.start_file(member, options.unix_permissions(mode))
                .unwrap();
            zip.write_all(b"sample").unwrap();
            let input = zip.finish().unwrap();
            let root = crate::sys::fs::tests::scratch("superkit-windows-paths");
            let err = extract_zip(&root, input, UNPACKED_MAX).unwrap_err();
            assert!(err.contains(expected), "{member}: {err}");
        }
    }
}
