use super::*;

pub(super) fn db(hub: &TestHub) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.busy_timeout(WAIT).unwrap();
    db
}

#[test]
fn a_local_lane_waits_for_the_matching_bridge_without_a_second_hub_restart() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    for key in ["resume", "cancel"] {
        open(&hub, key, &json!({}));
    }
    let before = record(&hub, "resume");
    hub.stop();

    let link = hub.link_bridge();
    let current = std::fs::read_link(&link).unwrap();
    let stale = hub.private_file("earlier-bridge", "earlier version");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&stale, &link).unwrap();
    start(&mut hub);
    let pid = hub.pid();
    for key in ["resume", "cancel"] {
        hub.until(WAIT, || {
            let rec = record(&hub, key);
            (rec["live"] == false && rec["lost"].as_str()?.contains("not this version"))
                .then_some(())
        });
    }
    lane(
        &hub,
        "stop",
        &json!({"key":"cancel","reason":"owner stopped while waiting"}),
    )
    .unwrap();
    assert_eq!(std::fs::read_link(&link).unwrap(), stale);

    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&current, &link).unwrap();
    let after = recovered(&hub, &before);
    assert_eq!(hub.pid(), pid);
    for field in ["run_id", "session_id", "session_file"] {
        assert_eq!(after[field], before[field], "{field}");
    }
    let transcript = std::fs::read_to_string(after["session_file"].as_str().unwrap()).unwrap();
    assert_eq!(transcript.matches("Work session instructions").count(), 1);
    let cancelled = record(&hub, "cancel");
    assert_eq!(cancelled["state"], "closed");
    assert_eq!(cancelled["live"], false);
    hub.stop();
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
    stall_resumes(&hub);
    start(&mut hub);
    hub.until(WAIT, || {
        data(&hub).join("resume-started").exists().then_some(())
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
    std::fs::rename(hub.root.join("bin/omp-real"), hub.root.join("bin/omp")).unwrap();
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
    stall_resumes(&hub);
    start(&mut hub);
    hub.until(WAIT, || {
        data(&hub).join("resume-started").exists().then_some(())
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
    std::fs::rename(hub.root.join("bin/omp-real"), hub.root.join("bin/omp")).unwrap();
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

fn active_lane(hub: &TestHub, key: &str) -> Value {
    hub.until(WAIT, || {
        let rec = record(hub, key);
        (rec["state"] == "running" && rec["agent"] == "idle" && rec["goal"] == "active")
            .then_some(rec)
    })
}

fn kill_lane(rec: &Value) {
    signal_lane(rec, "-KILL");
}

fn signal_lane(rec: &Value, signal: &str) {
    let pid = rec["pid"].as_u64().unwrap();
    assert!(pid > 1);
    assert!(
        Command::new("kill")
            .args([signal, &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
}

fn recovered(hub: &TestHub, before: &Value) -> Value {
    hub.until(WAIT, || {
        let rec = record(hub, before["key"].as_str().unwrap());
        (rec["pid"] != before["pid"]
            && rec["live"] == true
            && rec["state"] == "running"
            && rec["agent"] == "idle"
            && rec["goal"] == "active"
            && rec["lost"].is_null())
        .then_some(rec)
    })
}

#[test]
fn a_local_exit_resumes_only_its_run_and_a_second_quick_exit_stays_lost() {
    let (mut hub, work) = lane_hub("");
    let repo = pushed_repo(&work);
    let tree = work.join("lane-tree");
    start(&mut hub);
    let pid = hub.pid();
    open(
        &hub,
        "local",
        &json!({"cwd":repo,"worktree":{"path":tree,"branch":"local","base":"HEAD"}}),
    );
    open(&hub, "sibling", &json!({}));
    let before = active_lane(&hub, "local");
    let sibling = record(&hub, "sibling");
    std::fs::write(tree.join("a.txt"), "not committed").unwrap();

    kill_lane(&before);
    let after = recovered(&hub, &before);
    assert_eq!(hub.pid(), pid);
    for field in ["session_id", "session_file", "cwd", "worktrees", "run_id"] {
        assert_eq!(after[field], before[field], "{field}");
    }
    assert_eq!(
        std::fs::read_to_string(tree.join("a.txt")).unwrap(),
        "not committed"
    );
    let next = json!({"key":"local","text":"continue locally","id":"next"});
    lane(&hub, "send", &next).unwrap();
    lane(&hub, "send", &next).unwrap();
    lane(
        &hub,
        "send",
        &json!({"key":"sibling","text":"sibling still here"}),
    )
    .unwrap();
    hub.until(WAIT, || {
        (holds(&after["session_file"], "continue locally")
            && holds(&sibling["session_file"], "sibling still here"))
        .then_some(())
    });
    assert_eq!(record(&hub, "sibling")["pid"], sibling["pid"]);
    let transcript = std::fs::read_to_string(before["session_file"].as_str().unwrap()).unwrap();
    assert_eq!(transcript.matches("Work session instructions").count(), 1);
    assert_eq!(transcript.matches("continue locally").count(), 1);
    let prompts = std::fs::read_to_string(data(&hub).join("prompts")).unwrap();
    assert_eq!(prompts.matches("continue locally").count(), 1);
    assert_eq!(events_of(&hub, "work.alert"), [] as [Value; 0]);
    hub.until(WAIT, || {
        let events = events_of(&hub, "work.ended");
        (events.len() == 1 && events[0]["urgent"] == false).then_some(())
    });

    kill_lane(&active_lane(&hub, "local"));
    let ended = hub.until(WAIT, || {
        let events = events_of(&hub, "work.ended");
        (events.len() >= 2).then_some(events)
    });
    assert_eq!(ended.len(), 2);
    assert_eq!(ended[1]["urgent"], true);
    assert!(ended[1]["text"].as_str().unwrap().contains("again"));
    let lost = record(&hub, "local");
    assert_eq!(lost["live"], false);
    assert_eq!(lost["state"], "held");
    assert_eq!(lost["continue_with"], "reopen");
    assert_eq!(lost["run_id"], before["run_id"]);
    hub.stop();
    start(&mut hub);
    active_lane(&hub, "sibling");
    assert_eq!(record(&hub, "local")["state"], "held");
    assert_eq!(record(&hub, "local")["live"], false);
    assert_eq!(
        std::fs::read_to_string(data(&hub).join("resume-pids"))
            .unwrap()
            .lines()
            .count(),
        2,
        "only the sibling resumed on hub restart"
    );
    hub.stop();
}

#[test]
fn a_local_output_eof_waits_for_exit_and_keeps_the_final_write() {
    let (mut hub, _) = lane_hub("");
    hub.fixture("omp", "close-output", Some(""));
    start(&mut hub);
    open(&hub, "eof", &json!({}));
    let before = active_lane(&hub, "eof");
    lane(
        &hub,
        "send",
        &json!({"key":"eof","text":"CLOSE_OUTPUT","id":"last"}),
    )
    .unwrap();
    let after = recovered(&hub, &before);
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["run_id"], before["run_id"]);
    let text = std::fs::read_to_string(before["session_file"].as_str().unwrap()).unwrap();
    assert!(text.contains("saved after output closed"));
    assert_eq!(text.matches("CLOSE_OUTPUT").count(), 1);
    assert_eq!(events_of(&hub, "work.alert"), [] as [Value; 0]);
    hub.stop();
}

#[test]
fn a_thread_message_during_local_recovery_reaches_the_same_session_once() {
    let fake = FakeDiscord::start();
    let (mut hub, _) = thread_lane(&fake);
    open(
        &hub,
        "recover",
        &json!({"thread": format!("discord:{THREAD}")}),
    );
    let before = active_lane(&hub, "recover");
    hub.until(WAIT, || {
        (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
    });
    // Keep the replacement before ready while Discord hands off the owner's message.
    stall_resumes(&hub);
    std::fs::write(
        hub.root.join("bin/omp"),
        r#"#!/bin/sh
bin=$(dirname "$0")
for arg do
    case "$arg" in --resume=*)
        touch "$bin/omp-data/resume-started"
        while [ -f "$bin/omp-data/resume-started" ]; do sleep 0.05; done ;;
    esac
done
exec "$bin/omp-real" "$@"
"#,
    )
    .unwrap();
    kill_lane(&before);
    let gate = data(&hub).join("resume-started");
    hub.until(WAIT, || gate.exists().then_some(()));
    let id = live_id();
    let text = "owner instruction during recovery";
    fake.say(FakeDiscord::message(THREAD, id, OWNER, text));
    hub.until(WAIT, || {
        let pending: bool = db(&hub)
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM inbox WHERE target='recover' AND owner=1 \
                 AND state='pending' AND instr(text,?1)>0)",
                [text],
                |row| row.get(0),
            )
            .unwrap();
        pending.then_some(())
    });
    std::fs::remove_file(gate).unwrap();
    let after = recovered(&hub, &before);
    assert_eq!(after["session_id"], before["session_id"]);
    hub.until(WAIT, || {
        (handed(&hub, id) && holds(&before["session_file"], text)).then_some(())
    });
    let prompts = std::fs::read_to_string(data(&hub).join("prompts")).unwrap();
    assert_eq!(prompts.matches(text).count(), 1);
    assert_eq!(events_of(&hub, "work.alert"), [] as [Value; 0]);
    hub.stop();
}

#[test]
fn an_owner_stop_cancels_local_recovery_without_blocking_a_sibling() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "stall", &json!({}));
    open(&hub, "sibling", &json!({}));
    let before = active_lane(&hub, "stall");
    let sibling = record(&hub, "sibling");
    stall_resumes(&hub);
    kill_lane(&before);
    hub.until(WAIT, || {
        data(&hub).join("resume-started").exists().then_some(())
    });
    lane(&hub, "send", &json!({"key":"sibling","text":"not blocked"})).unwrap();
    hub.until(WAIT, || {
        holds(&sibling["session_file"], "not blocked").then_some(())
    });
    lane(&hub, "stop", &json!({"key":"stall","reason":"owner stop"})).unwrap();
    let after = record(&hub, "stall");
    assert_eq!(after["live"], false);
    assert_eq!(after["state"], "closed");
    assert_eq!(after["run_id"], before["run_id"]);
    assert_eq!(after["session_file"], before["session_file"]);
    assert_eq!(events_of(&hub, "work.alert"), [] as [Value; 0]);
    hub.stop();
}

#[test]
fn an_owner_stop_during_kickoff_confirmation_parks_without_a_second_prompt() {
    let (mut hub, _) = lane_hub("");
    hub.fixture("omp", "noentry", Some(""));
    start(&mut hub);
    let mut request = UnixStream::connect(hub.socket()).unwrap();
    request.set_read_timeout(Some(WAIT)).unwrap();
    writeln!(
        request,
        "{}",
        json!({"v":1,"id":1,"method":"lane","params":{
            "op":"open","key":"kickoff","title":"Pending kickoff","brief":"Do the work.",
            "checks":[{"kind":"command","argv":["true"]}]
        }})
    )
    .unwrap();
    let prompts = data(&hub).join("prompts");
    hub.until(WAIT, || {
        std::fs::read_to_string(&prompts)
            .ok()?
            .contains("Work session instructions")
            .then_some(())
    });
    lane(&hub, "stop", &json!({"key":"kickoff","reason":"stop now"})).unwrap();
    let mut reply = String::new();
    BufReader::new(request).read_line(&mut reply).unwrap();
    assert!(reply.contains("unconfirmed"), "{reply}");
    let after = record(&hub, "kickoff");
    assert_eq!(after["state"], "closed");
    assert_eq!(after["live"], false);
    assert_eq!(
        std::fs::read_to_string(prompts)
            .unwrap()
            .matches("Work session instructions")
            .count(),
        1
    );
    hub.stop();
}

#[test]
fn a_stop_of_the_committed_run_interrupts_its_pending_reopen_note() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "note", &json!({}));
    lane(&hub, "stop", &json!({"key":"note","reason":"later"})).unwrap();
    let before = record(&hub, "note");
    hub.fixture("omp", "noentry", Some(""));
    let mut request = UnixStream::connect(hub.socket()).unwrap();
    request.set_read_timeout(Some(WAIT)).unwrap();
    writeln!(
        request,
        "{}",
        json!({"v":1,"id":1,"method":"lane","params":{"op":"reopen","key":"note","note":"pending-note"}})
    )
    .unwrap();
    let committed = hub.until(WAIT, || {
        let rec = record(&hub, "note");
        (rec["run_id"] != before["run_id"]
            && std::fs::read_to_string(data(&hub).join("prompts"))
                .ok()?
                .contains("pending-note"))
        .then_some(rec)
    });
    lane(&hub, "stop", &json!({"key":"note","reason":"stop now"})).unwrap();
    let mut reply = String::new();
    BufReader::new(request).read_line(&mut reply).unwrap();
    assert!(reply.contains("reopen interrupted"), "{reply}");
    let after = record(&hub, "note");
    assert_eq!(after["run_id"], committed["run_id"]);
    assert_eq!(after["state"], "closed");
    assert_eq!(after["live"], false);
    hub.stop();
}

#[test]
fn stopping_a_lane_as_the_bridge_returns_does_not_report_a_start_failure() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "waiting", &json!({}));
    let before = record(&hub, "waiting");
    hub.stop();
    stall_resumes(&hub);
    let link = hub.link_bridge();
    let current = std::fs::read_link(&link).unwrap();
    let stale = hub.private_file("earlier-bridge", "earlier version");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&stale, &link).unwrap();
    start(&mut hub);
    hub.until(WAIT, || {
        record(&hub, "waiting")["lost"]
            .as_str()?
            .contains("not this version")
            .then_some(())
    });
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&current, &link).unwrap();
    hub.until(WAIT, || {
        data(&hub).join("resume-started").exists().then_some(())
    });
    lane(
        &hub,
        "stop",
        &json!({"key":"waiting","reason":"owner stop"}),
    )
    .unwrap();
    let after = record(&hub, "waiting");
    assert_eq!(after["state"], "closed");
    assert_eq!(after["live"], false);
    assert_eq!(after["run_id"], before["run_id"]);
    assert_eq!(after["session_file"], before["session_file"]);
    assert_eq!(events_of(&hub, "work.alert"), [] as [Value; 0]);
    hub.stop();
}

#[test]
fn a_local_exit_does_not_restart_a_paused_or_budget_blocked_goal() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    let goals = [
        ("paused", "paused", "idle"),
        ("blocked", "budget-limited", "blocked"),
    ];
    for (key, status, agent) in goals {
        open(&hub, key, &json!({}));
        let before = active_lane(&hub, key);
        set_goal_in_a_turn(&hub, &before, status);
        hub.until(WAIT, || {
            let rec = record(&hub, key);
            (rec["agent"] == agent && rec["goal"] == key).then_some(())
        });
        kill_lane(&before);
        hub.until(WAIT, || {
            let rec = record(&hub, key);
            (rec["live"] == false && rec["state"] == "held").then_some(())
        });
        assert_eq!(goal(&hub, &before["session_id"]), status);
    }
    hub.stop();
    start(&mut hub);
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["resumed"]
            .is_object()
            .then_some(())
    });
    for (key, status, _) in goals {
        let held = record(&hub, key);
        assert_eq!(held["state"], "held");
        assert_eq!(held["live"], false);
        assert_eq!(goal(&hub, &held["session_id"]), status);
    }
    assert!(!data(&hub).join("resume-pids").exists());
    hub.stop();
}

#[test]
fn an_exit_before_the_paused_goal_readback_stays_held_across_a_hub_restart() {
    // On a failing assertion let the responder handle the sandbox's graceful shutdown.
    struct ContinueOnDrop(Option<u64>);
    impl Drop for ContinueOnDrop {
        fn drop(&mut self) {
            if let Some(pid) = self.0 {
                let _ = Command::new("kill")
                    .args(["-CONT", &pid.to_string()])
                    .status();
            }
        }
    }

    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "stale", &json!({}));
    let before = active_lane(&hub, "stale");
    // Stop only the RPC responder. Its background poller still publishes a turn,
    // invalidating the old Active snapshot, but no get_state can report the pause.
    signal_lane(&before, "-STOP");
    let mut stopped = ContinueOnDrop(before["pid"].as_u64());
    set_goal_in_a_turn(&hub, &before, "paused");
    hub.until(WAIT, || {
        let rec = record(&hub, "stale");
        (rec["agent"] == "unknown" && rec["goal"] == "active").then_some(())
    });
    kill_lane(&before);
    stopped.0 = None;
    hub.until(WAIT, || {
        (record(&hub, "stale")["state"] == "held").then_some(())
    });
    hub.stop();
    start(&mut hub);
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["resumed"]
            .is_object()
            .then_some(())
    });
    let held = record(&hub, "stale");
    assert_eq!(held["state"], "held");
    assert_eq!(held["live"], false);
    assert_eq!(held["run_id"], before["run_id"]);
    assert_eq!(goal(&hub, &before["session_id"]), "paused");
    assert!(!data(&hub).join("resume-pids").exists());
    lane(&hub, "reopen", &json!({"key":"stale"})).unwrap();
    let after = active_lane(&hub, "stale");
    assert_eq!(after["session_id"], before["session_id"]);
    assert_ne!(after["run_id"], before["run_id"]);
    hub.stop();
}

#[test]
fn an_uncertain_delivery_at_exit_keeps_the_lane_down_across_reboot() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "uncertain", &json!({}));
    let before = active_lane(&hub, "uncertain");
    // The ledger can contain an unresolved delivery before the relay has recorded
    // the corresponding doubt on the lane.
    db(&hub)
        .execute(
            "INSERT INTO inbox(target,sender,text,urgent,owner,state,created_ms,updated_ms) \
             VALUES ('uncertain','owner','unconfirmed instruction',1,1,'in_doubt',1,1)",
            [],
        )
        .unwrap();
    kill_lane(&before);
    hub.until(WAIT, || {
        (!events_of(&hub, "work.ended").is_empty()).then_some(())
    });
    assert_eq!(record(&hub, "uncertain")["state"], "held");
    hub.stop();
    start(&mut hub);
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["resumed"]
            .is_object()
            .then_some(())
    });
    let held = record(&hub, "uncertain");
    assert_eq!(held["live"], false);
    assert_eq!(held["run_id"], before["run_id"]);
    assert_eq!(held["continue_with"], "reopen");
    assert!(!data(&hub).join("resume-pids").exists());
    hub.stop();
}

#[test]
fn a_repaired_bridge_cannot_resume_a_replaced_transcript() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "changed", &json!({}));
    let before = active_lane(&hub, "changed");
    hub.stop();
    let link = hub.link_bridge();
    let current = std::fs::read_link(&link).unwrap();
    let stale = hub.private_file("earlier-bridge", "earlier version");
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&stale, &link).unwrap();
    start(&mut hub);
    hub.until(WAIT, || {
        record(&hub, "changed")["lost"]
            .as_str()?
            .contains("not this version")
            .then_some(())
    });
    let file = before["session_file"].as_str().unwrap();
    let other = std::fs::read_to_string(file).unwrap().replacen(
        before["session_id"].as_str().unwrap(),
        "another-session",
        1,
    );
    std::fs::write(file, &other).unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&current, &link).unwrap();
    hub.until(WAIT, || {
        (record(&hub, "changed")["state"] == "held").then_some(())
    });
    assert_eq!(std::fs::read_to_string(file).unwrap(), other);
    assert!(!data(&hub).join("resume-pids").exists());
    hub.stop();
}

#[test]
fn a_local_exit_with_an_unknown_lease_holds_without_starting_a_writer() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "lease", &json!({}));
    let before = active_lane(&hub, "lease");
    let lease = json!({"held":[], "unknown":[before["session_id"]]}).to_string();
    hub.fixture("omp", "lease.json", Some(&lease));
    kill_lane(&before);
    hub.until(WAIT, || {
        (!alerts_of(&hub, "lease", "start held").is_empty()).then_some(())
    });
    let held = record(&hub, "lease");
    assert_eq!(held["state"], "held");
    assert_eq!(held["session_id"], before["session_id"]);
    assert_eq!(held["live"], false);
    assert!(!data(&hub).join("resume-pids").exists());
    assert_eq!(events_of(&hub, "work.ended"), [] as [Value; 0]);
    assert_eq!(events_of(&hub, "work.alert").len(), 1);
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
    let running = active_lane(&hub, "fenced");
    assert_eq!(running["state"], "running", "{running}");
    assert!(running["lost"].is_null(), "{running}");
    assert!(running["continue_with"].is_null(), "{running}");
    // Age the bound episode before the exit: one minute left is less than an attempt and
    // cleanup. Never race the automatic replacement to observe a transient lost state.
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
    kill_lane(&running);
    let after = recovered(&hub, &running);
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["run_id"], running["run_id"]);
    assert!(after["continue_with"].is_null());
    let renewed = hub.until(WAIT, || {
        let (state, renewed) = episode(&hub);
        (state == "bound").then_some(renewed)
    });
    assert!(renewed > began, "a fresh episode");
    hub.stop();
}

#[test]
fn held_recovery_keeps_its_first_reason_without_starting_or_alerting_again() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "held", &json!({}));
    stall_resumes(&hub);
    std::fs::write(hub.root.join("bin/omp"),
        "#!/bin/sh\nfor arg do\n case \"$arg\" in --resume=*) exit 1;; esac\ndone\nexec \"$(dirname \"$0\")/omp-real\" \"$@\"\n").unwrap();
    lane(&hub, "stop", &json!({"key":"held", "reason":"test"})).unwrap();
    lane(&hub, "reopen", &json!({"key":"held"})).unwrap();
    let before = record(&hub, "held");
    assert_eq!(before["state"], "held");
    assert_eq!(before["live"], false);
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
        stall_resumes(&hub);
        start(&mut hub);
        // A new lane completes startup after recover() inspected the retained closed record.
        open(&hub, "witness", &json!({}));
        assert_eq!(record(&hub, "closed"), before);
        assert!(!data(&hub).join("resume-started").exists());
        hub.stop();
    }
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
