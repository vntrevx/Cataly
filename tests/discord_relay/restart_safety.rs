//! A Discord restart press is authority over one refused turn, not over the next live chat.

use super::*;

const SOURCE: u64 = 800_000_000_000_000_921;
const REQUEST: &str = "make the requested change exactly once";

fn chat(hub: &TestHub) -> Value {
    hub.json(&["chat", "status", "--json"])
}

fn restart_card(hub: &TestHub, fake: &FakeDiscord) -> Value {
    let card = question(fake);
    assert!(card["content"].as_str().unwrap().contains("콘텐츠 필터"));
    lead_idle(hub);
    card
}

fn filtered_chat(fake: &FakeDiscord) -> (TestHub, Value) {
    let mut hub = relay_hub(fake, &[], "");
    hub.fixture("omp", "fail", Some(REQUEST));
    hub.start();
    ready(&hub);
    ask_tool_lead(&hub, fake, SOURCE, REQUEST);
    let card = restart_card(&hub, fake);
    hub.fixture("omp", "fail", None);
    (hub, card)
}

fn wait_closed(fake: &FakeDiscord, card: &Value) {
    fake.wait(WAIT, |f| {
        f.bot_messages(CH)
            .into_iter()
            .find(|m| m["id"] == card["id"] && m["components"] == json!([]))
    });
}

fn ask_again(fake: &FakeDiscord, id: u64) {
    fake.say(FakeDiscord::message(CH, id, OWNER, "a different request"));
    assert_eq!(bot_reply(fake, id), "ok");
}

/// A successful round trip on the *same process*, not a stop followed by a resume.
fn still_live(hub: &TestHub, fake: &FakeDiscord, before: &Value) {
    ask_again(fake, SOURCE + 2);
    let after = chat(hub);
    assert_eq!(after["phase"], "live", "{after}");
    for field in ["session_id", "pid"] {
        assert_eq!(after["session"][field], before["session"][field], "{after}");
    }
    assert_eq!(prompts_with(hub, &[REQUEST]), 1);
}

/// Reserve the button, but withhold Discord's acknowledgement until an answer or an explicit
/// replacement has made it stale. The closing edit is the barrier after the deferred callback.
#[test]
fn a_delayed_press_cannot_stop_a_chat_that_answered_or_was_replaced() {
    for replace in [false, true] {
        let fake = FakeDiscord::start();
        let (mut hub, card) = filtered_chat(&fake);
        let old = chat(&hub);
        let release = fake.press_held(OWNER, CH, card["id"].as_str().unwrap(), &button(&card, 0));
        assert_eq!(callback(&fake, 0).body["type"], 6);
        let current = if replace {
            assert!(hub.cli(&["chat", "stop"]).status.success());
            let start = hub.cli(&["chat", "start", "--fresh"]);
            assert!(start.status.success(), "{start:?}");
            ready(&hub);
            let new = chat(&hub);
            assert_ne!(new["session"]["session_id"], old["session"]["session_id"]);
            new
        } else {
            ask_again(&fake, SOURCE + 1);
            lead_idle(&hub);
            old
        };
        release.send(()).unwrap();
        wait_closed(&fake, &card);
        still_live(&hub, &fake, &current);
        assert!(hub.stop().success());
    }
}

#[test]
fn a_pin_added_while_the_owner_press_is_pending_prevents_the_stop() {
    let fake = FakeDiscord::start();
    let (mut hub, card) = filtered_chat(&fake);
    let old = chat(&hub);
    let release = fake.press_held(OWNER, CH, card["id"].as_str().unwrap(), &button(&card, 0));
    assert_eq!(callback(&fake, 0).body["type"], 6);
    let id = old["session"]["session_id"].as_str().unwrap();
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&config.replace("[lead]\n", &format!("[lead]\nsession_id = \"{id}\"\n")));
    let reload = hub.cli(&["config", "reload"]);
    assert!(reload.status.success(), "{reload:?}");
    release.send(()).unwrap();
    let refusal = fake.wait(WAIT, |f| f.calls("POST", "/webhooks/").into_iter().next());
    assert_eq!(refusal.body["flags"], 64);
    still_live(&hub, &fake, &old);
    assert!(hub.stop().success());
}

fn held_on(hub: &TestHub, old: &Value) {
    let held = hub.until(WAIT, || {
        let view = chat(hub);
        (view["phase"] == "held").then_some(view)
    });
    assert_eq!(held["anchor"]["session_id"], old["session"]["session_id"]);
    assert!(held["session"]["pid"].is_null(), "{held}");
}

/// A failed fresh launch must not leave a second delivery waiting for the owner's next start,
/// either in memory or on disk. Drive another request through the resumed chat before counting.
#[test]
fn plain_start_after_a_failed_button_restart_resumes_without_redelivery() {
    for restart_hub in [false, true] {
        let fake = FakeDiscord::start();
        let (mut hub, card) = filtered_chat(&fake);
        let old = chat(&hub);
        hub.fixture("omp", "refuse-fresh-launch", Some(""));
        fake.press(OWNER, CH, card["id"].as_str().unwrap(), &button(&card, 0));
        wait_closed(&fake, &card);
        held_on(&hub, &old);
        assert!(hub.root.join("bin/omp-data/refused-fresh-launch").is_file());
        hub.fixture("omp", "refuse-fresh-launch", None);
        if restart_hub {
            assert!(hub.stop().success());
            hub.start();
            hub.until(WAIT, || {
                (hub.json(&["status", "--json"])["omp"]["meets_minimum"] == true).then_some(())
            });
            held_on(&hub, &old);
        }
        let start = hub.cli(&["chat", "start"]);
        assert!(start.status.success(), "{start:?}");
        ready(&hub);
        ask_again(&fake, now_id());
        let resumed = chat(&hub);
        for field in ["session_id", "session_file"] {
            assert_eq!(resumed["session"][field], old["session"][field]);
        }
        assert_eq!(prompts_with(&hub, &[REQUEST]), 1);
        let source = SOURCE.to_string();
        assert!(
            fake.creates()
                .iter()
                .all(|c| reference(c).as_deref() != Some(source.as_str()))
        );
        assert!(hub.stop().success());
    }
}

/// The tool's answer has reached Discord before the model fails. A fresh session must neither
/// redo the owner's work nor reopen the already settled hand-off.
#[test]
fn a_tool_answer_before_terminal_refusal_stays_answered_after_restart() {
    let fake = FakeDiscord::start();
    let mut hub = tool_hub(&fake, &["fail-on-release"]);
    hub.fixture("omp", "hold", Some(REQUEST));
    hub.start();
    ready(&hub);
    let old = session_file(&hub);
    let source = ask_tool_lead(&hub, &fake, SOURCE, REQUEST);
    let (mut lead, _) = LeadBridge::connect(&hub);
    let (said, error) = lead.tool(&json!({
        "op": "answer", "message": format!("discord:{CH}/{source}"), "text": "change completed"
    }));
    assert!(!error, "{said}");
    drop(lead);
    assert_eq!(bot_reply(&fake, SOURCE), "change completed");
    hub.until(WAIT, || owed_settled(&hub, &source).then_some(()));
    assert_eq!(handoff_answer(&hub, &source), "posted");
    hub.fixture("omp", "release", Some(""));
    let card = restart_card(&hub, &fake);
    hub.fixture("omp", "hold", None);
    fake.press(OWNER, CH, card["id"].as_str().unwrap(), &button(&card, 0));
    wait_closed(&fake, &card);
    ready(&hub);
    let fresh = session_file(&hub);
    assert_ne!(fresh, old);
    ask_tool_lead(&hub, &fake, SOURCE + 1, "a new and unrelated task");
    lead_idle(&hub);
    assert!(!std::fs::read_to_string(fresh).unwrap().contains(REQUEST));
    assert_eq!(prompts_with(&hub, &[REQUEST]), 1);
    assert_eq!(handoff_answer(&hub, &source), "posted");
    assert!(owed_settled(&hub, &source));
    assert_eq!(
        fake.creates()
            .iter()
            .filter(|c| reference(c).as_deref() == Some(source.as_str()))
            .count(),
        1
    );
    assert!(hub.stop().success());
}
