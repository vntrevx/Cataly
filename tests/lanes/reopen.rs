use super::recovery::db;
use super::*;

#[test]
fn work_open_advertises_model_as_optional_only_with_a_work_default() {
    for configured in [false, true] {
        let (mut hub, work) = lane_hub("");
        let config = std::fs::read_to_string(hub.config_path()).unwrap();
        let config = config
            .lines()
            .filter(|line| configured || !line.starts_with("model ="))
            .collect::<Vec<_>>()
            .join("\n");
        hub.write_config(&format!(
            "{config}\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
            work.display()
        ));
        start(&mut hub);
        let (mut bridge, meta) = lead_bridge(&hub);
        let tool = &meta["hello"]["tools"][0];
        let description = tool["description"].as_str().unwrap();
        let open = description
            .split_once("work.open (")
            .unwrap()
            .1
            .split_once("work.status (")
            .unwrap()
            .0;
        assert!(open.contains("model"));
        assert_eq!(open.contains("model?"), configured, "{open}");
        assert!(
            !tool["parameters"]["required"]
                .as_array()
                .unwrap()
                .contains(&json!("model"))
        );
        let input = json!({
            "op": "work.open", "key": "work-model", "title": "Check the model",
            "request": "Read the work", "checks": [{"kind":"command","argv":["true"]}]
        });
        let (text, error) = lead_tool(&mut bridge, &meta["session"], "open", input);
        if configured {
            assert!(!error && text.contains("started"), "{text}");
        } else {
            assert!(error && text.contains("no model"), "{text}");
            assert_eq!(record(&hub, "work-model"), Value::Null);
        }
        hub.stop();
    }
}

/// A delayed reopen must neither reserve the last slot nor wait for the sweep's
/// one-minute backstop when the session that borrowed that slot closes.
#[test]
fn a_recovering_reopen_releases_the_slot_and_resumes_when_it_is_free() {
    let (mut hub, _) = lane_hub("[sessions]\ncap = 1\n");
    start(&mut hub);
    open(&hub, "alpha", &json!({}));
    let original = record(&hub, "alpha");
    let id = &original["session_id"];
    lane(&hub, "stop", &json!({"key":"alpha"})).unwrap();
    hub.fixture(
        "omp",
        "lease.json",
        Some(&format!(r#"{{"held":[],"unknown":[{id}]}}"#)),
    );
    let reply = lane(
        &hub,
        "reopen",
        &json!({"key":"alpha", "note":"Continue alpha once."}),
    )
    .unwrap();
    assert!(
        reply.as_str().unwrap().starts_with("recovering:"),
        "{reply}"
    );
    let soon = Duration::from_secs(6);
    hub.until(soon, || {
        (lane(&hub, "admission", &json!({})).ok()?["admit"] == true).then_some(())
    });
    open(&hub, "beta", &json!({}));
    let waiting = hub.until(soon, || {
        let row = record(&hub, "alpha");
        row["lost"].as_str()?.contains("session cap").then_some(row)
    });
    assert_eq!(waiting["recovering"], true);
    assert_eq!(waiting["run_id"], original["run_id"]);
    assert_eq!(record(&hub, "beta")["live"], true);
    hub.fixture("omp", "lease.json", None);
    lane(&hub, "stop", &json!({"key":"beta"})).unwrap();
    let resumed = hub.until(soon, || {
        let row = record(&hub, "alpha");
        (row["live"] == true
            && row["state"] == "running"
            && prompt_count(&hub, "Continue alpha once.") == 1)
            .then_some(row)
    });
    assert_eq!(resumed["session_id"], *id);
    assert_ne!(resumed["run_id"], original["run_id"]);
    assert_eq!(reopen_count(&hub, "alpha"), 1);
    assert!(hub.stop().success());
}

/// Pause the first open after admission but before a session or even a lane row exists.
#[test]
fn a_pending_thread_open_owns_the_last_slot_against_open_and_reopen() {
    let (fake, mut hub, work) =
        discord_lane_hub_with(|_| "answers = 'tool'\n[sessions]\ncap = 2\n".into());
    let (mut bridge, meta) = lead_bridge(&hub);
    open(&hub, "parked", &json!({}));
    lane(&hub, "stop", &json!({"key":"parked"})).unwrap();

    let first = 800_000_000_000_000_401u64;
    let second = first + 1;
    for id in [first, second] {
        fake.say(FakeDiscord::message(CH, id, OWNER, "Start this work"));
    }
    let route = format!("/channels/{CH}/messages/{first}/threads");
    let held = fake.hold("POST", &route);
    let opening = bridge.send(
        "bridge.tool",
        json!({
            "call":"first", "session":meta["session"], "tool":"cataly_lead",
            "input":open_from(CH, first, &work)
        }),
    );
    fake.wait(WAIT, |f| {
        (!f.calls("POST", &route).is_empty()).then_some(())
    });
    let mut contender = open_from(CH, second, &work);
    contender["key"] = json!("work-2");
    let refused = lane(&hub, "open", &contender).unwrap_err();
    assert!(refused.contains("session cap of 2"), "{refused}");
    assert!(
        fake.calls("POST", &format!("/channels/{CH}/messages/{second}/threads"))
            .is_empty()
    );
    let reopen = lane(&hub, "reopen", &json!({"key":"parked"})).unwrap();
    assert!(
        reopen.as_str().unwrap().contains("session cap of 2"),
        "{reopen}"
    );
    assert_eq!(reopen_count(&hub, "parked"), 0);
    drop(held);
    let answer = bridge.reply(opening);
    assert_eq!(answer["error"], false, "{answer}");
    assert_eq!(record(&hub, "work-1")["live"], true);
    // A thread used only for routing a caller-written brief is not a verified request.
    assert!(stored_record(&hub, "work-1")["origin"].is_null());
    assert_eq!(lane(&hub, "admission", &json!({})).unwrap()["admit"], false);
    lane(&hub, "stop", &json!({"key":"work-1"})).unwrap();

    // A refusal during preparation must give the slot back without waiting for a session.
    let mut bad = contender.clone();
    bad["thread_from"] = json!("missing-message");
    let refused = lane(&hub, "open", &bad).unwrap_err();
    assert!(refused.contains("thread_from"), "{refused}");
    assert_eq!(
        lane(&hub, "open", &contender).unwrap()["outcome"],
        "started"
    );
    hub.stop();
}

#[test]
fn concurrent_work_opens_share_only_the_first_creation_per_source() {
    let (fake, mut hub, work) =
        discord_lane_hub_with(|_| "answers = 'tool'\n[sessions]\ncap = 9\n".into());
    let (mut bridge, meta) = lead_bridge(&hub);
    let file = hub.json(&["chat", "status", "--json"])["session"]["session_file"].clone();
    let sources = [800_000_000_000_000_301u64, 800_000_000_000_000_302];
    for source in sources {
        let words = format!("Start four tasks for {source}");
        fake.say(FakeDiscord::message(CH, source, OWNER, &words));
        hub.until(WAIT, || holds(&file, &words).then_some(()));
    }

    let routes = sources.map(|id| format!("/channels/{CH}/messages/{id}/threads"));
    let held = routes.each_ref().map(|route| fake.hold("POST", route));
    let mut calls = std::collections::HashMap::new();
    for source in sources {
        for n in 0..4 {
            let key = format!("task-{source}-{n}");
            let id = bridge.send(
                "bridge.tool",
                json!({
                    "call": key, "session": meta["session"], "tool": "cataly_lead",
                    "input": {
                        "op": "work.open", "key": key, "title": key, "cwd": work,
                        "thread_from": format!("discord:{CH}/{source}"),
                        "checks": [{"kind":"command","argv":["true"]}]
                    }
                }),
            );
            calls.insert(id, (key, source));
        }
    }
    // Both messages can reach Discord before either creation is acknowledged.
    fake.wait(WAIT, |f| {
        routes
            .iter()
            .all(|route| !f.calls("POST", route).is_empty())
            .then_some(())
    });
    drop(held);

    // The bridge answers in completion order; Bridge::reply would discard other calls.
    let mut threads = std::collections::HashSet::new();
    let deadline = Instant::now() + support::patience(WAIT);
    while !calls.is_empty() {
        assert!(
            Instant::now() < deadline,
            "missing work.open replies: {calls:?}"
        );
        let mut line = String::new();
        bridge.reader.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        let id = reply["id"].as_u64().unwrap();
        if id == 0 {
            continue;
        }
        let (key, source) = calls.remove(&id).unwrap();
        let answer = &reply["ok"];
        assert!(
            answer["error"] == false && answer["text"].as_str().unwrap().contains("started"),
            "{reply}"
        );
        let row = stored_record(&hub, &key);
        assert_eq!(row["origin"], format!("discord:{CH}/{source}"), "{key}");
        let thread = row["thread"]
            .as_str()
            .unwrap()
            .strip_prefix("discord:")
            .unwrap();
        assert!(threads.insert(thread.to_owned()), "{key} reused {thread}");
        if thread != source.to_string() {
            assert_eq!(
                fake.bot_messages(thread)[0]["content"],
                format!("https://discord.com/channels/{GUILD}/{CH}/{source}")
            );
        }
    }
    for (source, route) in sources.into_iter().zip(routes) {
        assert!(threads.contains(&source.to_string()));
        assert_eq!(fake.calls("POST", &route).len(), 1);
    }
    assert_eq!(
        fake.calls("POST", &format!("/channels/{CH}/threads")).len(),
        6
    );
    hub.stop();
}

pub(super) fn reopen_in_background(hub: &TestHub, key: &str, note: &str) -> UnixStream {
    let mut stream = UnixStream::connect(hub.socket()).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    writeln!(
        stream,
        "{}",
        json!({"v":1,"id":1,"method":"lane","params":{"op":"reopen","key":key,"note":note}})
    )
    .unwrap();
    stream
}

pub(super) fn reopen_count(hub: &TestHub, key: &str) -> i64 {
    db(hub)
        .query_row(
            "SELECT count(*) FROM lane_history WHERE key=?1 AND note LIKE 'reopened with run %'",
            [key],
            |row| row.get(0),
        )
        .unwrap()
}

pub(super) fn prompt_count(hub: &TestHub, note: &str) -> usize {
    std::fs::read_to_string(data(hub).join("prompts"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(note))
        .count()
}

#[test]
fn interrupted_reopen_finishes_one_run_goal_and_note_on_the_same_episode() {
    let (mut hub, _) = lane_hub("[sessions]\ncap = 1\n");
    start(&mut hub);
    open(&hub, "reopen-stop", &json!({}));
    lane(&hub, "stop", &json!({"key":"reopen-stop","reason":"later"})).unwrap();
    let before = record(&hub, "reopen-stop");
    hub.fixture("omp", "slow-resume", Some(""));
    let request = reopen_in_background(&hub, "reopen-stop", "DURABLE-REOPEN-NOTE");
    hub.until(WAIT, || {
        data(&hub).join("slow-resume.used").exists().then_some(())
    });
    assert_eq!(lane(&hub, "admission", &json!({})).unwrap()["admit"], false);
    let episode: i64 = db(&hub)
        .query_row(
            "SELECT started_ms FROM startup_episodes WHERE target='lane:reopen-stop'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    hub.stop();
    drop(request);
    // A long offline gap must reset only the backoff, not the identity of the note or run.
    db(&hub).execute(
        "UPDATE startup_episodes SET deadline_ms = 0, retries = 4 WHERE target='lane:reopen-stop'",
        [],
    ).unwrap();
    start(&mut hub);
    let after = hub.until(WAIT, || {
        let rec = record(&hub, "reopen-stop");
        (rec["state"] == "running" && prompt_count(&hub, "DURABLE-REOPEN-NOTE") == 1).then_some(rec)
    });
    assert_eq!(after["session_id"], before["session_id"]);
    assert_eq!(after["session_file"], before["session_file"]);
    assert_ne!(after["run_id"], before["run_id"]);
    assert_eq!(goal(&hub, &after["session_id"]), "active");
    assert_eq!(reopen_count(&hub, "reopen-stop"), 1);
    let continued: i64 = db(&hub).query_row("SELECT count(*) FROM lane_history WHERE key='reopen-stop' AND note LIKE 'continued; goal %'", [], |row| row.get(0)).unwrap();
    assert_eq!(continued, 1);
    let final_episode: (i64, String) = hub.until(WAIT, || {
        let value: (i64, String) = db(&hub)
            .query_row(
                "SELECT started_ms,state FROM startup_episodes WHERE target='lane:reopen-stop'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        (value.1 == "bound").then_some(value)
    });
    assert_eq!(final_episode.0, episode);
    hub.stop();
    start(&mut hub);
    hub.until(WAIT, || {
        (record(&hub, "reopen-stop")["live"] == true).then_some(())
    });
    assert_eq!(record(&hub, "reopen-stop")["run_id"], after["run_id"]);
    assert_eq!(reopen_count(&hub, "reopen-stop"), 1);
    assert_eq!(prompt_count(&hub, "DURABLE-REOPEN-NOTE"), 1);
    hub.stop();
}

#[test]
fn an_in_doubt_reopen_note_is_never_resent_after_hub_stop() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "uncertain-note", &json!({}));
    lane(
        &hub,
        "stop",
        &json!({"key":"uncertain-note","reason":"later"}),
    )
    .unwrap();
    let before = record(&hub, "uncertain-note");
    let file = before["session_file"].as_str().unwrap();
    let contents = std::fs::read(file).unwrap();
    hub.fixture("omp", "noentry", Some(""));
    let request = reopen_in_background(&hub, "uncertain-note", "UNCERTAIN-REOPEN-NOTE");
    hub.until(WAIT, || {
        (prompt_count(&hub, "UNCERTAIN-REOPEN-NOTE") == 1).then_some(())
    });
    let mut transcript = std::fs::OpenOptions::new().append(true).open(file).unwrap();
    writeln!(transcript, "{{broken").unwrap();
    drop(transcript);
    hub.stop();
    drop(request);
    hub.fixture("omp", "noentry", None);
    start(&mut hub);
    hub.until(WAIT, || {
        (record(&hub, "uncertain-note")["live"] == true).then_some(())
    });
    hub.until(WAIT, || {
        let count: i64 = db(&hub).query_row("SELECT count(*) FROM inbox WHERE target='uncertain-note' AND state='in_doubt' AND text LIKE '%UNCERTAIN-REOPEN-NOTE%'", [], |row| row.get(0)).unwrap();
        (count == 1).then_some(())
    });
    assert_eq!(
        record(&hub, "uncertain-note")["session_id"],
        before["session_id"]
    );
    assert_eq!(reopen_count(&hub, "uncertain-note"), 1);
    assert_eq!(prompt_count(&hub, "UNCERTAIN-REOPEN-NOTE"), 1);
    let status = hub.json(&["status", "work", "uncertain-note", "--json"]);
    assert!(
        status[0]["delivery_doubt"]
            .as_str()
            .unwrap()
            .contains("in doubt"),
        "{status}"
    );
    hub.stop();
    std::fs::write(file, contents).unwrap();
    start(&mut hub);
    hub.until(WAIT, || {
        (record(&hub, "uncertain-note")["live"] == true).then_some(())
    });
    assert_eq!(prompt_count(&hub, "UNCERTAIN-REOPEN-NOTE"), 1);
    assert_eq!(reopen_count(&hub, "uncertain-note"), 1);
    hub.stop();
}

#[test]
fn a_legacy_owner_paused_lane_stays_down_after_restart() {
    let (mut hub, _) = lane_hub("");
    start(&mut hub);
    open(&hub, "paused", &json!({}));
    let before = record(&hub, "paused");
    hub.stop();
    db(&hub).execute(
        "UPDATE lanes SET state='held', record=json_set(record, '$.state', 'held', '$.held_by', 'owner', '$.hold_reason', 'legacy owner pause') WHERE key='paused'",
        [],
    ).unwrap();
    let launches = std::fs::read(data(&hub).join("launch")).unwrap();
    start(&mut hub);
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["resumed"]
            .is_object()
            .then_some(())
    });
    let after = record(&hub, "paused");
    assert_eq!(after["live"], false);
    assert_eq!(after["state"], "held");
    assert_eq!(after["reason"], "legacy owner pause");
    assert_eq!(after["run_id"], before["run_id"]);
    assert_eq!(std::fs::read(data(&hub).join("launch")).unwrap(), launches);
    hub.stop();
}
