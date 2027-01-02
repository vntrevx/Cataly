use super::*;

pub(super) fn db(hub: &TestHub) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.busy_timeout(WAIT).unwrap();
    db
}

#[test]
fn a_missing_goal_does_not_block_recovery_or_lose_the_live_session() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "review", &json!({}));
    let before = record(&hub, "review");
    hub.stop();
    let id = before["session_id"].as_str().unwrap();
    std::fs::remove_file(data(&hub).join(format!("goal-{id}"))).unwrap();

    start(&mut hub);
    hub.until(Duration::from_secs(10), || {
        hub.json(&["status", "--json"])["resumed"]
            .is_object()
            .then_some(())
    });
    let after = record(&hub, "review");
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["live"], true);
    assert!(after["lost"].is_null());
    set_goal_in_a_turn(&hub, &after, "active");
    lane(&hub, "send", &json!({"key":"review","text":"after-goal"})).unwrap();
    let file = before["session_file"].as_str().unwrap();
    hub.until(WAIT, || {
        std::fs::read_to_string(file)
            .unwrap()
            .contains("after-goal")
            .then_some(())
    });
    assert!(record(&hub, "review")["lost"].is_null());
    hub.stop();
}

/// Crash boundary after the pin and continuation committed together, before the watch sent them.
#[test]
fn a_committed_model_continuation_wakes_the_exact_session_once_without_a_goal() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "switch", &json!({"brief":"initial briefing"}));
    let before = record(&hub, "switch");
    hub.stop();
    let id = before["session_id"].as_str().unwrap();
    std::fs::remove_file(data(&hub).join(format!("goal-{id}"))).unwrap();
    db(&hub)
        .execute_batch(
            "UPDATE lanes SET record=json_set(record, '$.model', 'fake/second') WHERE key='switch';
             INSERT INTO inbox(target,sender,text,urgent,owner,state,created_ms,updated_ms) VALUES
                ('switch','lead','prior follow-up',1,0,'pending',unixepoch()*1000,unixepoch()*1000),
                ('switch','lead','continue interrupted work',1,0,'pending',unixepoch()*1000,unixepoch()*1000);",
        )
        .unwrap();

    for _ in 0..2 {
        start(&mut hub);
        hub.until(WAIT, || {
            hub.json(&["status", "--json"])["resumed"]
                .is_object()
                .then_some(())
        });
        let after = record(&hub, "switch");
        assert_eq!(after["live"], true);
        for field in ["session_id", "session_file", "run_id"] {
            assert_eq!(after[field], before[field]);
        }
        assert_eq!(after["model"], "fake/second");
        assert!(after["pending_model"].is_null());
        let conn = db(&hub);
        hub.until(WAIT, || {
            let delivered: i64 = conn
                .query_row(
                    "SELECT count(*) FROM inbox WHERE target='switch' AND state='delivered'
                     AND text IN ('prior follow-up', 'continue interrupted work')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            (delivered == 2).then_some(())
        });
        hub.stop();
    }
    let prompts = std::fs::read_to_string(data(&hub).join("prompts")).unwrap();
    for text in [
        "initial briefing",
        "prior follow-up",
        "continue interrupted work",
    ] {
        assert_eq!(prompts.matches(text).count(), 1, "{prompts}");
    }
    assert!(prompts.find("prior follow-up") < prompts.find("continue interrupted work"));
}

#[test]
fn restoring_the_bridge_resumes_only_the_waiting_run_without_another_kickoff() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "saved", &json!({"brief": "distinct kickoff"}));
    open(&hub, "retired", &json!({}));
    let before = record(&hub, "saved");
    hub.stop();

    let link = hub.link_bridge();
    let old = hub.root.join("old-bridge.ts");
    std::fs::write(&old, "previous version").unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&old, &link).unwrap();
    start(&mut hub);
    for key in ["saved", "retired"] {
        hub.until(WAIT, || {
            let rec = record(&hub, key);
            (rec["live"] == false && rec["lost"].as_str()?.contains("not this version"))
                .then_some(())
        });
    }
    lane(&hub, "stop", &json!({"key":"retired","reason":"later"})).unwrap();
    std::fs::remove_file(&link).unwrap();
    hub.link_bridge();
    // A normal lane change wakes the existing pass, without waiting for its minute backstop.
    open(&hub, "sibling", &json!({}));
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "saved");
        (rec["live"] == true && rec["lost"].is_null() && goal(&hub, &rec["session_id"]) == "active")
            .then_some(rec)
    });
    for field in ["session_id", "session_file", "run_id"] {
        assert_eq!(after[field], before[field]);
    }
    let prompts = std::fs::read_to_string(data(&hub).join("prompts")).unwrap();
    assert_eq!(prompts.matches("distinct kickoff").count(), 1);
    let launches = std::fs::read_to_string(data(&hub).join("launch")).unwrap();
    let retired = record(&hub, "retired");
    assert_eq!(retired["live"], false);
    assert_eq!(
        launches
            .matches(retired["session_id"].as_str().unwrap())
            .count(),
        1
    );
    hub.stop();
}

#[test]
fn a_lane_waiting_for_a_lease_does_not_block_other_lanes() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "alpha", &json!({"brief": "first kickoff"}));
    open(&hub, "beta", &json!({}));
    let first = record(&hub, "alpha");
    let second = record(&hub, "beta");
    hub.stop();
    let id = &first["session_id"];
    let unknown = format!(r#"{{"held":[],"unknown":[{id}]}}"#);
    hub.fixture("omp", "lease.json", Some(&unknown));
    start(&mut hub);
    hub.until(WAIT, || {
        let pending = record(&hub, "alpha");
        let ready = record(&hub, "beta");
        (pending["live"] == false
            && pending["lost"].as_str()?.contains("lease is unknown")
            && ready["live"] == true
            && ready["session_id"] == second["session_id"]
            && hub.json(&["status", "--json"])["resumed"].is_object())
        .then_some(())
    });
    hub.fixture("omp", "lease.json", None);
    hub.until(WAIT, || {
        let rec = record(&hub, "alpha");
        (rec["live"] == true && rec["session_id"] == *id && rec["run_id"] == first["run_id"])
            .then_some(())
    });
    let prompts = std::fs::read_to_string(data(&hub).join("prompts")).unwrap();
    assert_eq!(prompts.matches("first kickoff").count(), 1);
    hub.stop();
}

#[test]
fn overlapping_reopens_leave_the_accepted_run_and_note_to_its_retry() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "again", &json!({}));
    let before = record(&hub, "again");
    lane(&hub, "stop", &json!({"key":"again"})).unwrap();

    let id = &before["session_id"];
    let unknown = format!(r#"{{"held":[],"unknown":[{id}]}}"#);
    hub.fixture("omp", "lease.json", Some(&unknown));
    hub.fixture("omp", "slow-resume.used", Some(""));
    hub.fixture("omp", "hold-retry-lease", id.as_str());
    let first = reopen::reopen_in_background(&hub, "again", "ACCEPTED-NOTE");
    let refuse_contender = || {
        hub.until(WAIT, || {
            data(&hub).join("rechecking-lease").exists().then_some(())
        });
        let pending = stored_record(&hub, "again");
        let reply = lane(&hub, "reopen", &json!({"key":"again","note":"OTHER-NOTE"})).unwrap();
        assert!(reply.as_str().unwrap().contains("busy"), "{reply}");
        assert_eq!(stored_record(&hub, "again"), pending);
        pending["pending_reopen"].clone()
    };
    let accepted = refuse_contender();
    assert_eq!(accepted["note"], "ACCEPTED-NOTE");

    // Let the first attempt defer, then contend with the pass rather than the requester.
    hub.fixture("omp", "rechecking-lease", None);
    hub.fixture("omp", "hold-retry-lease", None);
    first.set_read_timeout(Some(WAIT)).unwrap();
    let mut line = String::new();
    BufReader::new(first).read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert!(
        reply["ok"].as_str().unwrap().starts_with("recovering:"),
        "{reply}"
    );
    hub.fixture("omp", "hold-retry-lease", id.as_str());
    assert_eq!(refuse_contender(), accepted);

    hub.fixture("omp", "lease.json", None);
    hub.fixture("omp", "hold-retry-lease", None);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "again");
        (rec["live"] == true
            && rec["state"] == "running"
            && stored_record(&hub, "again")["pending_reopen"].is_null())
        .then_some(rec)
    });
    assert_recovery_identity(&before, &after);
    assert_eq!(after["run_id"], accepted["step"]["starting"]["run_id"]);
    assert_eq!(reopen::reopen_count(&hub, "again"), 1);
    assert_eq!(reopen::prompt_count(&hub, "ACCEPTED-NOTE"), 1);
    assert_eq!(reopen::prompt_count(&hub, "OTHER-NOTE"), 0);
    let pids = std::fs::read_to_string(data(&hub).join("resume-pids")).unwrap();
    assert_eq!(pids.lines().count(), 1);
    hub.stop();
}

#[test]
fn a_refused_reopen_does_not_cancel_a_fresh_start() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    hub.fixture("omp", "slow-start", Some(""));
    let mut opening = UnixStream::connect(hub.socket()).unwrap();
    opening.set_write_timeout(Some(WAIT)).unwrap();
    writeln!(
        opening,
        "{}",
        json!({"v":1,"id":1,"method":"lane","params":{
            "op":"open","key":"fresh","title":"Fresh work","brief":"Start fresh."
        }})
    )
    .unwrap();
    hub.until(WAIT, || {
        data(&hub).join("slow-start.used").exists().then_some(())
    });
    let pending = stored_record(&hub, "fresh");
    let reply = lane(&hub, "reopen", &json!({"key":"fresh"})).unwrap();
    assert!(reply.as_str().unwrap().contains("busy"), "{reply}");
    assert_eq!(stored_record(&hub, "fresh"), pending);
    hub.stop();
}

#[test]
fn an_ordinary_close_leaves_pending_recovery_free_to_finish() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "recover", &json!({"brief": "original kickoff"}));
    let before = record(&hub, "recover");
    hub.stop();

    // Gate the lease probe inside the supervised attempt, before it can launch OMP.
    hub.fixture("omp", "slow-resume.used", Some(""));
    hub.fixture("omp", "hold-retry-lease", before["session_id"].as_str());
    start(&mut hub);
    hub.until(WAIT, || {
        data(&hub).join("rechecking-lease").exists().then_some(())
    });
    let pending = stored_record(&hub, "recover");
    let why = lane(&hub, "close", &json!({"key":"recover"})).unwrap_err();
    assert!(why.contains("busy"), "{why}");
    assert_eq!(stored_record(&hub, "recover"), pending);
    assert!(!data(&hub).join("resume-pids").exists());

    hub.fixture("omp", "hold-retry-lease", None);
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["resumed"]
            .is_object()
            .then_some(())
    });
    let after = record(&hub, "recover");
    assert_eq!(after["live"], true);
    assert_eq!(after["recovering"], false);
    assert!(after["lost"].is_null());
    assert_recovery_identity(&before, &after);
    assert_eq!(after["run_id"], before["run_id"]);
    assert_eq!(after["state"], "running");
    assert_eq!(reopen::prompt_count(&hub, "original kickoff"), 1);
    assert_eq!(
        lane(&hub, "close", &json!({"key":"recover"})).unwrap(),
        "closed completed"
    );
    hub.stop();
}

#[test]
fn a_stalled_start_does_not_block_a_siblings_lease_retry() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "alpha", &json!({}));
    open(&hub, "beta", &json!({"brief": "beta kickoff"}));
    let before = record(&hub, "beta");
    hub.stop();

    // Only alpha can launch until beta's lease clears. Its process stalls before hello.
    let id = &before["session_id"];
    hub.fixture("omp", "slow-resume", Some(""));
    hub.fixture(
        "omp",
        "lease.json",
        Some(&format!(r#"{{"held":[],"unknown":[{id}]}}"#)),
    );
    start(&mut hub);
    hub.until(WAIT, || {
        (data(&hub).join("slow-resume.used").exists()
            && record(&hub, "beta")["lost"]
                .as_str()?
                .contains("lease is unknown"))
        .then_some(())
    });
    hub.fixture("omp", "lease.json", None);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "beta");
        (rec["live"] == true && rec["lost"].is_null() && goal(&hub, id) == "active").then_some(rec)
    });
    for field in ["session_id", "session_file", "run_id"] {
        assert_eq!(after[field], before[field]);
    }
    assert_eq!(record(&hub, "alpha")["live"], false);
    assert!(hub.json(&["status", "--json"])["resumed"].is_null());
    // Alpha's child is already launching. Only the explicit stop may interrupt it.
    let pending = stored_record(&hub, "alpha");
    let why = lane(&hub, "close", &json!({"key":"alpha"})).unwrap_err();
    assert!(why.contains("busy"), "{why}");
    assert_eq!(stored_record(&hub, "alpha"), pending);
    lane(
        &hub,
        "stop",
        &json!({"key": "alpha", "reason": "park while recovering"}),
    )
    .unwrap();
    hub.until(WAIT, || {
        (hub.json(&["status", "--json"])["resumed"]["lanes"] == 1).then_some(())
    });
    assert_eq!(record(&hub, "alpha")["state"], "closed");
    let prompts = std::fs::read_to_string(data(&hub).join("prompts")).unwrap();
    assert_eq!(prompts.matches("beta kickoff").count(), 1);
    let launches = std::fs::read_to_string(data(&hub).join("launch")).unwrap();
    assert_eq!(launches.matches(id.as_str().unwrap()).count(), 2);
    hub.stop();
}

#[test]
fn a_pending_reopen_with_a_different_episode_stays_visible_and_does_not_launch() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "mismatch", &json!({}));
    let before = record(&hub, "mismatch");
    hub.stop();
    let conn = db(&hub);
    conn.execute(
        "INSERT INTO startup_episodes(target,session_id,started_ms,deadline_ms,state) \
         VALUES ('lane:mismatch',?1,1,2,'active')",
        [before["session_id"].as_str().unwrap()],
    )
    .unwrap();
    conn.execute(
        "UPDATE lanes SET record = json_set(record, '$.pending_reopen', json(?1)) \
         WHERE key = 'mismatch'",
        [r#"{"episode_ms":3,"note":null,"step":"run_committed"}"#],
    )
    .unwrap();
    start(&mut hub);
    let refused = hub.until(WAIT, || {
        let rec = record(&hub, "mismatch");
        rec["lost"]
            .as_str()?
            .contains("different or missing recovery episode")
            .then_some(rec)
    });
    assert_eq!(refused["live"], false);
    assert_eq!(refused["run_id"], before["run_id"]);
    assert_eq!(
        stored_record(&hub, "mismatch")["pending_reopen"]["episode_ms"],
        3
    );
    let launches = std::fs::read_to_string(data(&hub).join("launch")).unwrap();
    assert_eq!(
        launches
            .matches(before["session_id"].as_str().unwrap())
            .count(),
        1
    );
    hub.stop();
}

#[test]
fn an_exited_local_child_rechecks_an_unknown_lease_and_resumes_once() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "resume", &json!({"brief": "local kickoff"}));
    let before = record(&hub, "resume");
    let id = &before["session_id"];
    let unknown = format!(r#"{{"held":[],"unknown":[{id}]}}"#);
    hub.fixture("omp", "lease-once.json", Some(&unknown));
    assert!(
        Command::new("kill")
            .args(["-KILL", &before["pid"].to_string()])
            .status()
            .unwrap()
            .success()
    );
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "resume");
        (rec["live"] == true && rec["pid"] != before["pid"]).then_some(rec)
    });
    for field in ["session_id", "session_file", "run_id"] {
        assert_eq!(after[field], before[field]);
    }
    let prompts = std::fs::read_to_string(data(&hub).join("prompts")).unwrap();
    assert_eq!(prompts.matches("local kickoff").count(), 1);
    hub.stop();
}

#[test]
fn a_local_exit_waiting_for_the_cap_stays_recovering_until_stopped() {
    let (mut hub, _) = lane_hub("[sessions]\ncap = 1\n");
    start(&mut hub);
    open(&hub, "alpha", &json!({}));
    let before = record(&hub, "alpha");
    assert!(
        Command::new("kill")
            .args(["-KILL", &before["pid"].to_string()])
            .status()
            .unwrap()
            .success()
    );
    hub.until(WAIT, || {
        (record(&hub, "alpha")["recovering"] == true).then_some(())
    });
    open(&hub, "beta", &json!({}));
    let waiting = hub.until(WAIT, || {
        let row = record(&hub, "alpha");
        row["lost"].as_str()?.contains("session cap").then_some(row)
    });
    assert_eq!(waiting["run_id"], before["run_id"]);
    assert_eq!(waiting["recovering"], true);
    assert_eq!(waiting["agent"], "recovering");
    assert!(waiting["continue_with"].is_null());
    lane(&hub, "stop", &json!({"key":"alpha"})).unwrap();
    lane(&hub, "stop", &json!({"key":"beta"})).unwrap();
    let stopped = record(&hub, "alpha");
    assert_eq!(stopped["state"], "closed");
    assert_eq!(stopped["recovering"], false);
    assert_eq!(stopped["continue_with"], "reopen");
    assert!(hub.stop().success());
}

#[test]
fn legacy_lane_resumes_without_a_startup_journal() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "legacy", &json!({}));
    let before = record(&hub, "legacy");
    hub.stop();
    db(&hub).execute("UPDATE lanes SET record = json_remove(record, '$.startup_cleanup', '$.pending_reopen') WHERE key = 'legacy'", []).unwrap();
    std::fs::remove_dir_all(hub.state().join("startup")).unwrap();
    start(&mut hub);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "legacy");
        (rec["live"] == true).then_some(rec)
    });
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["session_file"], before["session_file"]);
    assert_eq!(after["run_id"], before["run_id"]);
    hub.stop();
}

#[test]
fn shutdown_during_recovery_leaves_the_episode_resumable() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "interrupted", &json!({}));
    let before = record(&hub, "interrupted");
    hub.stop();
    hub.fixture("omp", "slow-resume", Some(""));
    start(&mut hub);
    hub.until(WAIT, || {
        data(&hub).join("slow-resume.used").exists().then_some(())
    });
    let deadline: i64 = db(&hub)
        .query_row(
            "SELECT deadline_ms FROM startup_episodes WHERE target = 'lane:interrupted'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    hub.stop();
    let episode: (String, i64) = db(&hub)
        .query_row(
            "SELECT state, deadline_ms FROM startup_episodes WHERE target = 'lane:interrupted'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(episode, ("active".into(), deadline));
    start(&mut hub);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "interrupted");
        (rec["live"] == true && rec["lost"].is_null()).then_some(rec)
    });
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["run_id"], before["run_id"]);
    assert!(
        events_of(&hub, "work.alert")
            .iter()
            .all(|event| !event.to_string().contains("시작이 보류")
                && !event.to_string().contains("시작을 보류"))
    );
    hub.stop();
}

/// The same interrupted recovery, found again only after its window closed (the hub was down for
/// hours), is nobody's live episode any more: the lane resumes in a fresh one instead of holding.
#[test]
fn an_interrupted_recovery_found_past_its_window_resumes_in_a_fresh_episode() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "late", &json!({}));
    let before = record(&hub, "late");
    hub.stop();
    hub.fixture("omp", "slow-resume", Some(""));
    start(&mut hub);
    hub.until(WAIT, || {
        data(&hub).join("slow-resume.used").exists().then_some(())
    });
    hub.stop();
    let aged = db(&hub)
        .execute(
            "UPDATE startup_episodes SET started_ms = started_ms - 7200000, \
             deadline_ms = deadline_ms - 7200000 WHERE target = 'lane:late' AND state = 'active'",
            [],
        )
        .unwrap();
    assert_eq!(aged, 1);
    start(&mut hub);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "late");
        assert_ne!(rec["state"], "held", "{rec}");
        (rec["live"] == true && rec["lost"].is_null()).then_some(rec)
    });
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["run_id"], before["run_id"]);
    hub.until(WAIT, || {
        let state: String = db(&hub)
            .query_row(
                "SELECT state FROM startup_episodes WHERE target = 'lane:late'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        (state == "bound").then_some(())
    });
    hub.stop();
}

/// A reopen on another model runs (O11): the check shows in its status and its episode ends as
/// for any finished reopen. Once the owner continues the lane and its process exits, recovery
/// four minutes into that old window retries normally instead of reading the window and holding
/// at once.
#[test]
fn a_reopen_on_another_model_ends_its_episode_and_a_later_exit_recovers() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "fenced", &json!({}));
    let before = record(&hub, "fenced");
    lane(&hub, "stop", &json!({"key":"fenced","reason":"later"})).unwrap();
    hub.fixture("omp", "model", Some("fake/other"));
    lane(&hub, "reopen", &json!({"key":"fenced"})).unwrap();
    let reopened = hub.until(WAIT, || {
        let rec = record(&hub, "fenced");
        (rec["live"] == true && rec["state"] == "running").then_some(rec)
    });
    assert!(
        reopened["model_check"]
            .as_str()
            .is_some_and(|c| c.starts_with("model mismatch")),
        "{reopened}"
    );
    let episode = |hub: &TestHub| -> (String, i64) {
        db(hub)
            .query_row(
                "SELECT state, started_ms FROM startup_episodes WHERE target = 'lane:fenced'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    hub.until(WAIT, || (episode(&hub).0 == "bound").then_some(()));
    hub.fixture("omp", "model", None);
    lane(
        &hub,
        "stop",
        &json!({"key":"fenced","reason":"retry corrected model"}),
    )
    .unwrap();
    lane(&hub, "reopen", &json!({"key":"fenced"})).unwrap();
    let (_, began) = episode(&hub);
    let running = record(&hub, "fenced");
    assert_eq!(running["state"], "running", "{running}");
    assert!(running["lost"].is_null(), "{running}");
    assert!(running["continue_with"].is_null(), "{running}");
    let status = Command::new("kill")
        .args(["-KILL", &running["pid"].to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let lost = hub.until(WAIT, || {
        let rec = record(&hub, "fenced");
        (!rec["lost"].is_null() && rec["recovering"] == true).then_some(rec)
    });
    assert_eq!(lost["state"], "running", "{lost}");
    assert_eq!(lost["live"], false, "{lost}");
    assert!(lost["continue_with"].is_null(), "{lost}");
    hub.stop();
    // Four minutes into that window: one minute left, less than an attempt and its cleanup. The
    // start time stays, since the pending reopen names its episode by it.
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    db(&hub)
        .execute(
            "UPDATE startup_episodes SET deadline_ms = ?1 WHERE target = 'lane:fenced'",
            [now + 60_000],
        )
        .unwrap();
    start(&mut hub);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "fenced");
        (rec["live"] == true && rec["lost"].is_null() && rec["state"] != "held").then_some(rec)
    });
    assert_eq!(after["session_id"], before["session_id"]);
    let renewed = hub.until(WAIT, || {
        let (state, renewed) = episode(&hub);
        (state == "bound").then_some(renewed)
    });
    assert!(renewed > began, "a fresh episode");
    hub.stop();
}

#[test]
fn held_recovery_keeps_its_first_reason_without_starting_or_alerting_again() {
    let (mut hub, work) = lane_hub("");
    let repo = pushed_repo(&work);
    let tree = work.join("held-tree");
    start(&mut hub);
    open(
        &hub,
        "held",
        &json!({"cwd":repo,"worktree":{"path":tree,"branch":"held","base":"HEAD"}}),
    );
    let original = record(&hub, "held");
    std::fs::write(tree.join("ignored.txt"), "irreplaceable").unwrap();
    lane(&hub, "stop", &json!({"key":"held", "reason":"test"})).unwrap();
    // A process exiting before ready is a rejection, not a slow start. Restoring the
    // executable's capability must not retry that rejection without an owner request.
    hub.fixture("omp", "rpc", None);
    lane(&hub, "reopen", &json!({"key":"held"})).unwrap();
    hub.fixture("omp", "rpc", Some(""));
    let before = record(&hub, "held");
    assert_eq!(before["state"], "held");
    assert_eq!(before["live"], false);
    assert_eq!(before["recovering"], false);
    assert_eq!(before["continue_with"], "reopen");
    assert!(
        before["lost"].as_str().unwrap().contains("Rejected"),
        "{before}"
    );
    assert!(
        before["status"]
            .as_str()
            .unwrap()
            .contains("start failed; work retained")
    );
    assert_eq!(
        stored_record(&hub, "held")["startup_cleanup"],
        "local_reaped"
    );
    assert_recovery_identity(&original, &before);
    assert_eq!(before["run_id"], original["run_id"]);
    assert_eq!(goal(&hub, &original["session_id"]), "paused");
    let alerts = hub.until(WAIT, || {
        let alerts = events_of(&hub, "work.alert");
        (!alerts.is_empty()).then_some(alerts)
    });
    hub.stop();
    start(&mut hub);
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["resumed"]
            .is_object()
            .then_some(())
    });
    let after = record(&hub, "held");
    assert_eq!(after["reason"], before["reason"]);
    assert_eq!(after["lost"], before["lost"]);
    assert_eq!(after["live"], false);
    assert_eq!(
        after["revision"], before["revision"],
        "no new startup attempt"
    );
    assert_eq!(after["pid"], before["pid"]);
    assert_recovery_identity(&original, &after);
    assert_eq!(after["worktrees"], json!([tree]));
    assert_eq!(
        std::fs::read(tree.join("ignored.txt")).unwrap(),
        b"irreplaceable"
    );
    assert_eq!(reopen::reopen_count(&hub, "held"), 0);
    assert_eq!(reopen::prompt_count(&hub, "Do the work."), 1);
    assert_eq!(events_of(&hub, "work.alert"), alerts);
    hub.stop();
}

/// A hub that stops between the fresh-rollback intent and the rollback finishes the rollback at
/// its next start: the unused allocation goes, and no close is saved with the rollback's outcome.
#[test]
fn a_crash_after_the_fresh_rollback_intent_finishes_the_rollback() {
    let (mut hub, _) = lane_hub("");
    hub.env.push((
        "CATALY_FAULT".into(),
        PathBuf::from("lane_after_fresh_rollback_intent"),
    ));
    start(&mut hub);
    // OMP was probed; now it has no rpc-ui, so the fresh attempt fails with its process reaped.
    hub.fixture("omp", "rpc", None);
    let _ = lane(
        &hub,
        "open",
        &json!({
            "key": "fresh-crash",
            "title": "Work fresh-crash",
            "brief": "Do the work.",
            "checks": [{ "kind": "command", "argv": ["true"] }],
        }),
    );
    assert!(!hub.wait_exit(WAIT).success());
    let step: String = db(&hub)
        .query_row(
            "SELECT json_extract(record, '$.intent.step') FROM lanes WHERE key = 'fresh-crash'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(step, "rollback");
    hub.env.retain(|(key, _)| key != "CATALY_FAULT");
    hub.fixture("omp", "rpc", Some(""));
    start(&mut hub);
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["resumed"]
            .is_object()
            .then_some(())
    });
    let left: i64 = db(&hub)
        .query_row(
            "SELECT count(*) FROM lanes WHERE key = 'fresh-crash'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 0, "{}", record(&hub, "fresh-crash"));
    assert!(hub.stop().success());
}

#[test]
fn refused_reopen_leaves_closed_and_parked_lanes_unchanged() {
    for op in ["stop", "close"] {
        let (mut hub, _) = lane_hub("");
        start(&mut hub);
        open(&hub, "closed", &json!({}));
        lane(&hub, op, &json!({"key":"closed", "reason":"owner stop"})).unwrap();
        let before = record(&hub, "closed");
        let file = before["session_file"].as_str().unwrap();
        let contents = std::fs::read(file).unwrap();
        std::fs::remove_file(file).unwrap();
        let refusal = lane(&hub, "reopen", &json!({"key":"closed"})).unwrap();
        assert!(refusal.as_str().unwrap().contains("missing"));
        assert_eq!(record(&hub, "closed"), before);
        std::fs::write(file, contents).unwrap();
        hub.stop();
        start(&mut hub);
        // A new lane completes startup after recover() inspected the retained closed record.
        open(&hub, "witness", &json!({}));
        assert_eq!(record(&hub, "closed"), before);
        assert!(!data(&hub).join("resume-pids").exists());
        hub.stop();
    }
}

fn send_late_work(hub: &TestHub, key: &str) -> Value {
    let before = record(hub, key);
    let file = before["session_file"].as_str().unwrap();
    let receipt = lane(
        hub,
        "send",
        &json!({"key":key,"text":"LATE-WORK","id":"late"}),
    )
    .unwrap();
    hub.until(WAIT, || {
        std::fs::read_to_string(file)
            .unwrap()
            .contains("LATE-WORK")
            .then_some(())
    });
    receipt
}

/// The real batch made it to disk after the hub gave up waiting for its entry.
fn doubt_late_work(hub: &TestHub, key: &str, retained: Option<&str>) {
    let reason =
        "its session went idle and no entry carrying it reached the session file within 30 s";
    let mut conn = db(hub);
    let tx = conn.transaction().unwrap();
    let id: String = tx
        .query_row(
            "UPDATE inbox SET state='in_doubt' WHERE target=?1 AND text='LATE-WORK'
             RETURNING delivery_id",
            [key],
            |row| row.get(0),
        )
        .unwrap();
    tx.execute(
        "UPDATE deliveries SET state='in_doubt', confirmed_ms=NULL, detail=?2 WHERE id=?1",
        [id.as_str(), reason],
    )
    .unwrap();
    let doubt = format!("{reason}; delivery {id}");
    tx.execute(
        "UPDATE lanes SET record=json_set(record, '$.doubt', ?2) WHERE key=?1",
        [key, retained.unwrap_or(&doubt)],
    )
    .unwrap();
    tx.commit().unwrap();
}

#[test]
fn hub_restart_confirms_a_late_work_entry_without_replaying_it() {
    let (mut hub, _) = lane_hub("");
    let keys = ["review", "other"];
    start(&mut hub);
    for key in keys {
        open(&hub, key, &json!({}));
        send_late_work(&hub, key);
    }
    hub.stop();

    // Only the first session's retained reason belongs to the delivery being confirmed.
    let unrelated = "retained steering uncertainty";
    doubt_late_work(&hub, "review", None);
    doubt_late_work(&hub, "other", Some(unrelated));

    start(&mut hub);
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["resumed"]
            .is_object()
            .then_some(())
    });
    for key in keys {
        let after = record(&hub, key);
        assert_eq!(after["live"], true, "{after}");
        let status = hub.json(&["status", "work", key, "--json"]);
        if key == "review" {
            assert!(after["doubt"].is_null(), "{after}");
            assert!(status[0]["delivery_doubt"].is_null(), "{status}");
        } else {
            assert_eq!(after["doubt"], unrelated, "{after}");
            assert!(
                status[0]["delivery_doubt"]
                    .as_str()
                    .unwrap()
                    .contains(unrelated),
                "{status}"
            );
        }
        let receipt = send_late_work(&hub, key);
        assert!(receipt.as_str().unwrap().contains("Delivered"), "{receipt}");
    }
    hub.stop();
    assert_eq!(reopen::prompt_count(&hub, "LATE-WORK"), 2);
}

#[test]
fn close_confirms_a_late_work_entry_before_removing_a_clean_worktree() {
    let (mut hub, work) = lane_hub("");
    let repo = pushed_repo(&work);
    let tree = work.join("late-tree");
    let key = "late-close";
    start(&mut hub);
    open(
        &hub,
        key,
        &json!({"cwd":repo,"worktree":{"path":tree,"branch":key,"base":"HEAD"}}),
    );
    send_late_work(&hub, key);
    hub.stop();

    // A fresh idle watch has no turn events or rechecks left from the send. Seed
    // the doubt after recovery, so close is the first to find the late entry.
    start(&mut hub);
    hub.until(WAIT, || {
        (hub.json(&["status", "--json"])["resumed"].is_object()
            && record(&hub, key)["agent"] == "idle")
            .then_some(())
    });
    doubt_late_work(&hub, key, None);
    assert!(record(&hub, key)["doubt"].is_string());
    lane(&hub, "close", &json!({"key":key,"note":"done"})).unwrap();
    let after = record(&hub, key);
    assert_eq!(after["state"], "closed", "{after}");
    assert!(after["doubt"].is_null(), "{after}");
    assert!(after["delivery_doubt"].is_null(), "{after}");
    assert!(after["receipt"].to_string().contains("removed"), "{after}");
    assert!(!tree.exists(), "{after}");
    hub.stop();
    assert_eq!(reopen::prompt_count(&hub, "LATE-WORK"), 1);
}

#[test]
fn in_doubt_deliveries_allow_lifecycle_settlement_but_keep_worktrees() {
    let (mut hub, work) = lane_hub("");
    let repo = pushed_repo(&work);
    start(&mut hub);
    let keys = ["stop", "close", "settle"];
    for key in keys {
        let tree = work.join(key);
        open(
            &hub,
            key,
            &json!({"cwd":repo,"worktree":{"path":tree,"branch":key,"base":"HEAD"}}),
        );
    }
    hub.stop();
    for key in keys {
        db(&hub).execute("INSERT INTO inbox(target,sender,text,urgent,owner,state,created_ms,updated_ms) VALUES (?1,'owner','uncertain instruction',1,1,'in_doubt',1,1)", [key]).unwrap();
    }
    start(&mut hub);
    hub.until(WAIT, || {
        keys.iter()
            .all(|key| record(&hub, key)["live"] == true)
            .then_some(())
    });
    for key in keys {
        let tree = work.join(key);
        let status = hub.json(&["status", "work", key, "--json"]);
        match key {
            "stop" => {
                lane(&hub, key, &json!({"key":key,"reason":"owner stop"})).unwrap();
            }
            "close" => {
                lane(&hub, "close", &json!({"key":key,"note":"done"})).unwrap();
            }
            "settle" => {
                lane(
                    &hub,
                    "submit",
                    &json!({"key":key,"evidence":"checks complete"}),
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        let after = hub.until(WAIT, || {
            let rec = record(&hub, key);
            (rec["state"] == "closed").then_some(rec)
        });
        assert!(
            status[0]["delivery_doubt"]
                .as_str()
                .unwrap()
                .contains("in doubt"),
            "{status}"
        );
        assert!(tree.exists());
        assert!(after["receipt"].to_string().contains("in doubt"), "{after}");
        let count: i64 = db(&hub)
            .query_row(
                "SELECT count(*) FROM inbox WHERE target=?1 AND state='in_doubt'",
                [key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }
    hub.stop();
}

#[test]
fn delivery_doubt_status_counts_only_target_in_doubt_and_keeps_retained_reason() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    // Park the sessions so the mailbox rows remain unchanged while status reads them.
    for key in ["mixed", "retained", "clear"] {
        open(&hub, key, &json!({}));
        lane(&hub, "stop", &json!({"key":key,"reason":"later"})).unwrap();
    }
    let conn = db(&hub);
    for key in ["mixed", "retained", "clear"] {
        for state in ["pending", "sent", "delivered", "failed"] {
            conn.execute(
                "INSERT INTO inbox(target,sender,text,urgent,owner,state,created_ms,updated_ms) \
                 VALUES (?1,'owner','instruction',0,0,?2,unixepoch()*1000,unixepoch()*1000)",
                [key, state],
            )
            .unwrap();
        }
    }
    for (key, identity) in [
        ("mixed", None),
        ("mixed", Some("in-doubt:notice")),
        ("lane:clear", None),
    ] {
        conn.execute(
            "INSERT INTO inbox(target,sender,text,urgent,owner,identity,state,created_ms,updated_ms) \
             VALUES (?1,'owner','uncertain instruction',1,1,?2,'in_doubt',unixepoch()*1000,unixepoch()*1000)",
            rusqlite::params![key, identity],
        )
        .unwrap();
    }
    conn.execute(
        "UPDATE lanes SET record=json_set(record, '$.doubt', 'retained steering uncertainty') \
         WHERE key='retained'",
        [],
    )
    .unwrap();

    let expected = [
        (
            "mixed",
            json!("2 delivery(s) in doubt; worktrees kept; delivery outcome is unknown"),
        ),
        (
            "retained",
            json!("0 delivery(s) in doubt; worktrees kept; retained steering uncertainty"),
        ),
        ("clear", Value::Null),
    ];
    let all = hub.json(&["status", "work", "--all", "--json"]);
    for (key, doubt) in expected {
        let status = hub.json(&["status", "work", key, "--json"]);
        assert_eq!(status[0]["delivery_doubt"], doubt, "{status}");
        let row = all
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["key"] == key)
            .unwrap();
        assert_eq!(row["delivery_doubt"], doubt, "{row}");
    }
    hub.stop();
}

/// Release a real rpc-ui turn only after its reports and goal change. No final words are
/// required for a handoff; the fake emits `agent_end`, `prompt_result` and `session_settled`.
fn progress_turn(
    hub: &TestHub,
    rec: &Value,
    bridge: &mut Bridge,
    mark: &str,
    needs: &[&str],
    status: &str,
) {
    let key = rec["key"].as_str().unwrap();
    let id = rec["session_id"].as_str().unwrap();
    hub.fixture("omp", "release", None);
    hub.fixture("omp", "hold", Some("progress-turn"));
    hub.fixture("omp", "lane-answer.json", Some("\"\""));
    lane(hub, "send", &json!({"key":key, "text":"progress-turn"})).unwrap();
    let held = data(hub).join(format!("held-{id}"));
    hub.until(WAIT, || {
        (held.exists() && record(hub, key)["agent"] == "working").then_some(())
    });
    for (i, who) in needs.iter().enumerate() {
        let text = format!("{mark}-{i}");
        let reply = bridge.lane_tool(
            &text,
            &rec["session_id"],
            json!({"op":"report", "text":text, "needs":who}),
        );
        assert_eq!(reply["error"], false, "{reply}");
    }
    let file = data(hub).join(format!("goal-{id}"));
    let pending = file.with_extension("tmp");
    std::fs::write(&pending, status).unwrap();
    std::fs::rename(pending, file).unwrap();
    hub.fixture("omp", "release", Some(""));
    let finished = data(hub).join(format!("held-finished-{id}"));
    let (agent, goal) = match status {
        "budget-limited" => ("blocked", "blocked"),
        _ => ("idle", status),
    };
    hub.until(WAIT, || {
        let read = lane(hub, "read", &json!({"key":key})).unwrap();
        (finished.exists() && read["status"] == agent && read["goal"]["status"] == goal)
            .then_some(())
    });
}

#[test]
fn only_a_pause_after_quiet_progress_hands_off_once_to_cataly() {
    let (fake, mut hub, work) = discord_lane_hub_with(|_| "work_threads = 'work'\n".into());
    open(
        &hub,
        "review",
        &json!({"thread":format!("discord:{THREAD}"), "cwd":work}),
    );
    let rec = record(&hub, "review");
    let (mut bridge, _) = hello(&hub, &rec);
    let mut turn = |mark: &str, needs: &[&str], status: &str| {
        progress_turn(&hub, &rec, &mut bridge, mark, needs, status);
    };
    turn("earlier", &["none"], "active");
    turn("no-report", &[], "paused");
    turn("question", &["owner", "none"], "paused");
    turn("decision", &["cataly"], "paused");
    turn("result", &["none"], "paused");

    let (_, received) = lead_received(&hub, "work.reports");
    assert!(received.lines().any(|line| {
        line.contains("review") && line.contains("work.reports") && line.contains("Needs: Cataly")
    }));
    assert_eq!(goal(&hub, &rec["session_id"]), "paused");
    turn("budget", &["none"], "budget-limited");
    let urgent: Vec<_> = work_messages(&hub)
        .into_iter()
        .filter(|(_, wakes, fields, _)| *wakes && fields["lane"] == "review")
        .collect();
    assert_eq!(urgent.len(), 3, "{urgent:?}");
    assert_eq!(urgent[0].0, "question-0");
    assert_eq!(urgent[1].0, "decision-0");
    let (notice, _, fields, body) = &urgent[2];
    assert_eq!(fields["needs"], "lead");
    assert!(notice.contains("paused") && notice.contains("#5") && notice.contains("work.reports"));
    assert!(!notice.contains("result-0") && body.is_none());
    let posts = hub.until(WAIT, || {
        let posts = thread_posts(&fake);
        posts
            .iter()
            .any(|p| p.contains("budget-0"))
            .then_some(posts)
    });
    assert_eq!(posts.iter().filter(|p| p.contains("result-0")).count(), 1);
    assert!(!posts.iter().any(|p| p.contains("work.reports")));
    hub.stop();
}

#[test]
fn paused_progress_without_a_lead_does_not_page_the_owner() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "solo", &json!({}));
    let rec = record(&hub, "solo");
    let (mut bridge, _) = hello(&hub, &rec);
    progress_turn(&hub, &rec, &mut bridge, "private", &["none"], "paused");
    set_goal_in_a_turn(&hub, &rec, "complete");
    assert!(work_messages(&hub).iter().all(|(_, wakes, ..)| !wakes));
    hub.stop();
}

/// The current submission of `key` once its failed check returned it and the lane pass, which
/// looks at least every minute, stored that its session sits idle.
fn idle_after_failed_check(hub: &TestHub, key: &str) -> Value {
    hub.until(Duration::from_secs(90), || {
        let rec = record(hub, key);
        let submission = stored_record(hub, key)["submissions"]
            .as_array()?
            .last()?
            .clone();
        (rec["state"] == "rejected"
            && rec["agent"] == "idle"
            && submission["rejected_idle"]["told"] == false)
            .then_some(submission)
    })
}

#[test]
fn fresh_work_after_a_failed_proof_hands_off_its_paused_progress() {
    let (mut hub, _) = lane_hub("[cataly]\nmodel = 'fake/chat'\n");
    start(&mut hub);
    open(
        &hub,
        "returned",
        &json!({"checks":[{"kind":"command", "argv":["false"]}]}),
    );
    lane(&hub, "submit", &json!({"key":"returned"})).unwrap();
    idle_after_failed_check(&hub, "returned");

    let rec = record(&hub, "returned");
    let (mut bridge, _) = hello(&hub, &rec);
    progress_turn(&hub, &rec, &mut bridge, "revised", &["none"], "paused");
    let (_, received) = lead_received(&hub, "Goal paused after progress #1");
    assert!(received.lines().any(|line| {
        line.contains("returned") && line.contains("work.reports") && line.contains("Needs: Cataly")
    }));
    assert_eq!(record(&hub, "returned")["state"], "rejected");
    assert_eq!(goal(&hub, &rec["session_id"]), "paused");
    hub.stop();
}

/// With the hub down, moves the start of the untold idle stretch stored at `path` back 15 minutes;
/// returns the stretch as its notice must leave it.
fn age_stretch(hub: &TestHub, key: &str, path: &str) -> Value {
    let since: i64 = db(hub)
        .query_row(
            "UPDATE lanes SET record = json_set(record, ?2 || '.since', \
             json_extract(record, ?2 || '.since') - 900000) \
             WHERE key = ?1 AND json_extract(record, ?2 || '.told') = 0 \
             RETURNING json_extract(record, ?2 || '.since')",
            [key, path],
            |row| row.get(0),
        )
        .unwrap();
    json!({ "since": since, "told": true })
}

const RETURNED_STRETCH: &str = "$.submissions[#-1].rejected_idle";

#[test]
fn idle_work_after_a_failed_check_is_told_once_per_submission_across_restarts() {
    let (mut hub, _) = lane_hub("");
    let fake = owner_room(&hub);
    let checks = json!({ "checks": [{ "kind": "command", "argv": ["false"] }] });
    let submit = |hub: &TestHub, key: &str| {
        lane(
            hub,
            "submit",
            &json!({ "key": key, "evidence": "private-proof" }),
        )
        .unwrap()
    };
    let alerts = |hub: &TestHub| alerts_of(hub, "returned", "rejected idle");
    let posts = || {
        fake.bot_messages(CH)
            .iter()
            .filter_map(|message| message["content"].as_str())
            .filter(|text| text.contains("returned") && text.contains("15분"))
            .inspect(|text| assert!(!text.contains("private-proof") && !text.contains("false")))
            .count()
    };
    // Settled deliveries only: one cut off by the next stop could be posted again.
    let told = |hub: &TestHub, times: i64| {
        hub.until(WAIT, || {
            let sent: i64 = db(hub)
                .query_row(
                    "SELECT COUNT(*) FROM event_deliveries d JOIN events e ON e.id = d.event_id \
                     WHERE e.kind = 'work.alert' AND d.state = 'sent' \
                     AND json_extract(e.fields, '$.lane') = 'returned' \
                     AND json_extract(e.fields, '$.what') = 'rejected idle'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            (sent == times).then_some(())
        });
    };
    let stretch = |hub: &TestHub, key: &str| {
        stored_record(hub, key)["submissions"][0]["rejected_idle"].clone()
    };
    start(&mut hub);
    // The pass reads lanes in key order, so a change it makes to `witness` comes after its look
    // at `returned`.
    for key in ["returned", "witness"] {
        open(&hub, key, &checks);
        set_goal_in_a_turn(&hub, &record(&hub, key), "complete");
        submit(&hub, key);
    }
    let first = idle_after_failed_check(&hub, "returned");
    idle_after_failed_check(&hub, "witness");
    hub.stop();
    assert!(alerts(&hub).is_empty(), "told before 15 minutes");

    let aged = age_stretch(&hub, "returned", RETURNED_STRETCH);
    start(&mut hub);
    told(&hub, 1);
    assert_eq!(posts(), 1);
    assert!(alerts(&hub)[0].1, "urgent");
    hub.stop();
    assert_eq!(stretch(&hub, "returned"), aged);

    start(&mut hub);
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["resumed"]
            .is_object()
            .then_some(())
    });
    assert_eq!(record(&hub, "returned")["live"], true);
    // Only a pass during or after this turn changes the witness's stretch.
    let before = idle_after_failed_check(&hub, "witness");
    set_goal_in_a_turn(&hub, &record(&hub, "witness"), "complete");
    hub.until(Duration::from_secs(90), || {
        (stretch(&hub, "witness") != before["rejected_idle"]).then_some(())
    });
    assert_eq!(stretch(&hub, "returned"), aged);
    assert_eq!(alerts(&hub).len(), 1, "told again after a restart");

    submit(&hub, "returned");
    let second = idle_after_failed_check(&hub, "returned");
    assert_ne!(second["id"], first["id"]);
    hub.stop();
    assert_eq!(alerts(&hub).len(), 1, "the new wait began already over");
    age_stretch(&hub, "returned", RETURNED_STRETCH);
    start(&mut hub);
    told(&hub, 2);
    hub.stop();
    assert_eq!((alerts(&hub).len(), posts()), (2, 2));
}

/// Continue covers only the wait it starts: a later turn brings back the active-goal notice.
/// Failed work inside an active goal is told once, as failed work.
#[test]
fn a_continued_wait_stays_quiet_until_a_later_turn_and_failed_goal_work_pages_once() {
    let (mut hub, work) = lane_hub("");
    let fake = owner_room(&hub);
    // Any message ID after Discord's epoch; its thread shares it.
    let thread = "900000000000000001";
    fake.put(FakeDiscord::message(
        CH,
        900_000_000_000_000_001,
        OWNER,
        "start work",
    ));
    fake.start_thread(CH, thread, "cataly");
    let failing = json!({ "checks": [{ "kind": "command", "argv": ["false"] }] });
    let reviewed = json!({
        "checks": [{ "kind": "owner", "text": "inspect the notes" }],
        "thread": format!("discord:{thread}"),
        "cwd": work,
    });
    let submit = |hub: &TestHub, key: &str| lane(hub, "submit", &json!({ "key": key })).unwrap();
    let stored = |hub: &TestHub, key: &str| stored_record(hub, key);
    let goal_alerts = |hub: &TestHub, key: &str| alerts_of(hub, key, "goal idle").len();
    let failed_alerts = |hub: &TestHub, key: &str| alerts_of(hub, key, "rejected idle").len();
    start(&mut hub);
    // The pass reads lanes in key order: `failed`, `waiting`, then `witness`.
    for (key, extra, goal) in [
        ("failed", &failing, "active"),
        ("waiting", &reviewed, "active"),
        ("witness", &failing, "complete"),
    ] {
        open(&hub, key, extra);
        set_goal_in_a_turn(&hub, &record(&hub, key), goal);
        submit(&hub, key);
    }
    idle_after_failed_check(&hub, "failed");
    idle_after_failed_check(&hub, "witness");
    let card = fake.wait(WAIT, |f| {
        f.bot_messages(thread).into_iter().find(|m| {
            m["content"]
                .as_str()
                .is_some_and(|text| text.contains("inspect the notes"))
                && m["components"].as_array().is_some_and(|c| !c.is_empty())
        })
    });
    let proceed = card["components"][0]["components"][1]["custom_id"]
        .as_str()
        .unwrap();
    fake.press(OWNER, thread, card["id"].as_str().unwrap(), proceed);
    let covered = hub.until(Duration::from_secs(90), || {
        let stretch = stored(&hub, "waiting")["submissions"][0]["rejected_idle"].clone();
        (stretch["told"] == true).then_some(stretch)
    });
    hub.stop();
    age_stretch(&hub, "failed", RETURNED_STRETCH);

    start(&mut hub);
    hub.until(WAIT, || (failed_alerts(&hub, "failed") == 1).then_some(()));
    // A change to the witness's stretch proves a pass looked at the two lanes before it.
    let before = idle_after_failed_check(&hub, "witness");
    set_goal_in_a_turn(&hub, &record(&hub, "witness"), "complete");
    hub.until(Duration::from_secs(90), || {
        (stored(&hub, "witness")["submissions"][0]["rejected_idle"] != before["rejected_idle"])
            .then_some(())
    });
    let waiting = stored(&hub, "waiting");
    assert_eq!(waiting["submissions"][0]["rejected_idle"], covered);
    assert!(waiting["watch"]["goal_idle"].is_null(), "{waiting}");
    assert_eq!(
        goal_alerts(&hub, "waiting") + failed_alerts(&hub, "waiting"),
        0
    );
    assert_eq!(goal_alerts(&hub, "failed"), 0, "one notice for one wait");
    let failed = stored(&hub, "failed");
    assert!(failed["watch"]["goal_idle"].is_null(), "{failed}");
    assert_eq!(failed_alerts(&hub, "failed"), 1);

    set_goal_in_a_turn(&hub, &record(&hub, "waiting"), "active");
    hub.until(Duration::from_secs(90), || {
        (stored(&hub, "waiting")["watch"]["goal_idle"]["told"] == false).then_some(())
    });
    hub.stop();
    age_stretch(&hub, "waiting", "$.watch.goal_idle");
    start(&mut hub);
    hub.until(WAIT, || (goal_alerts(&hub, "waiting") == 1).then_some(()));
    assert_eq!(failed_alerts(&hub, "waiting"), 0);
    hub.stop();
}
