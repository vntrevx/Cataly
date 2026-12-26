use super::*;

#[test]
fn worker_opens_and_resumes_without_hub_omp() {
    let (mut hub, repo) = lane_hub("");
    let w = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &w, "dev@box", &[]);
    // Keep the configured path but remove only the hub's executable before either probe.
    std::fs::remove_file(hub.root.join("bin/omp")).unwrap();
    start(&mut hub);

    let mut open = json!({
        "key": "remote", "title": "Worker only", "brief": "Review the latch.",
        "checks": [{ "kind": "command", "argv": ["true"] }], "cwd": repo,
    });
    let local = lane(&hub, "open", &open).unwrap_err();
    assert!(local.contains("OMP executable was not found"), "{local}");
    assert!(record(&hub, "remote").is_null());

    let check = lane(&hub, "admission", &json!({"worker": "box"})).unwrap();
    assert_eq!(check["admit"], true, "{check}");
    open["worker"] = "box".into();
    let opened = lane(&hub, "open", &open).unwrap();
    assert_eq!(opened["outcome"], "started", "{opened}");
    let before = record(&hub, "remote");
    assert_eq!(before["worker"], "box");
    assert_worker_headless_launch(&w, "remote");
    hub.until(WAIT, || {
        remote_text(&before)
            .contains("Review the latch.")
            .then_some(())
    });
    hub.stop();

    start(&mut hub);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "remote");
        (rec["live"] == true && rec["lost"].is_null()).then_some(rec)
    });
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["session_file"], before["session_file"]);
    assert_eq!(w.tokens(&before["session_id"]).len(), 2);
    lane(
        &hub,
        "send",
        &json!({"key": "remote", "text": "Check the hinge too."}),
    )
    .unwrap();
    let transcript = hub.until(WAIT, || {
        let text = remote_text(&after);
        text.contains("Check the hinge too.").then_some(text)
    });
    assert_eq!(transcript.matches("Review the latch.").count(), 1);
    hub.stop();
}

/// Hold the worker link just before the scan. A send arriving then must wait for at most
/// that one FIND for the earlier steers, even though neither had a receipt at the beat.
#[test]
fn worker_confirms_queued_steers_in_one_find_before_the_next_send() {
    let (mut hub, repo) = lane_hub("");
    let w = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &w, "dev@box", &[]);
    let data = w.root.join("bin/omp-data");
    std::fs::write(data.join("hold"), "Work session instructions").unwrap();
    std::fs::write(data.join("no-boundary"), "").unwrap();
    let gate = hub.root.join("bin/ssh-data/find");
    let listener = std::os::unix::net::UnixListener::bind(&gate).unwrap();
    listener.set_nonblocking(true).unwrap();
    start(&mut hub);
    lane(
        &hub,
        "open",
        &json!({
            "key":"busy", "title":"Busy worker", "brief":"Review the latch.",
            "checks":[{"kind":"command","argv":["true"]}], "cwd":repo, "worker":"box",
        }),
    )
    .unwrap();
    let rec = record(&hub, "busy");
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let count = |state: &str| -> i64 {
        db.query_row(
            "SELECT count(*) FROM deliveries WHERE target='busy' AND kind='steer' AND state=?1",
            [state],
            |row| row.get(0),
        )
        .unwrap()
    };
    hub.until(WAIT, || {
        let pending: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM deliveries WHERE target='busy' AND state='sent')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        (!pending
            && record(&hub, "busy")["agent"] == "working"
            && remote_text(&rec).contains("Review the latch."))
        .then_some(())
    });
    let messages = [
        "Check the hinge.",
        "Inspect the spring.",
        "Measure the bolt.",
    ];
    for text in &messages[..2] {
        lane(&hub, "send", &json!({"key":"busy", "text":text})).unwrap();
    }
    let held = hub.until(WAIT, || match listener.accept() {
        Ok((stream, _)) => Some(stream),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
        Err(e) => panic!("{e}"),
    });
    assert_eq!(count("sent"), 2);
    let mut send = UnixStream::connect(hub.socket()).unwrap();
    send.set_read_timeout(Some(WAIT)).unwrap();
    let request = json!({"v":1, "id":1, "method":"lane", "params":{
        "op":"send", "key":"busy", "text":messages[2],
    }});
    writeln!(send, "{request}").unwrap();

    // Let OMP append both entries while the one request is still in transit.
    std::fs::remove_file(data.join("no-boundary")).unwrap();
    hub.until(WAIT, || {
        remote_text(&rec).contains(messages[1]).then_some(())
    });
    std::fs::write(data.join("no-boundary"), "").unwrap();
    drop(held);
    let reply = BufReader::new(send).lines().next().unwrap().unwrap();
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert!(reply.get("ok").is_some(), "{reply}");
    hub.until(WAIT, || {
        (count("delivered") == 2 && count("sent") == 1).then_some(())
    });
    std::fs::remove_file(data.join("no-boundary")).unwrap();
    hub.until(WAIT, || (count("delivered") == 3).then_some(()));

    let finds = std::fs::read_to_string(gate.with_extension("log")).unwrap();
    let first: Value = serde_json::from_str(finds.lines().next().unwrap()).unwrap();
    let transcript = remote_text(&rec);
    let prompts = std::fs::read_to_string(data.join("prompts")).unwrap();
    for text in messages {
        assert_eq!(transcript.matches(text).count(), 1);
        assert_eq!(prompts.matches(text).count(), 1);
        let line = prompts.lines().find(|line| line.contains(text)).unwrap();
        let cmd: Value = serde_json::from_str(line).unwrap();
        assert_eq!(cmd["type"], "steer");
        let message = cmd["message"].as_str().unwrap();
        let marker = message.split_whitespace().next().unwrap();
        if text != messages[2] {
            let markers = first["markers"].as_array().unwrap();
            assert!(markers.iter().any(|m| m == marker), "{finds}");
            assert_eq!(finds.matches(marker).count(), 1, "{finds}");
        }
    }
    std::fs::write(data.join("release"), "").unwrap();
    hub.stop();
}
#[test]
fn offline_worker_is_not_a_local_refusal_without_hub_omp() {
    let (mut hub, repo) = lane_hub("");
    let w = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &w, "dev@box", &[]);
    std::fs::remove_file(hub.root.join("bin/omp")).unwrap();
    hub.fixture("ssh", "down", Some(""));
    start(&mut hub);
    let check = lane(&hub, "admission", &json!({"worker": "box"})).unwrap();
    assert_eq!(check["admit"], false, "{check}");
    let detail = check["detail"].as_str().unwrap();
    assert!(detail.contains("box is offline"), "{check}");
    let open = json!({
        "key": "later", "title": "Wait for box", "brief": "Work.",
        "checks": [{ "kind": "command", "argv": ["true"] }],
        "cwd": repo, "worker": "box",
    });
    let queued = lane(&hub, "open", &open).unwrap();
    let outcome = queued["outcome"].as_str().unwrap();
    assert!(outcome.starts_with("queued: box is offline"), "{queued}");
    assert!(record(&hub, "later").is_null());
    hub.stop();
}

#[test]
fn legacy_worker_lane_resumes_without_attempt_records() {
    let (mut hub, repo) = lane_hub("");
    let w = WorkerBox::new(&hub, "box", 22);
    let hub_id = enrol(&hub, &w, "dev@box", &[]);
    start(&mut hub);
    lane(&hub, "open", &json!({"key":"legacy", "title":"Legacy remote", "brief":"Work.", "checks":[{"kind":"command","argv":["true"]}], "cwd":repo,"worker":"box"})).unwrap();
    let before = record(&hub, "legacy");
    hub.stop();
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.execute(
        "UPDATE lanes SET record=json_remove(record, '$.startup_cleanup', '$.pending_reopen') WHERE key='legacy'",
        [],
    )
    .unwrap();
    let journal = hub.state().join("startup");
    if journal.exists() {
        std::fs::remove_dir_all(journal).unwrap();
    }
    std::fs::remove_dir_all(
        w.root
            .join("state/cataly/worker")
            .join(&hub_id)
            .join("attempts"),
    )
    .unwrap();
    start(&mut hub);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "legacy");
        (rec["live"] == true && rec["lost"].is_null()).then_some(rec)
    });
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["session_file"], before["session_file"]);
    assert_eq!(after["run_id"], before["run_id"]);
    assert_eq!(w.tokens(&before["session_id"]).len(), 2);
    hub.stop();
}
