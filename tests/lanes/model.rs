use super::*;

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
