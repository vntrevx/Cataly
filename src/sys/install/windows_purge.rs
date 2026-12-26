//! Explicit removal of the native install's default data only. Never take deletion targets
//! from config, the database, a session's working directory or a package installation.

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use winsafe::{SHGetKnownFolderPath, co};

use super::{BINARY, atomic_temp, native_root, unrelated};
use crate::config::valid_name;
use crate::hub::setup_completion;
use crate::omp::transcript::session_file_id;
use crate::sys::fs::{
    open_checked_private, open_checked_sidecar, pin_workspace_dir, read_private,
    windows_transcript_path, workspace_stream,
};
use crate::sys::install::Layout;
use crate::sys::paths::Paths;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Check,
    Remove,
    Finish,
}

pub(super) fn check(layout: &Layout, paths: &Paths) -> Result<(), String> {
    run(layout, paths, Step::Check)
}

pub(super) fn remove(layout: &Layout, paths: &Paths) -> Result<(), String> {
    run(layout, paths, Step::Remove)
}

pub(super) fn finish(layout: &Layout, paths: &Paths) -> Result<(), String> {
    run(layout, paths, Step::Finish)
}

fn run(layout: &Layout, paths: &Paths, step: Step) -> Result<(), String> {
    if crate::sys::xdg_homes(|key| std::env::var_os(key))
        .next()
        .is_some()
        || ["XDG_RUNTIME_DIR", "CATALY_SOCKET"]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|v| Path::new(&v).is_absolute()))
    {
        return Err("cannot purge with XDG or CATALY_SOCKET overrides".into());
    }
    let local = SHGetKnownFolderPath(&co::KNOWNFOLDERID::LocalAppData, co::KF::DEFAULT, None)
        .map_err(|e| format!("cannot find Windows LocalAppData: {e}"))?;
    run_at(Path::new(&local), layout, paths, step)
}

fn run_at(local: &Path, layout: &Layout, paths: &Paths, step: Step) -> Result<(), String> {
    let data = local.join("CatalyData");
    if layout.package.is_some()
        || layout.root != local.join("Cataly")
        || layout.command != layout.root.join("bin").join(BINARY)
        || paths.config_file != data.join("config.toml")
        || paths.state_dir != data.join("state")
        || paths.logs_dir != paths.state_dir.join("logs")
        || paths.files_dir != paths.state_dir.join("files")
        || paths.backup_dir != paths.state_dir.join("backup")
        || paths.runtime_dir != data.join("runtime")
        || paths.socket != paths.runtime_dir.join("hub.sock")
    {
        return Err("purge requires the default Windows installation and CatalyData paths".into());
    }
    // Pin the known folder and every ancestor before inspecting either child. A canonicalized
    // *destination* alone would be insufficient: it could be outside the profile via a junction.
    let (data, _parents) = windows_transcript_path(&data).map_err(|e| e.to_string())?;
    let _program = at(&layout.root, pin_workspace_dir(&layout.root, true))?;
    if !native_root(layout, false)? {
        return Err("no native Windows installation was found".into());
    }
    let Some(pin) = pin_data(&data, step == Step::Check)? else {
        return Ok(());
    };
    if step == Step::Finish {
        return finish_locks(&data, pin);
    }
    // Recheck the entire tree under the locks before the first deletion, then authenticate
    // each entry again as we remove it. Never sweep up new entries with remove_dir_all.
    walk(&data, Folder::Root, false)?;
    if step == Step::Remove {
        walk(&data, Folder::Root, true)?;
    }
    Ok(())
}

fn at<T>(path: &Path, result: std::io::Result<T>) -> Result<T, String> {
    result.map_err(|e| format!("{}: {e}", path.display()))
}

fn pin_data(path: &Path, share_write: bool) -> Result<Option<File>, String> {
    let pin = match pin_workspace_dir(path, share_write) {
        Ok(pin) => pin,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    // A worker workspace can be empty except for its NTFS identity stream.
    match workspace_stream(path, false) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Some(pin)),
        Err(e) => Err(format!("{}: {e}", path.display())),
        Ok(_) => Err(unrelated(path)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Folder {
    Root,
    Secrets,
    Runtime,
    Empty,
    State,
    Lsp,
    Plugin,
    Superkit,
    Logs,
    UpdateResults,
    SessionLogs,
    Backup,
    ConfigCopy,
    StoreCopy,
    Startup,
    Phone,
    Files,
    Runs,
    Output,
    Relay,
    Tern,
    Streams,
    Sessions,
    Lanes,
    Conversation,
    Artifacts,
}

// Only these edges can be descended. In particular, a Git working tree, worker checkout,
// package directory or an unexpected folder even inside a known directory blocks removal.
fn child(folder: Folder, name: &str) -> Option<Folder> {
    use Folder as F;
    Some(match (folder, name) {
        (F::Root, "secrets") => F::Secrets,
        (F::Root, "runtime") => F::Runtime,
        (F::Root, "state") => F::State,
        (F::State, "omp-lsp") => F::Lsp,
        (F::Lsp, "plugin") => F::Plugin,
        (F::State, "superkit") => F::Superkit,
        (F::State, "logs") => F::Logs,
        (F::State, "backup") => F::Backup,
        (F::State, "config") => F::ConfigCopy,
        (F::State, "store") => F::StoreCopy,
        (F::State, "startup") => F::Startup,
        (F::State, "phone") => F::Phone,
        (F::State, "files") => F::Files,
        (F::State, "sessions") => F::Sessions,
        (F::Logs, "sessions") => F::SessionLogs,
        (F::Logs, "update.results") => F::UpdateResults,
        (F::Files, "runs") => F::Runs,
        (F::Files, "relay") => F::Relay,
        (F::Files, "tern") => F::Tern,
        (F::Files, "streams") => F::Streams,
        (F::Runs, job) if valid_name(job) => F::Output,
        (F::Sessions, "lanes") => F::Lanes,
        (F::Sessions, "lead") => F::Conversation,
        (F::Lanes, key) if valid_name(key) => F::Conversation,
        (F::Conversation, stem)
            if !stem.contains('.') && session_file_id(&format!("{stem}.jsonl")).is_some() =>
        {
            F::Artifacts
        }
        (F::Runtime, dir)
            if dir
                .strip_prefix("cataly-codex-voice-")
                .is_some_and(|s| hex_id(s, 32)) =>
        {
            F::Empty
        }
        _ => return None,
    })
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn hex_id(s: &str, length: usize) -> bool {
    s.len() == length && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// Oversized requests are stored as <relay>-<room>-<message>.txt.
fn relay_file(name: &str) -> bool {
    use crate::relay::{slack, telegram};
    let Some((relay, ids)) = name.strip_suffix(".txt").and_then(|s| s.split_once('-')) else {
        return false;
    };
    let Some((room, message)) = ids.rsplit_once('-') else {
        return false;
    };
    match relay {
        "discord" => digits(room) && digits(message),
        "telegram" => telegram::room_of(room).is_some() && message.split('.').all(digits),
        "slack" => slack::room_of(room).is_some() && slack::ts_seq(message).is_some(),
        _ => false,
    }
}

fn state_file(name: &str) -> bool {
    matches!(
        name,
        "cataly.db"
            | "stall-exit"
            | "discord-profile.json"
            | "profile.md"
            | "lead-instructions.md"
            | "profile-migration.json"
            | "core-migration.json"
            | "omp-overlay.yml"
            | "omp-overlay.no-fallback.yml"
            | "omp-overlay-lane.yml"
            | "omp-overlay-lane.no-fallback.yml"
            | "omp-overlay-look-only.yml"
            | "omp-overlay-look-only.no-fallback.yml"
    )
}

fn known_file(folder: Folder, name: &str) -> bool {
    use crate::worker::enrol::name_ok;
    use Folder as F;
    // A stopped publication can leave .<target>.<pid>.<counter>.tmp behind.
    let name = name
        .strip_prefix('.')
        .and_then(|n| n.rsplitn(4, '.').nth(3))
        .filter(|target| atomic_temp(target, name))
        .unwrap_or(name);
    let between = |prefix: &str, suffix: &str| name.strip_prefix(prefix)?.strip_suffix(suffix);
    match folder {
        F::Root => matches!(
            name,
            "config.toml" | "known_hosts" | "hub-id" | "worker.toml"
        ),
        F::Secrets => {
            matches!(
                name,
                "discord-token"
                    | "telegram-token"
                    | "slack-tokens"
                    | "service.env"
                    | "voice-key"
                    | "voice-key-openai"
                    | "voice-key-gemini"
                    | "twilio"
                    | "koreaaitel"
                    | "phone-key"
            ) || name
                .strip_prefix("worker-")
                .is_some_and(|key| name_ok(key.strip_suffix(".pub").unwrap_or(key)))
        }
        F::Runtime => name == "hub.sock",
        F::State => state_file(name),
        F::Plugin => name == "lsp.json",
        F::Backup => between("cataly-v", ".db").is_some_and(digits),
        F::ConfigCopy => name == "cataly.toml",
        F::StoreCopy => matches!(name, "cataly.db" | ".cataly.db.tmp"),
        F::Logs => {
            matches!(
                name,
                "hub.log"
                    | "hub.log.1"
                    | "events.jsonl"
                    | "events.jsonl.1"
                    | "update.log"
                    | "omp-probe.err"
            ) || between("worker-", ".err").is_some_and(name_ok)
        }
        F::UpdateResults => name.strip_suffix(".json").is_some_and(|id| {
            let mut parts = id.split('-');
            (0..3).all(|_| parts.next().is_some_and(digits)) && parts.next().is_none()
        }),
        F::SessionLogs => between("session-", ".err").is_some_and(|id| hex_id(id, 16)),
        F::Startup => name.strip_suffix(".json").is_some_and(|id| hex_id(id, 16)),
        F::Phone => {
            name == "pending.json"
                || name.split_once('.').is_some_and(|(id, ext)| {
                    id.len() == 20
                        && id.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit())
                        && matches!(ext, "json" | "jsonl" | "live.json" | "tunnel.log")
                })
        }
        F::Files => between("backup-", ".index").is_some_and(valid_name),
        F::Output => name.rsplit_once('.').is_some_and(|(stem, ext)| {
            matches!(ext, "out" | "err")
                && stem
                    .split_once('-')
                    .is_some_and(|(ms, n)| digits(ms) && digits(n))
        }),
        F::Relay => relay_file(name),
        F::Tern => between("delivery-", ".txt").is_some_and(|id| hex_id(id, 16) || hex_id(id, 8)),
        F::Streams => {
            name.strip_suffix(".err").is_some_and(valid_name)
                || name.rsplit_once('.').is_some_and(|(stem, ext)| {
                    let mut parts = stem.rsplitn(3, '-');
                    matches!(ext, "txt" | "part")
                        && parts.next().is_some_and(digits)
                        && parts.next().is_some_and(digits)
                        && parts.next().is_some_and(valid_name)
                })
        }
        F::Conversation | F::Artifacts => {
            let file = between(".", ".lock.os").unwrap_or(name);
            if folder == F::Conversation {
                session_file_id(file).is_some()
            } else {
                file.strip_suffix(".jsonl").is_some_and(valid_name)
            }
        }
        F::Empty | F::Runs | F::Sessions | F::Lanes | F::Lsp | F::Superkit => false,
    }
}

fn walk(dir: &Path, folder: Folder, remove: bool) -> Result<(), String> {
    if folder == Folder::Superkit {
        return walk_superkit(dir, remove);
    }
    for entry in at(dir, fs::read_dir(dir))? {
        let path = at(dir, entry)?.path();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| unrelated(&path))?;
        if let Some(next) = child(folder, name) {
            let pin = pin_data(&path, !remove)?.ok_or_else(|| unrelated(&path))?;
            walk(&path, next, remove)?;
            drop(pin);
            if remove && next != Folder::State {
                at(&path, fs::remove_dir(&path))?;
            }
            continue;
        }
        if matches!(
            (folder, name),
            (Folder::Root, "service.lock") | (Folder::State, "hub.lock")
        ) {
            // Locked PID bytes cannot be read on Windows. Reject a foreign file before
            // startup or hub exclusion could overwrite it while taking a stale lock.
            if !at(&path, crate::sys::lock::is_held(&path))? {
                let bytes = read_private(&path, 11).map_err(|e| e.to_string())?;
                let pid = bytes.as_deref().and_then(|b| b.strip_suffix(b"\n"));
                if bytes.as_deref() != Some(b"")
                    && !pid.is_some_and(|s| !s.is_empty() && s.iter().all(u8::is_ascii_digit))
                {
                    return Err(unrelated(&path));
                }
            }
            continue;
        }
        let sidecar = matches!(folder, Folder::State | Folder::Backup | Folder::StoreCopy)
            && ["-wal", "-shm", "-journal"].into_iter().any(|suffix| {
                name.strip_suffix(suffix)
                    .is_some_and(|db| db.contains(".db") && known_file(folder, db))
            });
        let setup_marker = folder == Folder::State && name == setup_completion::MARKER;
        let checked = if sidecar {
            open_checked_sidecar(&path)
        } else if setup_marker || known_file(folder, name) {
            open_checked_private(&path)
        } else {
            return Err(unrelated(&path));
        };
        let mut file = checked
            .map_err(|e| e.to_string())?
            .ok_or_else(|| unrelated(&path))?;
        if setup_marker {
            let mut bytes = [0; setup_completion::SIGNAL.len()];
            if at(&path, file.metadata())?.len() != bytes.len() as u64 {
                return Err(unrelated(&path));
            }
            at(&path, file.read_exact(&mut bytes))?;
            if bytes != setup_completion::SIGNAL {
                return Err(unrelated(&path));
            }
        }
        if remove {
            at(&path, fs::remove_file(&path))?;
        }
    }
    Ok(())
}

fn walk_superkit(root: &Path, remove: bool) -> Result<(), String> {
    use crate::omp::superkit;

    let active = superkit::purge_active(root)?;
    for entry in at(root, fs::read_dir(root))? {
        let path = at(root, entry)?.path();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| unrelated(&path))?;
        if name == "active.json" {
            let expected = active.as_deref().ok_or_else(|| unrelated(&path))?;
            if read_private(&path, expected.len() as u64)
                .map_err(|e| e.to_string())?
                .as_deref()
                != Some(expected)
            {
                return Err(unrelated(&path));
            }
            if remove {
                at(&path, fs::remove_file(&path))?;
            }
        } else {
            let pin = pin_data(&path, !remove)?.ok_or_else(|| unrelated(&path))?;
            let inventory = superkit::purge_inventory(root, name)?;
            walk_revision(&path, &inventory, remove)?;
            drop(pin);
            if remove {
                at(&path, fs::remove_dir(&path))?;
            }
        }
    }
    Ok(())
}

fn walk_revision(
    dir: &Path,
    inventory: &crate::omp::superkit::PurgeInventory,
    remove: bool,
) -> Result<(), String> {
    for entry in at(dir, fs::read_dir(dir))? {
        let path = at(dir, entry)?.path();
        if inventory.directory(&path) {
            let pin = pin_data(&path, !remove)?.ok_or_else(|| unrelated(&path))?;
            walk_revision(&path, inventory, remove)?;
            drop(pin);
            if remove {
                at(&path, fs::remove_dir(&path))?;
            }
        } else if !inventory.matches_file(&path)? {
            return Err(unrelated(&path));
        } else if remove {
            at(&path, fs::remove_file(&path))?;
        }
    }
    Ok(())
}

// With the tombstone published and our guards dropped, only this process's two PID files
// may remain. Do not recurse or treat newly-created data as part of the previous operation.
fn finish_locks(data: &Path, data_pin: File) -> Result<(), String> {
    let state = data.join("state");
    let state_pin = pin_data(&state, false)?;
    let pid = format!("{}\n", std::process::id());
    let inspect = |dir: &Path, lock: &str| -> Result<Option<PathBuf>, String> {
        let mut found = None;
        for entry in at(dir, fs::read_dir(dir))? {
            let entry = at(dir, entry)?;
            let name = entry.file_name();
            if dir == data && state_pin.is_some() && name == "state" {
                continue;
            }
            let path = entry.path();
            if name != lock
                || read_private(&path, 11)
                    .map_err(|e| e.to_string())?
                    .as_deref()
                    != Some(pid.as_bytes())
            {
                return Err(unrelated(&path));
            }
            found = Some(path);
        }
        Ok(found)
    };
    let service = inspect(data, "service.lock")?;
    if state_pin.is_some() {
        if let Some(hub) = inspect(&state, "hub.lock")? {
            at(&hub, fs::remove_file(&hub))?;
        }
        drop(state_pin);
        at(&state, fs::remove_dir(&state))?;
    }
    if let Some(service) = service {
        at(&service, fs::remove_file(&service))?;
    }
    drop(data_pin);
    at(data, fs::remove_dir(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fs::tests::{Scratch, grant_world_read, scratch};
    use crate::sys::fs::{ensure_private_dir, write_atomic};
    use crate::sys::lock::{LockOutcome, acquire};

    struct Install {
        scratch: Scratch,
        local: PathBuf,
        layout: Layout,
        paths: Paths,
    }

    impl Install {
        fn new() -> Self {
            let scratch = scratch("purge");
            let local = scratch.canonicalize().unwrap();
            let root = local.join("Cataly");
            let layout = Layout {
                command: root.join("bin").join(BINARY),
                root,
                extension: local.join("omp/extensions/cataly.ts"),
                package: None,
            };
            ensure_private_dir(&layout.root).unwrap();
            super::super::claim_native_root(&layout).unwrap();
            let paths = Paths::resolve(
                |key| (key == "LOCALAPPDATA").then(|| local.as_os_str().to_owned()),
                0,
            )
            .unwrap();
            Self {
                scratch,
                local,
                layout,
                paths,
            }
        }

        fn run(&self, step: Step) -> Result<(), String> {
            run_at(&self.local, &self.layout, &self.paths, step)
        }

        fn write(&self, relative: &str) -> PathBuf {
            let path = self.local.join("CatalyData").join(relative);
            ensure_private_dir(path.parent().unwrap()).unwrap();
            write_atomic(&path, b"private bytes").unwrap();
            path
        }
    }

    #[test]
    fn purge_keeps_live_guards_then_removes_only_its_empty_parents() {
        let i = Install::new();
        let data = i.local.join("CatalyData");
        i.run(Step::Check).unwrap();
        assert!(!data.exists());
        for file in [
            "config.toml",
            ".config.toml.7.0.tmp",
            "secrets/discord-token",
            "secrets/service.env",
            "state/cataly.db",
            "state/cataly.db-wal",
            "state/cataly.db-shm",
            "state/backup/cataly-v3.db",
            "state/backup/.cataly-v4.db.7.1.tmp",
            "state/logs/hub.log.1",
            "state/logs/update.log",
            "state/logs/update.results/1234-1234567890123-0.json",
            "state/files/runs/notices/123456-1.out",
            "state/files/relay/discord-500000000000000012-500000000000000013.txt",
            "state/files/relay/telegram--200-42.1234.txt",
            "state/files/tern/delivery-0123456789abcdef.txt",
            "state/startup/77abcdef76abcdef.json",
            "state/sessions/lead/2026-01-02T03-04-05-678Z_515fa5b2-1621-44d4-bff4-d593ab699986.jsonl",
            "runtime/hub.sock",
        ] {
            i.write(file);
        }
        let service_path = data.join("service.lock");
        let hub_path = i.paths.lock_file();
        let LockOutcome::Acquired(service) = acquire(&service_path).unwrap() else {
            unreachable!()
        };
        let LockOutcome::Acquired(hub) = acquire(&hub_path).unwrap() else {
            unreachable!()
        };
        i.run(Step::Check).unwrap();
        assert_eq!(
            fs::read(data.join("secrets/discord-token")).unwrap(),
            b"private bytes"
        );
        i.run(Step::Remove).unwrap();
        i.run(Step::Remove).unwrap();
        assert!(!i.paths.db_file().exists() && !data.join("secrets").exists());
        assert!(service_path.is_file() && hub_path.is_file());
        drop((service, hub));
        let changed = i.write("state/cataly.db");
        assert!(i.run(Step::Finish).is_err());
        assert!(changed.exists() && service_path.exists() && hub_path.exists());
        fs::remove_file(changed).unwrap();
        write_atomic(&hub_path, b"not a PID").unwrap();
        assert!(i.run(Step::Finish).is_err());
        assert!(service_path.exists());
        drop(acquire(&hub_path).unwrap());
        i.run(Step::Finish).unwrap();
        i.run(Step::Finish).unwrap();
        assert!(!data.exists());
        assert!(i.layout.root.is_dir());
    }

    #[test]
    fn purge_removes_hosted_chat_overlays_and_only_the_analyzer_plugin() {
        use crate::config::session::MemoryBackend;
        use crate::omp::launch;
        use crate::omp::tools::{Eval, Role};

        let i = Install::new();
        let state = &i.paths.state_dir;
        ensure_private_dir(state).unwrap();
        for role in [Role::Lead, Role::Lane, Role::LookOnly] {
            launch::write_overlay(state, None, role, Eval::Deny, MemoryBackend::Omp, None).unwrap();
        }
        launch::analyzer::attach(&mut Vec::new(), state, None);
        let plugin = state.join("omp-lsp/plugin/lsp.json");
        assert!(plugin.is_file());
        i.run(Step::Check).unwrap();
        i.run(Step::Remove).unwrap();
        i.run(Step::Finish).unwrap();
        assert!(!state.exists());
    }

    #[test]
    fn purge_checks_superkit_against_its_archive_and_refuses_foreign_or_linked_members() {
        use std::io::{Cursor, Write as _};

        let i = Install::new();
        let root = i.paths.state_dir.join("superkit");
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let files = [
            ("index.ts", "export default {}"),
            (
                "package.json",
                r#"{"name":"omp-superkit","version":"0.5.6","omp":{"extensions":["./index.ts"]}}"#,
            ),
            ("skills/example/SKILL.md", "skill"),
        ];
        for (name, text) in files {
            zip.start_file(
                format!("omp-superkit/{name}"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        let bytes = zip.finish().unwrap().into_inner();
        let digest = crate::config::sha256_hex(&bytes);
        let dir = root.join(&digest);
        let package = dir.join("omp-superkit");
        for (name, text) in files {
            let path = package.join(name);
            ensure_private_dir(path.parent().unwrap()).unwrap();
            write_atomic(&path, text.as_bytes()).unwrap();
        }
        let license = include_str!("../../../LICENSE").replace("\r\n", "\n");
        for base in [&dir, &package] {
            write_atomic(&base.join("LICENSE"), license.as_bytes()).unwrap();
        }
        write_atomic(&dir.join("package.zip"), &bytes).unwrap();
        let record = format!(
            r#"{{"tag":"v0.5.6","commit":"{}","digest":"{digest}"}}"#,
            "a".repeat(40)
        );
        write_atomic(&dir.join("provenance.json"), record.as_bytes()).unwrap();
        let receipt = dir.join(format!("probe-{}", "b".repeat(64)));
        write_atomic(&receipt, b"ok").unwrap();
        i.run(Step::Check).unwrap();
        write_atomic(&root.join("active.json"), record.as_bytes()).unwrap();
        let unknown = package.join("skills/example/notes.md");
        write_atomic(&unknown, b"mine").unwrap();
        assert!(i.run(Step::Remove).is_err());
        assert_eq!(fs::read(&unknown).unwrap(), b"mine");
        fs::remove_file(unknown).unwrap();
        let member = package.join("skills/example/SKILL.md");
        write_atomic(&member, b"edited").unwrap();
        assert!(i.run(Step::Remove).is_err());
        assert_eq!(fs::read(&member).unwrap(), b"edited");
        write_atomic(&member, b"skill").unwrap();
        let outside = i.local.join("outside");
        fs::hard_link(&member, &outside).unwrap();
        assert!(i.run(Step::Remove).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"skill");
        fs::remove_file(outside).unwrap();
        i.run(Step::Remove).unwrap();
        assert!(!root.exists());
    }

    #[test]
    fn purge_accepts_only_the_private_discord_setup_signal_in_state() {
        let i = Install::new();
        let state = &i.paths.state_dir;
        ensure_private_dir(state).unwrap();
        setup_completion::register(state).unwrap();
        i.run(Step::Check).unwrap();

        let marker = state.join(setup_completion::MARKER);
        for bytes in [b"foreign\n".as_slice(), b"discord", b"discord\nextra"] {
            write_atomic(&marker, bytes).unwrap();
            assert!(i.run(Step::Check).is_err());
        }
        setup_completion::register(state).unwrap();
        grant_world_read(&marker);
        assert!(i.run(Step::Check).is_err());

        let other = Install::new();
        other.write("config.toml");
        setup_completion::register(other.paths.config_file.parent().unwrap()).unwrap();
        assert!(other.run(Step::Check).is_err());
    }

    #[test]
    fn finish_retries_a_partly_removed_pair_without_erasing_a_workspace() {
        let i = Install::new();
        ensure_private_dir(&i.paths.state_dir).unwrap();
        let data = i.local.join("CatalyData");
        let service = data.join("service.lock");
        drop(acquire(&service).unwrap());
        drop(workspace_stream(&i.paths.state_dir, true).unwrap());
        assert!(i.run(Step::Remove).is_err());
        assert!(i.run(Step::Finish).is_err());
        assert!(service.exists() && i.paths.state_dir.is_dir());
        fs::remove_dir(&i.paths.state_dir).unwrap();
        i.run(Step::Finish).unwrap();
        assert!(!data.exists());
    }

    #[test]
    fn redirected_layout_or_foreign_data_blocks_the_whole_purge() {
        let mut i = Install::new();
        let token = i.write("secrets/telegram-token");
        let other = i.local.join("elsewhere");
        assert!(run_at(&other, &i.layout, &i.paths, Step::Remove).is_err());
        for key in [
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_RUNTIME_DIR",
            "CATALY_SOCKET",
        ] {
            let paths = Paths::resolve(
                |name| match name {
                    "LOCALAPPDATA" => Some(i.local.as_os_str().to_owned()),
                    _ if name == key => Some(other.as_os_str().to_owned()),
                    _ => None,
                },
                0,
            )
            .unwrap();
            assert!(run_at(&i.local, &i.layout, &paths, Step::Remove).is_err());
        }
        i.layout.root = other;
        assert!(i.run(Step::Check).is_err());
        i.layout.root = i.local.join("Cataly");
        i.run(Step::Check).unwrap();
        grant_world_read(&token);
        assert!(i.run(Step::Remove).is_err());
        assert_eq!(fs::read(token).unwrap(), b"private bytes");
    }

    #[test]
    fn unknown_data_after_preflight_prevents_even_partial_deletion() {
        for rel in [
            "notes.txt",
            "package/lock",
            "state/worker/project/file",
            "state/logs/notes.txt",
            "state/omp-overlay-other.yml",
            "state/omp-lsp/lsp.json",
            "state/omp-lsp/plugin/index.ts",
            "state/omp-lsp/plugin/rust-analyzer",
            "state/superkit/notes.md",
            "state/logs/update.results/notes.json",
            "state/files/relay/discord-notes.txt",
        ] {
            let i = Install::new();
            let token = i.write("secrets/telegram-token");
            i.run(Step::Check).unwrap();
            let unknown = i.write(rel);
            assert!(i.run(Step::Remove).is_err());
            assert_eq!(fs::read(unknown).unwrap(), b"private bytes");
            assert_eq!(fs::read(token).unwrap(), b"private bytes");
        }
    }

    #[test]
    fn a_junction_or_hard_link_never_authorizes_removal_of_its_target() {
        let i = Install::new();
        let config = i.write("config.toml");
        let outside = i.local.join("outside");
        ensure_private_dir(&outside).unwrap();
        let target = outside.join("cataly.db");
        write_atomic(&target, b"unrelated").unwrap();
        let junction = &i.paths.state_dir;
        let result = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J", r"CatalyData\state", "outside"])
            .current_dir(&*i.scratch)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(i.run(Step::Check).is_err());
        assert!(i.run(Step::Remove).is_err());
        fs::remove_dir(junction).unwrap();
        ensure_private_dir(junction).unwrap();
        fs::hard_link(&target, i.paths.db_file()).unwrap();
        assert!(i.run(Step::Remove).is_err());
        assert!(config.exists() && i.paths.db_file().exists());
        assert_eq!(fs::read(target).unwrap(), b"unrelated");
    }
}
