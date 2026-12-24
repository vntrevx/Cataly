//! Low-priority defaults for the machine actually running OMP. Its own LSP client still
//! discovers servers, isolates live document overlays, reaps idle servers and handles exits.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::sys::fs::{ensure_private_dir, read_private, write_atomic};

#[cfg(target_os = "linux")]
mod linux;

/// Add only to hosted launches, never to a probe, a shell or an SSH command on the hub.
pub(crate) fn attach(argv: &mut Vec<String>, state: &Path, path: Option<&str>) {
    if argv.iter().any(|a| a == "--no-lsp" || a == "--no-tools") {
        return;
    }
    let dir = state.join("omp-lsp");
    match prepare(&dir, path) {
        Ok(()) => argv.push(format!("--plugin-dir={}", dir.display())),
        Err(error) => {
            crate::log::warn("hosted language servers unavailable", &[("error", &error)]);
            argv.push("--no-lsp".into());
        }
    }
}

fn prepare(dir: &Path, path: Option<&str>) -> Result<(), String> {
    // A plugin directory can also supply executable hooks. Never promote an existing
    // directory with unrelated content to an OMP plugin, or load the whole state root.
    ensure_private_dir(dir).map_err(|e| e.to_string())?;
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        // A concurrent launch can be publishing an atomic replacement in the same directory.
        let name = entry.file_name();
        if !(name == "lsp.json"
            || name == "rust-analyzer"
            || entry.path().extension().is_some_and(|e| e == "tmp"))
            || !entry.file_type().map_err(|e| e.to_string())?.is_file()
        {
            return Err(format!("unexpected entry in {}", dir.display()));
        }
    }
    // OMP merges per-server fields. Supply both initialization and live settings;
    // project and user configuration have higher priority than a plugin.
    let mut settings = Map::new();
    settings.insert("cachePriming".into(), json!({"enable": false}));
    settings.insert("numThreads".into(), json!(2));
    settings.insert("lru".into(), json!({"capacity": 32}));
    let mut server = Map::new();
    server.insert("initOptions".into(), Value::Object(settings.clone()));
    settings.insert("checkOnSave".into(), Value::Bool(false));
    server.insert("settings".into(), json!({"rust-analyzer": settings}));
    #[cfg(target_os = "linux")]
    {
        let search = path
            .map(std::ffi::OsString::from)
            .or_else(|| std::env::var_os("PATH"));
        if let Some(command) = linux::command(dir, search.as_deref()).map_err(|e| e.to_string())? {
            server.insert("command".into(), json!(command.display().to_string()));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = path;
    let file = dir.join("lsp.json");
    let bytes = json!({"idleTimeoutMs": 120_000, "servers": {"rust-analyzer": server}}).to_string();
    if read_private(&file, 4096)
        .map_err(|e| e.to_string())?
        .as_deref()
        != Some(bytes.as_bytes())
    {
        write_atomic(&file, bytes.as_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(())
}
