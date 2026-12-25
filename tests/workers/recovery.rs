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
