use std::io::{BufRead, BufReader, Error, ErrorKind, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cigar_windows_ipc::{PrivateStorageDirectory, create_owner_only_credential_file};

use super::{TestHub, patience};

pub(super) fn create_private_dir(path: &Path) {
    PrivateStorageDirectory::open(path, true).unwrap();
}

pub(super) fn private_new(path: &Path) -> std::fs::File {
    let parent = path.parent().unwrap().canonicalize().unwrap();
    create_owner_only_credential_file(&parent.join(path.file_name().unwrap())).unwrap()
}

pub(super) fn sandbox_env(command: &mut Command, root: &Path) {
    for key in ["SystemRoot", "SystemDrive", "WINDIR", "COMSPEC", "PATHEXT"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .current_dir(root)
        .env("USERPROFILE", root.join("home"))
        .env("APPDATA", root.join("roaming"))
        .env("LOCALAPPDATA", root.join("local"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("TEMP", root.join("temp"))
        .env("TMP", root.join("temp"));
}

/// Use the installed binary's authenticated named-pipe transport, exactly as the extension does.
/// The relay process has no launch token or bridge privileges; this connects as the owner CLI.
pub(super) fn request(hub: &TestHub, line: &str, limit: Duration) -> Option<String> {
    let mut command = hub.command(&["--internal-bridge-pipe"]);
    let mut child = command
        .arg(hub.socket())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let line = line.to_owned();
    let (tx, rx) = mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        let result = (|| {
            let mut ready = String::new();
            output.read_line(&mut ready)?;
            if ready != "\n" {
                return Err(Error::new(ErrorKind::NotConnected, "pipe not ready"));
            }
            writeln!(input, "{line}")?;
            input.flush()?;
            let mut response = String::new();
            output.read_line(&mut response)?;
            Ok((!response.is_empty()).then_some(response))
        })();
        let _ = tx.send(result);
    });
    let reply = rx.recv_timeout(patience(limit));
    let _ = child.kill();
    let _ = child.wait();
    reader.join().unwrap();
    reply.ok()?.ok().flatten()
}

pub(super) fn end_hub(hub: &mut TestHub) {
    // A hub.restart successor is not a Child of the test, but owns this sandbox's unique pipe.
    // Give the owner stop priority even when no directly spawned process remains.
    let deadline = Instant::now() + Duration::from_secs(10);
    while let Some(reply) = hub.try_request(r#"{"v":1,"id":1,"method":"hub.stop","params":{}}"#) {
        if !reply.contains(r#""code":"busy""#) || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Some(mut child) = hub.child.take() {
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    let lock = hub.state().join("hub.lock");
    while std::fs::File::open(&lock).is_ok_and(|file| {
        matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        )
    }) && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
}
