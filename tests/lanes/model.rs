use super::*;

fn on_failure(message: &str) -> Value {
    json!({"op":"work.model.on_failure", "key":"m-1", "model":"fake/second:high", "message":message})
}

fn cancel_on_failure(message: &str) -> Value {
    json!({"op":"work.model.cancel", "key":"m-1", "message":message})
}

/// Read the model that actually answered this input, not the pin after the turn.
pub(super) fn answer_model(hub: &TestHub, file: &Value, input: &str) -> Value {
    hub.until(WAIT, || {
        let session = std::fs::read_to_string(file.as_str().unwrap()).unwrap();
        let mut lines = session.lines();
        lines.find(|line| line.contains(input))?;
        let answer = lines.find(|line| line.contains("\"role\":\"assistant\""))?;
        let entry: Value = serde_json::from_str(answer).ok()?;
        Some(entry["message"]["model"].clone())
    })
}

#[test]
fn model_on_failure_survives_restart_and_switches_before_proof_returns() {
    let (fake, mut hub, _) = discord_lane_hub();
    open(
        &hub,
        "m-1",
        &json!({"thread":format!("discord:{THREAD}"), "checks":[{"kind":"command","argv":["false"]}]}),
    );
    let before = record(&hub, "m-1");
    let (mut lead, meta) = lead_bridge(&hub);
    let words = owner_says(
        &fake,
        &hub,
        800_000_000_000_013_001,
        "Only switch m-1 to fake/second:high if the build fails.",
    );
    let (reply, error) = lead_tool(&mut lead, &meta["session"], "arm", on_failure(&words.own));
    assert!(!error, "{reply}");
    drop(lead);
    let armed = record(&hub, "m-1");
    assert_eq!(armed["model_on_failure"], "fake/second:high");
    assert!(armed["pending_model"].is_null());
    assert_eq!(armed["model"], "fake/primary");
    assert_eq!(armed["live_model"], "fake/primary");

    let text = "The old build failed; keep working on this one.";
    fake.say(FakeDiscord::message(THREAD, live_id(), OWNER, text));
    assert_eq!(answer_model(&hub, &before["session_file"], text), "primary");
    assert!(!data(&hub).join("models-set").exists());

    hub.crash();
    start(&mut hub);
    let resumed = hub.until(WAIT, || {
        let rec = record(&hub, "m-1");
        (rec["agent"] == "idle" && rec["live"] == true).then_some(rec)
    });
    assert_eq!(resumed["model_on_failure"], "fake/second:high");
    assert_eq!(resumed["live_model"], "fake/primary");
    assert!(resumed["pending_model"].is_null());
    lane(&hub, "submit", &json!({"key":"m-1", "evidence":"build"})).unwrap();
    assert_eq!(
        answer_model(&hub, &before["session_file"], "fail command"),
        "second"
    );
    await_lane_model(&hub, &before, "fake/second", "high");
    assert!(record(&hub, "m-1")["model_on_failure"].is_null());
    let switches = std::fs::read_to_string(data(&hub).join("models-set")).unwrap();
    assert_eq!(switches.lines().filter(|m| *m == "fake/second").count(), 1);
    hub.stop();
}

#[test]
fn model_on_failure_requires_owner_authority_and_ends_with_the_run() {
    let (fake, mut hub, _) = discord_lane_hub();
    open(&hub, "m-1", &json!({}));
    let before = record(&hub, "m-1");
    let (mut lead, meta) = lead_bridge(&hub);
    let mut call = |id: &str, input| lead_tool(&mut lead, &meta["session"], id, input);
    let words = owner_says(
        &fake,
        &hub,
        800_000_000_000_014_001,
        "Use fake/second:high if m-1 fails.",
    );
    assert!(call("stranger", on_failure(&words.stranger)).1);
    hub.fixture("omp", "unresolvable", Some(""));
    assert!(call("missing", on_failure(&words.own)).1);
    hub.fixture("omp", "unresolvable", None);
    assert!(record(&hub, "m-1")["model_on_failure"].is_null());
    let (reply, error) = call("arm", on_failure(&words.own));
    assert!(!error, "{reply}");
    let cancel = owner_says(
        &fake,
        &hub,
        800_000_000_000_014_101,
        "Cancel the switch for m-1.",
    );
    assert!(call("wrong-cancel", cancel_on_failure(&cancel.stranger)).1);
    assert_eq!(record(&hub, "m-1")["model_on_failure"], "fake/second:high");
    let (reply, error) = call("cancel", cancel_on_failure(&cancel.own));
    assert!(!error, "{reply}");
    let cancelled = record(&hub, "m-1");
    assert!(cancelled["model_on_failure"].is_null());
    assert_eq!(cancelled["live_model"], "fake/primary");
    assert!(call("spent", on_failure(&words.own)).1);
    assert!(record(&hub, "m-1")["model_on_failure"].is_null());

    let mut rearm = |id: &str, base| {
        let again = owner_says(
            &fake,
            &hub,
            base,
            "Switch m-1 to fake/second:high on failure.",
        );
        let (reply, error) = call(id, on_failure(&again.own));
        assert!(!error, "{reply}");
        assert_eq!(record(&hub, "m-1")["model_on_failure"], "fake/second:high");
    };
    rearm("replace", 800_000_000_000_014_201);
    lane(
        &hub,
        "model",
        &json!({"key":"m-1", "model":"fake/first:low"}),
    )
    .unwrap();
    await_lane_model(&hub, &before, "fake/first", "low");
    assert!(record(&hub, "m-1")["model_on_failure"].is_null());

    rearm("park", 800_000_000_000_014_301);
    lane(&hub, "stop", &json!({"key":"m-1", "reason":"pause"})).unwrap();
    lane(&hub, "reopen", &json!({"key":"m-1"})).unwrap();
    let reopened = record(&hub, "m-1");
    assert_ne!(reopened["run_id"], before["run_id"]);
    assert!(reopened["model_on_failure"].is_null());
    drop(lead);
    hub.stop();
}

#[test]
fn model_on_failure_stale_cancellations_leave_the_replacement_armed() {
    let (fake, mut hub, _) = discord_lane_hub();
    open(&hub, "m-1", &json!({}));
    let before = record(&hub, "m-1");
    lane(
        &hub,
        "model.on_failure",
        &json!({"key":"m-1", "model":"fake/first:low"}),
    )
    .unwrap();
    let first = record(&hub, "m-1");
    assert_ne!(first["revision"], before["revision"]);
    assert_eq!(first["model_on_failure"], "fake/first:low");

    // Deliver both requests in order, then run the lead's tool calls out of order.
    let (mut lead, meta) = lead_bridge(&hub);
    let mut call = |id: &str, input| lead_tool(&mut lead, &meta["session"], id, input);
    let delayed = owner_says(
        &fake,
        &hub,
        800_000_000_000_015_001,
        "Cancel the switch to fake/first:low for m-1.",
    );
    let replacement = owner_says(
        &fake,
        &hub,
        800_000_000_000_015_101,
        "Use fake/second:high instead if m-1 fails.",
    );
    let (reply, error) = call("replace", on_failure(&replacement.own));
    assert!(!error, "{reply}");
    let current = record(&hub, "m-1");
    assert_ne!(current["revision"], first["revision"]);
    assert_eq!(current["model_on_failure"], "fake/second:high");

    let cancel_at = |revision: &Value| {
        lane(
            &hub,
            "model.cancel",
            &json!({"key":"m-1", "revision":revision}),
        )
    };
    let why = cancel_at(&first["revision"]).unwrap_err();
    assert!(why.contains("moved on"), "{why}");
    let (reply, error) = call("delayed", cancel_on_failure(&delayed.own));
    assert!(error, "{reply}");
    let retained = record(&hub, "m-1");
    assert_eq!(retained["model_on_failure"], "fake/second:high");
    assert_eq!(retained["revision"], current["revision"]);

    cancel_at(&current["revision"]).unwrap();
    let cancelled = record(&hub, "m-1");
    assert_ne!(cancelled["revision"], current["revision"]);
    assert!(cancelled["model_on_failure"].is_null());
    drop(lead);
    hub.stop();
}

#[test]
fn model_on_failure_recovering_run_accepts_the_owners_cancellation_through_the_lead() {
    let (fake, mut hub, _) = discord_lane_hub();
    open(&hub, "m-1", &json!({}));
    let before = record(&hub, "m-1");
    lane(
        &hub,
        "model.on_failure",
        &json!({"key":"m-1", "model":"fake/second:high"}),
    )
    .unwrap();
    hub.stop();

    // Keep this run unbound while the lead resumes normally.
    let lease = json!({"held":[], "unknown":[before["session_id"]]}).to_string();
    hub.fixture("omp", "lease.json", Some(&lease));
    start(&mut hub);
    let recovering = hub.until(WAIT, || {
        let rec = record(&hub, "m-1");
        (rec["recovering"] == true && rec["live"] == false).then_some(rec)
    });
    assert_eq!(recovering["run_id"], before["run_id"]);
    assert_eq!(recovering["model_on_failure"], "fake/second:high");
    hub.until(WAIT, || {
        (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
    });
    let (mut lead, meta) = lead_bridge(&hub);
    let mut call = |id: &str, input| lead_tool(&mut lead, &meta["session"], id, input);
    let cancel = owner_says(&fake, &hub, live_id(), "Cancel the switch for m-1.");
    assert!(call("stranger", cancel_on_failure(&cancel.stranger)).1);

    // A refused attempt must leave the same owner's message usable for the retry.
    let mut stale = cancel_on_failure(&cancel.own);
    stale["revision"] = before["revision"].clone();
    assert!(call("stale", stale).1);
    assert_eq!(record(&hub, "m-1")["model_on_failure"], "fake/second:high");
    let (reply, error) = call("cancel", cancel_on_failure(&cancel.own));
    assert!(!error, "{reply}");
    let cancelled = record(&hub, "m-1");
    assert_eq!(cancelled["live"], false);
    assert!(cancelled["model_on_failure"].is_null());

    hub.fixture("omp", "lease.json", None);
    let resumed = hub.until(WAIT, || {
        let rec = record(&hub, "m-1");
        (rec["live"] == true && rec["agent"] == "idle").then_some(rec)
    });
    assert_eq!(resumed["run_id"], before["run_id"]);
    assert_eq!(resumed["session_id"], before["session_id"]);
    assert_eq!(resumed["live_model"], "fake/primary");
    assert!(resumed["model_on_failure"].is_null());
    assert!(call("spent", on_failure(&cancel.own)).1);
    assert!(record(&hub, "m-1")["model_on_failure"].is_null());
    drop(lead);
    hub.stop();
}

#[test]
fn missing_qualified_model_keeps_the_queue_and_the_owner_citation() {
    let (fake, mut hub, _) = discord_lane_hub();
    hub.fixture("omp", "hold", Some("Work session instructions"));
    open(&hub, "m-1", &json!({}));
    let before = hub.until(WAIT, || {
        let rec = record(&hub, "m-1");
        (rec["agent"] == "working").then_some(rec)
    });
    hub.fixture("omp", "hold", None);
    queue_lane_model(&hub, "fake/first:low");
    let (mut lead, meta) = lead_bridge(&hub);
    let words = owner_says(
        &fake,
        &hub,
        800_000_000_000_012_001,
        "Use fake/second:high for m-1 after this turn.",
    );
    let change =
        |model: &str| json!({"op":"work.model", "key":"m-1", "model":model, "message":words.own});
    hub.fixture("omp", "unresolvable", Some(""));
    let (why, error) = lead_tool(
        &mut lead,
        &meta["session"],
        "missing",
        change("fake/missing"),
    );
    assert!(error && why.contains("fake/missing"), "{why}");
    assert_eq!(record(&hub, "m-1")["pending_model"], "fake/first:low");
    hub.fixture("omp", "unresolvable", None);
    let (reply, error) = lead_tool(
        &mut lead,
        &meta["session"],
        "corrected",
        change("fake/second:high"),
    );
    assert!(!error && reply.contains("queued"), "{reply}");
    hub.fixture("omp", "release", Some(""));
    await_lane_model(&hub, &before, "fake/second", "high");
    assert!(!data(&hub).join("aborts").exists());
    hub.stop();
}

#[test]
fn effort_only_cannot_select_a_literal_id_or_spend_the_citation() {
    let (fake, mut hub, _) = discord_lane_hub();
    open(&hub, "m-1", &json!({"model":"fake/glm"}));
    hub.until(WAIT, || {
        (record(&hub, "m-1")["agent"] == "idle").then_some(())
    });
    let (mut lead, meta) = lead_bridge(&hub);
    let words = owner_says(
        &fake,
        &hub,
        800_000_000_000_012_101,
        "Keep m-1 on the same model and raise its effort to high.",
    );
    let mut call = |id: &str, model: &str| {
        lead_tool(
            &mut lead,
            &meta["session"],
            id,
            json!({"op":"work.model", "key":"m-1", "model":model, "message":words.own}),
        )
    };
    hub.fixture("omp", "unresolvable", Some(""));
    let (why, error) = call("missing", "fake/missing");
    assert!(error && why.contains("fake/missing"), "{why}");
    hub.fixture("omp", "unresolvable", None);
    hub.fixture("omp", "literal", Some("fake/glm:high"));
    let (why, error) = call("collision", ":high");
    assert!(error && why.contains("fake/glm:high"), "{why}");
    assert_eq!(record(&hub, "m-1")["live_model"], "fake/glm");
    hub.fixture("omp", "literal", None);
    let (reply, error) = call("effort", ":high");
    assert!(!error, "{reply}");
    let rec = record(&hub, "m-1");
    assert_eq!(rec["live_model"], "fake/glm");
    assert_eq!(rec["live_thinking"], "high");
    assert!(!data(&hub).join("models-set").exists());
    hub.stop();
}

#[test]
fn a_queued_effort_cannot_become_a_literal_model_before_settlement() {
    let (fake, mut hub, _) = discord_lane_hub();
    hub.fixture("omp", "hold", Some("Work session instructions"));
    open(&hub, "m-1", &json!({}));
    hub.until(WAIT, || {
        (record(&hub, "m-1")["agent"] == "working").then_some(())
    });
    let (mut lead, meta) = lead_bridge(&hub);
    let words = owner_says(
        &fake,
        &hub,
        800_000_000_000_012_201,
        "Only raise m-1's effort to high when it finishes.",
    );
    let (reply, error) = lead_tool(
        &mut lead,
        &meta["session"],
        "high",
        json!({"op":"work.model", "key":"m-1", "model":":high", "message":words.own}),
    );
    assert!(!error && reply.contains("queued"), "{reply}");
    hub.fixture("omp", "literal", Some("fake/primary:high"));
    hub.fixture("omp", "release", Some(""));
    hub.until(WAIT, || {
        (!alerts_of(&hub, "m-1", "model change unconfirmed").is_empty()).then_some(())
    });
    let rec = record(&hub, "m-1");
    assert_eq!(rec["pending_model"], Value::Null);
    assert_eq!(rec["live_model"], "fake/primary");
    assert!(!data(&hub).join("models-set").exists());
    hub.stop();
}

#[test]
fn owner_correction_after_a_clamp_delivers_the_held_follow_up() {
    let (mut hub, before) = busy_model_lane();
    queue_lane_model(&hub, "fake/second:high");
    let text = "AFTER-MODEL-CORRECTION";
    lane(&hub, "send", &json!({"key":"m-1", "text":text})).unwrap();
    hub.fixture("omp", "clamp", Some("medium"));
    hub.fixture("omp", "release", Some(""));
    hub.until(WAIT, || {
        (!alerts_of(&hub, "m-1", "model change unconfirmed").is_empty()).then_some(())
    });
    assert_eq!(record(&hub, "m-1")["model"], "fake/primary");
    assert_eq!(reopen::prompt_count(&hub, text), 0);
    hub.fixture("omp", "clamp", None);
    let changed = lane(
        &hub,
        "model",
        &json!({"key":"m-1", "model":"fake/second:low"}),
    );
    assert_eq!(changed, Ok(json!("fake/second")));
    hub.until(WAIT, || holds(&before["session_file"], text).then_some(()));
    assert_eq!(reopen::prompt_count(&hub, text), 1);
    assert_eq!(record(&hub, "m-1")["thinking"], "low");
    hub.stop();
}

#[test]
fn a_bound_lane_cannot_change_model_until_kickoff_is_confirmed() {
    let (mut hub, work) = lane_hub("");
    hub.fixture("omp", "noentry-once", Some(""));
    start(&mut hub);
    let mut stream = UnixStream::connect(hub.socket()).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    writeln!(
        stream,
        "{}",
        json!({"v":1, "id":1, "method":"lane", "params":{
            "op":"open", "key":"m-1", "cwd":work, "title":"Starting", "brief":"Start here.",
            "checks":[{"kind":"command", "argv":["true"]}]
        }})
    )
    .unwrap();
    hub.until(WAIT, || {
        data(&hub).join("noentry-once.used").exists().then_some(())
    });
    let rec = record(&hub, "m-1");
    assert_eq!(rec["state"], "starting");
    let change = || lane(&hub, "model", &json!({"key":"m-1", "model":"fake/second"}));
    let why = change().unwrap_err();
    assert!(why.contains("starting"), "{why}");
    assert!(!data(&hub).join("models-set").exists());

    // Release the delayed confirmation on the same session, without a second kickoff.
    let prompt = std::fs::read_to_string(data(&hub).join("prompts")).unwrap();
    let sent: Value = serde_json::from_str(prompt.lines().next().unwrap()).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(rec["session_file"].as_str().unwrap())
        .unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"message", "id":"delayed-kickoff", "message":{
            "role":"user", "content":[{"type":"text", "text":sent["message"]}]
        }})
    )
    .unwrap();
    hub.until(WAIT, || {
        (record(&hub, "m-1")["state"] == "running").then_some(())
    });
    assert_eq!(change(), Ok(json!("fake/second")));
    hub.stop();
}
