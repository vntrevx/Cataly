//! Status explains waits without acting on them or exposing the request in diagnostics.

use std::time::Duration;

use serde_json::Value;

use super::{
    TestHub, awake_hub, lead_view, now_ms, open_lane, settled, store, taking_input, user_entries,
};

fn wait<'a>(status: &'a Value, phase: &str, reason: &str) -> &'a Value {
    status["waits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["phase"] == phase && w["reason"] == reason)
        .unwrap_or_else(|| panic!("missing {phase}/{reason}: {status}"))
}

fn text(hub: &TestHub, args: &[&str]) -> String {
    let out = hub.cli(args);
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn an_unconfirmed_steer_waits_for_the_running_turn_without_a_timeout() {
    let mut hub = awake_hub(&["hold-busy", "no-boundary"], "");
    hub.fixture("omp", "hold", Some("BUSY"));
    hub.start();
    taking_input(&hub, &Value::Null);
    hub.json(&["chat", "send", "BUSY", "--json"]);
    let before = hub.until(Duration::from_secs(20), || {
        let v = lead_view(&hub);
        (v["session"]["status"] == "working" && v["sent"] == 0).then_some(v)
    });
    let sent = hub.json(&["chat", "send", "private-steer", "--json"]);
    assert_eq!(sent["state"], "sent", "{sent}");
    let later = hub.json(&["chat", "send", "private-correction", "--json"]);
    assert_eq!(later["state"], "sent", "{later}");
    assert_eq!(lead_view(&hub)["sent"], 2);
    for v in [lead_view(&hub), hub.json(&["status", "--json"])] {
        let turn = wait(&v, "turn", "model_or_tools");
        assert_eq!(turn["since_ms"], before["session"]["turn_started_ms"]);
        assert!(turn["elapsed_ms"].is_u64());
        let pending = wait(&v, "confirmation", "busy_no_timeout");
        assert!(pending["since_ms"].is_i64());
        assert!(!v["waits"].to_string().contains("private-steer"));
    }
    let rendered = text(&hub, &["status"]);
    assert!(
        rendered.contains("no timeout") && rendered.contains("model or tools"),
        "{rendered}"
    );
    hub.fixture("omp", "release", Some(""));
    let after = settled(&hub, |_| true);
    for marker in ["private-steer", "private-correction"] {
        assert_eq!(user_entries(&after["session"]["session_file"], marker), 1);
    }
    assert!(
        !after["waits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["phase"] == "confirmation")
    );
}

#[test]
fn a_dialog_explains_why_owner_input_is_still_queued() {
    let mut hub = awake_hub(&["ask"], "");
    hub.start();
    taking_input(&hub, &Value::Null);
    hub.json(&["chat", "send", "ASK choose", "--json"]);
    hub.until(Duration::from_secs(20), || {
        (lead_view(&hub)["session"]["status"] == "blocked").then_some(())
    });
    let receipt = hub.json(&["chat", "send", "private-pending", "--json"]);
    assert_eq!(receipt["state"], "waiting");
    let v = lead_view(&hub);
    wait(&v, "turn", "dialog");
    assert_eq!(wait(&v, "queue", "owner_pending")["count"], 1);
    let rendered = text(&hub, &["chat", "status"]);
    assert!(
        rendered.contains("owner pending") && !rendered.contains("private-pending"),
        "{rendered}"
    );
    text(
        &hub,
        &["chat", "answer", "d1", r#"{"data":{"color":"Blue"}}"#],
    );
    let after = settled(&hub, |_| true);
    assert_eq!(
        user_entries(&after["session"]["session_file"], "private-pending"),
        1
    );
}

#[test]
fn work_status_times_the_turn_not_the_age_of_the_lane() {
    let mut hub = awake_hub(
        &["hold-busy"],
        "[lanes]\nmodel = \"fake/primary\"\ncwd = \"/tmp\"\n",
    );
    hub.fixture("omp", "hold", Some("Do the work."));
    hub.start();
    taking_input(&hub, &Value::Null);
    open_lane(&hub, "busy-1").unwrap();
    let row = hub.until(Duration::from_secs(20), || {
        let v = hub.json(&["status", "work", "busy-1", "--json"]);
        (v[0]["agent"] == "working").then(|| v[0].clone())
    });
    let turn = wait(&row, "turn", "model_or_tools");
    assert!(turn["since_ms"].as_i64().unwrap() >= row["opened_ms"].as_i64().unwrap());
    assert!(turn["elapsed_ms"].is_u64());
    let rendered = text(&hub, &["status", "work", "busy-1"]);
    assert!(rendered.contains("model or tools"), "{rendered}");
    hub.fixture("omp", "release", Some(""));
}

#[test]
fn old_abandoned_and_retrying_replies_do_not_disappear_with_recent_history() {
    let mut hub = TestHub::new("");
    hub.start();
    assert!(hub.stop().success());
    let db = store(&hub);
    let old = now_ms() - 3_600_000;
    db.execute_batch(&format!(
        "INSERT INTO owed_replies (relay,room,message,admitted_ms,text,settled_ms) VALUES
         ('discord','7','1',{old},'private-abandoned',NULL),
         ('discord','7','2',{old},'private-posting',NULL),
         ('discord','7','3',{old},'private-settled',{old}),
         ('discord','7','4',{old},'private-unanswered',NULL);
         INSERT INTO handoffs (relay,room,message,seq,target,request_id,digest,state,answer,created_ms,updated_ms) VALUES
         ('discord','7','1',1,'lead','a','d','delivered','abandoned',{old},{old}),
         ('discord','7','2',2,'lead','b','d','delivered','posting',{old},{old}),
         ('discord','7','4',4,'lead','c','d','delivered','waiting',{old},{old});
         INSERT INTO outbox_parts (relay,room,source,idx,text,nonce,state,created_ms,updated_ms,uncertain,retry_done,attempted_ms)
         VALUES ('discord','7','2',0,'private-post','private-nonce','pending',{old},{old},1,1,{old});"
    )).unwrap();
    hub.start();
    let relay = hub.json(&["status", "discord", "--json"]);
    assert_eq!(relay["counts"]["owed_open"], 3, "{relay}");
    assert_eq!(relay["replies_pending"], true);
    assert_eq!(
        wait(&relay, "reply", "abandoned")["reference"],
        "discord:7/1"
    );
    for v in [relay, lead_view(&hub), hub.json(&["status", "--json"])] {
        assert_eq!(wait(&v, "reply", "unanswered")["since_ms"], old);
        assert!(
            wait(&v, "reply", "abandoned")["elapsed_ms"]
                .as_i64()
                .unwrap()
                >= 3_600_000
        );
        assert_eq!(wait(&v, "dispatch", "retry_unconfirmed")["count"], 1);
        assert!(!v.to_string().contains("private-"), "{v}");
    }
    let rendered = text(&hub, &["status", "discord"]);
    assert!(
        rendered.contains("abandoned")
            && rendered.contains("discord:7/1")
            && rendered.contains("retry unconfirmed"),
        "{rendered}"
    );
}
