//! Worker update replies through the real CLI, in both text and JSON.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

#[cfg(unix)]
use std::io::{BufRead as _, BufReader, Write as _};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::time::Duration;

use serde_json::Value;
#[cfg(unix)]
use serde_json::json;
use support::TestHub;

#[cfg(unix)]
fn assert_update_reply(reply: Value, code: i32, text: &str) {
    let hub = TestHub::new("");
    let socket = hub.socket();
    let dir = socket.parent().unwrap();
    std::fs::create_dir_all(dir).unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    let expected = reply.clone();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(support::patience(Duration::from_secs(5))))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "worker.update");
            let response = json!({"v": 1, "id": request["id"], "ok": reply});
            writeln!(stream, "{response}").unwrap();
        }
    });
    let plain = hub.cli(&["worker", "update"]);
    let machine = hub.cli(&["worker", "update", "--json"]);

    assert_eq!(plain.status.code(), Some(code), "{plain:?}");
    assert_eq!(machine.status.code(), Some(code), "{machine:?}");
    assert_eq!(plain.stdout, text.as_bytes());
    let decoded: Value = serde_json::from_slice(&machine.stdout).unwrap();
    assert_eq!(decoded, expected);
    let stderr = if code == 1 {
        "cataly: an update failed\n"
    } else {
        ""
    };
    assert_eq!(plain.stderr, stderr.as_bytes());
    assert_eq!(machine.stderr, stderr.as_bytes());
    server.join().unwrap();
}

#[test]
#[cfg(unix)]
fn worker_update_exit_status_matches_in_text_and_json() {
    let failed = json!(["bad", {"at_ms": 1, "result": "failed", "reason": "held: no network"}]);
    let updated =
        json!(["good", {"at_ms": 2, "result": "updated", "from": "0.2.8", "to": "0.2.10"}]);
    assert_update_reply(
        json!({"results": [failed, updated], "done": true}),
        1,
        "bad: failed: held: no network\ngood: updated 0.2.8 → 0.2.10\n",
    );
    assert_update_reply(
        json!({"results": [updated], "done": true}),
        0,
        "good: updated 0.2.8 → 0.2.10\n",
    );
    assert_update_reply(
        json!({"results": [failed], "done": false}),
        1,
        "bad: failed: held: no network\nworker updates are running; see the panel or `cataly status workers`\n",
    );
    assert_update_reply(
        json!({"results": [updated], "done": false}),
        0,
        "good: updated 0.2.8 → 0.2.10\nworker updates are running; see the panel or `cataly status workers`\n",
    );
    assert_update_reply(
        json!({"skipped": "this hub is not a published release build"}),
        0,
        "this hub is not a published release build\n",
    );
}

#[test]
#[cfg(windows)]
fn worker_update_uses_the_native_owner_connection() {
    let mut hub = TestHub::new("");
    hub.start();
    let machine = hub.cli(&["worker", "update", "--json"]);
    let plain = hub.cli(&["worker", "update"]);
    assert!(machine.status.success(), "{machine:?}");
    assert!(plain.status.success(), "{plain:?}");
    assert!(machine.stderr.is_empty() && plain.stderr.is_empty());
    let reply: Value = serde_json::from_slice(&machine.stdout).unwrap();
    if let Some(note) = reply["skipped"].as_str() {
        assert!(note.contains("not a published release build"), "{note}");
        assert_eq!(plain.stdout, format!("{note}\n").as_bytes());
    } else {
        assert_eq!(reply, serde_json::json!({"done": true, "results": []}));
        assert!(plain.stdout.is_empty());
    }
    assert!(hub.stop().success());
}
