//! Owner-visible progress and final answers through the real relay and lead bridge.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;

use super::support::{LeadBridge, TestHub, discord::FakeDiscord};

const OWNER: &str = "400000000000000001";
const CH: &str = "600000000000000001";
const WAIT: Duration = Duration::from_secs(30);

fn configured_hub(fake: &FakeDiscord, answers: &str) -> TestHub {
    let hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    for fixture in ["rpc", "turns"] {
        hub.fixture("omp", fixture, Some(""));
    }
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let token = hub.private_file("token", "fake-token");
    fake.channel(CH, 0, None);
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[lead]\nanswers = \"{answers}\"\nmodel = \"fake/primary\"\ncwd = \"{}\"\n{}",
        omp.display(), work.display(), fake.config(&token, OWNER, &[CH])
    ));
    hub
}

fn start(hub: &mut TestHub) {
    hub.start();
    hub.until(WAIT, || {
        let status = hub.json(&["status", "discord", "--json"]);
        let lead = hub.json(&["chat", "status", "--json"]);
        (status["healthy"] == true && lead["phase"] == "live").then_some(())
    });
}

fn message_id() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    (u64::try_from(now).unwrap() - 1_420_070_400_000 - 100) << 22
}

fn delivered(hub: &TestHub, db: &rusqlite::Connection, message: &str) {
    hub.until(WAIT, || {
        db.query_row(
            "SELECT EXISTS (SELECT 1 FROM handoffs h JOIN receipts r \
             ON (r.target, r.request_id) = (h.target, h.request_id) \
             JOIN inbox i ON i.id = r.inbox_id WHERE h.relay = 'discord' \
             AND h.message = ?1 AND i.state = 'delivered')",
            [message],
            |r| r.get::<_, bool>(0),
        )
        .unwrap()
        .then_some(())
    });
}

#[test]
fn progress_report_keeps_request_authority_until_final_post() {
    let fake = FakeDiscord::start();
    let mut hub = configured_hub(&fake, "tool");
    start(&mut hub);
    let id = message_id();
    let message = id.to_string();
    let reference = format!("discord:{CH}/{message}");
    fake.say(FakeDiscord::message(CH, id, OWNER, "Reload my settings."));
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    delivered(&hub, &db, &message);
    let settled = || -> bool {
        db.query_row(
            "SELECT settled_ms IS NOT NULL FROM owed_replies WHERE relay = 'discord' AND room = ?1 AND message = ?2",
            [CH, &message], |r| r.get(0),
        ).unwrap()
    };
    let (mut lead, _) = LeadBridge::connect(&hub);
    let (result, error) = lead.tool(&json!({
        "op":"hub.restart.result", "message":reference, "text":"Not final", "progress":true
    }));
    assert!(error && result.contains("final"), "{result}");
    let progress = json!({"op":"answer", "message":reference, "text":"I will check the setting.", "progress":true});
    for _ in 0..2 {
        let (result, error) = lead.tool(&progress);
        assert!(!error, "{result}");
    }
    assert_eq!(fake.bot_messages(CH).len(), 1);
    assert_eq!(
        fake.bot_messages(CH)[0]["content"],
        "I will check the setting."
    );
    assert!(!settled(), "a progress post is not a final answer");
    let notice = lead.call("bridge.stop", &json!({"answered": false}));
    assert!(
        notice["context"]
            .as_str()
            .is_some_and(|s| s.contains(&message)),
        "an unfinished request must be reminded: {notice}"
    );
    let (result, error) = lead.tool(&json!({"op":"config.reload", "message":reference}));
    assert!(!error, "{result}");
    assert!(!settled());

    drop(lead);
    assert!(hub.stop().success());
    start(&mut hub);
    assert!(!settled(), "the unfinished request survives a restart");
    let (mut lead, _) = LeadBridge::connect(&hub);
    let (result, error) = lead.tool(&progress);
    assert!(!error, "{result}");
    assert_eq!(
        fake.bot_messages(CH).len(),
        1,
        "restart does not duplicate progress"
    );

    let final_answer =
        json!({"op":"answer", "message":reference, "text":"The settings were reloaded."});
    let prior = fake
        .calls("POST", &format!("/channels/{CH}/messages"))
        .len();
    fake.script_in(CH, &[500; 64]);
    std::thread::scope(|scope| {
        let sent = scope.spawn(|| lead.tool(&final_answer));
        fake.wait(WAIT, |f| {
            (f.calls("POST", &format!("/channels/{CH}/messages")).len() > prior).then_some(())
        });
        assert!(!settled(), "a failed final post cannot settle the request");
        fake.unscript_in(CH);
        let _ = sent.join().unwrap();
    });
    hub.until(WAIT, || settled().then_some(()));
    let posted = fake.bot_messages(CH);
    assert_eq!(posted.len(), 2, "{posted:?}");
    assert_eq!(posted[1]["content"], "The settings were reloaded.");
    hub.until(WAIT, || {
        let status = hub.json(&["chat", "status", "--json"]);
        (status["session"]["status"] == "idle" && status["session"]["input_blocked"] == false)
            .then_some(())
    });
    assert!(hub.stop().success());
}

#[test]
fn progress_then_identical_blocker_posts_a_distinct_final() {
    let fake = FakeDiscord::start();
    let mut hub = configured_hub(&fake, "tool");
    start(&mut hub);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let blocked_id = message_id();
    let blocked_message = blocked_id.to_string();
    fake.say(FakeDiscord::message(
        CH,
        blocked_id,
        OWNER,
        "Please check another task.",
    ));
    delivered(&hub, &db, &blocked_message);
    let blocked_ref = format!("discord:{CH}/{blocked_message}");
    let (mut lead, _) = LeadBridge::connect(&hub);
    let (result, error) = lead.tool(&json!({
        "op":"answer", "message":blocked_ref,
        "text":"Blocked: the service is unavailable.", "progress":true
    }));
    assert!(!error, "{result}");
    let (result, error) = lead.tool(&json!({
        "op":"answer", "message":blocked_ref,
        "text":"Blocked: the service is unavailable.", "progress":false
    }));
    assert!(!error, "{result}");
    let blocked_settled: bool = db.query_row(
        "SELECT settled_ms IS NOT NULL FROM owed_replies WHERE relay = 'discord' AND room = ?1 AND message = ?2",
        [CH, &blocked_message], |r| r.get(0),
    ).unwrap();
    assert!(blocked_settled);
    let posts = fake.bot_messages(CH);
    assert_eq!(posts.len(), 2, "{posts:?}");
    for post in posts {
        assert_eq!(post["content"], "Blocked: the service is unavailable.");
    }
    assert!(hub.stop().success());
}

/// The default answer mode reads an interrupted journal as Cut. A second request in
/// the same turn proves that the restarted hub read that boundary, not just the outbox.
#[test]
fn interrupted_progress_retries_after_restart_and_only_final_settles() {
    let fake = FakeDiscord::start();
    let mut hub = configured_hub(&fake, "final");
    hub.fixture("omp", "hold", Some("unfinished"));
    hub.fixture("omp", "hold-busy", Some(""));
    start(&mut hub);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let id = message_id();
    let message = id.to_string();
    let other = (id + 1).to_string();
    fake.say(FakeDiscord::message(CH, id, OWNER, "unfinished"));
    delivered(&hub, &db, &message);
    fake.say(FakeDiscord::message(CH, id + 1, OWNER, "another request"));
    delivered(&hub, &db, &other);
    let reference = format!("discord:{CH}/{message}");
    let progress = json!({
        "op":"answer", "message":reference, "text":"Checking the log.", "progress":true
    });
    let (mut lead, _) = LeadBridge::connect(&hub);
    fake.script_in(CH, &[400; 64]);
    let (result, error) = lead.tool(&progress);
    assert!(error && result.contains("0 of 1"), "{result}");
    drop(lead);
    assert!(hub.stop().success());
    fake.unscript_in(CH);
    for fixture in ["hold", "hold-busy", "busy"] {
        hub.fixture("omp", fixture, None);
    }
    // Do not contend with the live hub's single writer. Store maintenance is exercised
    // separately with the real retention clock advanced in the store test.
    db.execute_batch(
        "UPDATE owed_replies SET admitted_ms = 1;
         UPDATE handoffs SET created_ms = 1, updated_ms = 1;",
    )
    .unwrap();
    start(&mut hub);
    let answer = |m: &str| -> String {
        db.query_row(
            "SELECT answer FROM handoffs WHERE relay = 'discord' AND room = ?1 AND message = ?2",
            [CH, m],
            |row| row.get(0),
        )
        .unwrap()
    };
    hub.until(WAIT, || (answer(&other) == "abandoned").then_some(()));
    assert_eq!(answer(&message), "waiting");
    let (mut lead, _) = LeadBridge::connect(&hub);
    let notice = lead.call("bridge.stop", &json!({"answered": false}));
    let context = notice["context"].as_str().unwrap();
    assert!(
        context.contains(&message) && !context.contains(&other),
        "{notice}"
    );
    let (result, error) = lead.tool(&progress);
    assert!(!error && result.contains("already posted"), "{result}");
    let done = json!({"op":"answer", "message":reference, "text":"The log is clean."});
    for _ in 0..2 {
        let (result, error) = lead.tool(&done);
        assert!(!error, "{result}");
    }
    assert_eq!(answer(&message), "posted");
    let (result, error) = lead.tool(&json!({
        "op":"answer", "message":reference, "text":"Still checking.", "progress":true
    }));
    assert!(error && result.contains("already posted"), "{result}");
    let notice = lead.call("bridge.stop", &json!({"answered": false}));
    assert!(notice["context"].is_null(), "{notice}");
    let posts = fake.bot_messages(CH);
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert_eq!(posts[0]["content"], "Checking the log.");
    assert_eq!(posts[1]["content"], "The log is clean.");
    assert_eq!(posts[1]["message_reference"]["message_id"], message);
    assert!(hub.stop().success());
}
