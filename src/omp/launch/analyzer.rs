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
    match prepare(state, path) {
        Ok(plugin) => argv.push(plugin),
        Err(error) => crate::log::warn(
            "skipping hosted analyzer defaults; using OMP language server settings",
            &[("error", &error)],
        ),
    }
}

fn prepare(state: &Path, path: Option<&str>) -> Result<String, String> {
    // OMP can load executable hooks from a plugin. Leave any existing omp-lsp contents
    // alone and publish only its dedicated child. Check each component before descending.
    crate::sys::fs::check_private_dir(state).map_err(|e| e.to_string())?;
    // OMP starts in the session workspace, not necessarily the hub's working directory.
    let root = std::path::absolute(state)
        .map_err(|e| e.to_string())?
        .join("omp-lsp");
    ensure_private_dir(&root).map_err(|e| e.to_string())?;
    let dir = root.join("plugin");
    let plugin = dir.to_str().ok_or("analyzer plugin path is not UTF-8")?;
    ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        // A concurrent launch can be publishing an atomic replacement in the same directory.
        let name = entry.file_name();
        let publishing = name.to_str().is_some_and(|s| {
            Path::new(s).extension().is_some_and(|ext| ext == "tmp")
                && (s.starts_with(".lsp.json.") || s.starts_with(".rust-analyzer."))
        });
        if !(name == "lsp.json" || name == "rust-analyzer" || publishing)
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
        if let Some(command) = linux::command(&dir, search.as_deref()).map_err(|e| e.to_string())? {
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
    Ok(format!("--plugin-dir={plugin}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fs::tests::scratch;
    use std::fs;

    #[test]
    fn unrelated_files_and_hooks_stay_outside_the_reusable_plugin() {
        let state = scratch("analyzer-defaults");
        let root = state.join("omp-lsp");
        ensure_private_dir(&root).unwrap();
        fs::write(root.join("hooks.json"), "unrelated hook").unwrap();
        fs::write(root.join("lsp.json"), "old settings").unwrap();
        let dir = root.join("plugin");
        for _ in 0..2 {
            let mut argv = Vec::new();
            attach(&mut argv, &state, state.to_str());
            assert_eq!(argv, [format!("--plugin-dir={}", dir.display())]);
            crate::sys::fs::check_private_dir(&dir).unwrap();
            let bytes = read_private(&dir.join("lsp.json"), 4096).unwrap().unwrap();
            let config: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(config["idleTimeoutMs"], 120_000);
            let rust = &config["servers"]["rust-analyzer"];
            assert!(rust.get("command").is_none());
            assert_eq!(rust["initOptions"]["cachePriming"]["enable"], false);
            assert_eq!(rust["initOptions"]["numThreads"], 2);
            assert_eq!(rust["initOptions"]["lru"]["capacity"], 32);
            assert_eq!(rust["settings"]["rust-analyzer"]["checkOnSave"], false);
        }
        assert!(!dir.join("hooks.json").exists());
        assert_eq!(
            fs::read(root.join("hooks.json")).unwrap(),
            b"unrelated hook"
        );
        assert_eq!(fs::read(root.join("lsp.json")).unwrap(), b"old settings");
    }

    #[test]
    fn unsafe_plugin_is_omitted_without_disabling_other_servers() {
        let state = scratch("analyzer-hook");
        let dir = state.join("omp-lsp").join("plugin");
        ensure_private_dir(&dir).unwrap();
        fs::write(dir.join("hooks.json"), "untrusted").unwrap();
        let mut argv = vec!["omp".into(), "--plugin-dir=/owner".into()];
        attach(&mut argv, &state, state.to_str());
        assert_eq!(argv, ["omp", "--plugin-dir=/owner"]);
        assert_eq!(fs::read(dir.join("hooks.json")).unwrap(), b"untrusted");
        assert!(!dir.join("lsp.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn linked_plugin_components_are_not_traversed() {
        let outside = scratch("analyzer-outside");
        for name in ["omp-lsp", "omp-lsp/plugin"] {
            let state = scratch("analyzer-link");
            let link = state.join(name);
            ensure_private_dir(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside, link).unwrap();
            let mut argv = vec!["omp".into()];
            attach(&mut argv, &state, state.to_str());
            assert_eq!(argv, ["omp"]);
            assert!(fs::read_dir(&outside).unwrap().next().is_none());
        }
    }

    #[test]
    fn explicit_disables_skip_plugin_preparation() {
        let state = scratch("analyzer-disabled");
        for flag in ["--no-lsp", "--no-tools"] {
            let mut argv = vec!["omp".into(), flag.into()];
            attach(&mut argv, &state, state.to_str());
            assert_eq!(argv, ["omp", flag]);
            assert!(!state.join("omp-lsp").exists());
        }
    }
}
