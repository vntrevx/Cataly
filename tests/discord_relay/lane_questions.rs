//! A work session's own headless dialogs, through Discord and back to the OMP wire.

use serde_json::{Value, json};

use super::{
    CH, FakeDiscord, OTHER, OWNER, TestHub, WAIT, button, callback, desk_idle,
    lane_hub_with_discord, lane_in_thread, now_id, posts_with, prompts_with,
};

fn work(fake: &FakeDiscord, discord: &str) -> (TestHub, String) {
    let (hub, cwd) = lane_hub_with_discord(fake, &["ask"], "fake/primary", discord);
    let thread = lane_in_thread(&hub, fake, 800_000_000_000_000_518, &cwd);
    (hub, thread)
}

fn ask(hub: &TestHub, mut frame: Value) {
    frame["type"] = json!("extension_ui_request");
    hub.fixture("omp", "ask.json", Some(&frame.to_string()));
    hub.call(
        "lane",
        json!({"op": "send", "key": "w-1", "text": "ASK now"}),
    )
    .unwrap();
}

fn posted(fake: &FakeDiscord, thread: &str, marker: &str) -> Value {
    fake.wait(WAIT, |f| {
        f.bot_messages(thread).into_iter().find(|m| {
            m["content"]
                .as_str()
                .is_some_and(|text| text.contains(marker))
        })
    })
}

fn closed(fake: &FakeDiscord, thread: &str, id: &str) {
    fake.wait(WAIT, |f| {
        f.bot_messages(thread)
            .into_iter()
            .find(|m| m["id"] == id && m["components"] == json!([]))
    });
}

fn responses(hub: &TestHub) -> Vec<Value> {
    std::fs::read_to_string(hub.root.join("bin/omp-data/responses"))
        .unwrap_or_default()
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

// Closing a card and an idle readback can both precede OMP reading the pipe.
pub(super) fn wait_responses(hub: &TestHub, count: usize) -> Vec<Value> {
    hub.until(WAIT, || {
        let replies = responses(hub);
        (replies.len() >= count).then_some(replies)
    })
}

#[test]
fn only_the_owner_in_the_work_thread_can_answer_a_radio_form() {
    let fake = FakeDiscord::start();
    let (mut hub, thread) = work(&fake, "remote_approvals = false\n");
    let html = r#"<form><p>Release review</p><fieldset><legend>How did it go?</legend>
        <label><input type="radio" name="result" value="ok"> Passed</label>
        <label><input type="radio" name="result" value="partial"> Partly</label>
        <label><input type="radio" name="result" value="rollback"> Revert</label>
        <label><input type="radio" name="result" value="later" checked> Defer</label>
        </fieldset><input type="hidden" name="branch" value="unshown"></form>"#;
    ask(&hub, json!({"id":"review", "method":"form", "html":html}));
    let card = posted(&fake, &thread, "Release review");
    let id = card["id"].as_str().unwrap();
    let text = card["content"].as_str().unwrap();
    assert!(
        text.contains("`w-1`") && text.contains("How did it go?"),
        "{card}"
    );
    assert!(!text.contains("unshown"));
    assert_eq!(card["components"][0]["components"][3]["style"], 1);
    assert_eq!(posts_with(&fake, CH, "Release review"), [] as [String; 0]);
    for (n, (user, room)) in [(OTHER, thread.as_str()), (OWNER, CH)]
        .into_iter()
        .enumerate()
    {
        fake.press(user, room, id, &button(&card, 0));
        let refusal = callback(&fake, n).body;
        assert_eq!(refusal["type"], 4);
        assert_eq!(refusal["data"]["flags"], 64);
        assert_eq!(responses(&hub), [] as [Value; 0]);
    }
    fake.press(OWNER, &thread, id, &button(&card, 2));
    assert_eq!(callback(&fake, 2).body["type"], 6);
    closed(&fake, &thread, id);
    desk_idle(&hub);
    fake.press(OWNER, &thread, id, &button(&card, 0));
    assert_eq!(callback(&fake, 3).body["type"], 4);
    assert_eq!(
        wait_responses(&hub, 1),
        [json!({"type":"extension_ui_response", "id":"review",
            "data":{"result":"rollback", "branch":"unshown"}})]
    );
    assert!(hub.stop().success());
}

/// A local answer wins while Discord holds the callback. The very same OMP ID is reused for
/// another question before Discord replies. Neither that ACK nor a mismatched button may answer it.
#[test]
fn a_reused_work_dialog_id_does_not_inherit_the_previous_press() {
    let fake = FakeDiscord::start();
    let (mut hub, thread) = work(&fake, "");
    let confirm = |title: &str| json!({"id":"same", "method":"confirm", "title":title});
    ask(&hub, confirm("First request?"));
    let first = posted(&fake, &thread, "First request?");
    let old = first["id"].as_str().unwrap();
    let release = fake.press_held(OWNER, &thread, old, &button(&first, 0));
    assert_eq!(callback(&fake, 0).body["type"], 6);
    let status = hub.json(&["status", "work", "w-1", "--json"]);
    let id = status[0]["dialogs"][0]["id"].as_str().unwrap();
    let local = hub.cli(&["work", "answer", "w-1", id, r#"{"confirmed":false}"#]);
    assert!(local.status.success(), "{local:?}");
    let local_answer = json!({"type":"extension_ui_response", "id":"same", "confirmed":false});
    assert_eq!(wait_responses(&hub, 1), std::slice::from_ref(&local_answer));
    desk_idle(&hub);
    ask(&hub, confirm("Second request?"));
    let second = posted(&fake, &thread, "Second request?");
    let current = second["id"].as_str().unwrap();
    release.send(()).unwrap();
    closed(&fake, &thread, old);
    fake.press(OWNER, &thread, current, &button(&first, 0));
    assert_eq!(callback(&fake, 1).body["type"], 4);
    assert_eq!(responses(&hub), std::slice::from_ref(&local_answer));
    let reply = now_id();
    let mut yes = FakeDiscord::message(&thread, reply, OWNER, "Yes");
    yes["message_reference"] = json!({"message_id":current, "channel_id":thread});
    fake.say(yes);
    closed(&fake, &thread, current);
    desk_idle(&hub);
    assert_eq!(
        wait_responses(&hub, 2),
        [
            local_answer,
            json!({"type":"extension_ui_response", "id":"same", "confirmed":true})
        ]
    );
    assert_eq!(
        prompts_with(&hub, &[&format!("[discord {thread}/{reply}]")]),
        0
    );
    assert!(hub.stop().success());
}

#[test]
fn work_text_and_select_answers_reach_the_session_not_its_inbox() {
    let fake = FakeDiscord::start();
    let (mut hub, thread) = work(&fake, "");
    for (method, text, expected) in [
        ("input", "use the staging copy", "use the staging copy"),
        ("select", "2", "Second"),
    ] {
        let title = format!("Request for {method}");
        ask(
            &hub,
            json!({"id":method, "method":method, "title":title, "options":["First", "Second"]}),
        );
        let card = posted(&fake, &thread, &title);
        let owner_message = now_id();
        let mut answer = FakeDiscord::message(&thread, owner_message, OWNER, text);
        answer["message_reference"] = json!({"message_id":card["id"], "channel_id":thread});
        fake.say(answer);
        // Idle does not imply the dialog has been answered. Observe the actual wire response.
        let response = hub.until(WAIT, || {
            responses(&hub).into_iter().find(|r| r["id"] == method)
        });
        assert_eq!(
            response,
            json!({"type":"extension_ui_response", "id":method, "value":expected})
        );
        closed(&fake, &thread, card["id"].as_str().unwrap());
        desk_idle(&hub);
        assert_eq!(
            prompts_with(&hub, &[&format!("[discord {thread}/{owner_message}]")]),
            0
        );
        assert!(posts_with(&fake, CH, &title).is_empty(), "{card}");
    }
    assert!(hub.stop().success());
}

#[test]
fn a_work_form_default_submits_the_checked_value_to_the_lane() {
    let fake = FakeDiscord::start();
    let (mut hub, thread) = work(&fake, "form_default_after = \"2s\"\n");
    hub.call(
        "lane",
        json!({"op":"send", "key":"w-1", "text":"ASK for a color"}),
    )
    .unwrap();
    let card = posted(&fake, &thread, "Pick a color");
    closed(&fake, &thread, card["id"].as_str().unwrap());
    desk_idle(&hub);
    assert_eq!(
        wait_responses(&hub, 1),
        [json!({
            "type":"extension_ui_response", "id":"d1", "data":{"color":"Blue"}
        })]
    );
    assert!(hub.stop().success());
}

#[test]
fn a_refused_work_form_names_its_local_command_without_exposing_html() {
    let fake = FakeDiscord::start();
    let (mut hub, thread) = work(&fake, "");
    ask(
        &hub,
        json!({
            "id":"local-1", "method":"form", "title":"Local details",
            "html":r#"<form><input type="password" name="secret" value="private-value"></form>"#
        }),
    );
    let notice = posted(&fake, &thread, "cataly work answer w-1 local-1");
    let text = notice["content"].as_str().unwrap();
    assert!(text.contains("Local details"));
    assert!(text.contains("cataly status work w-1 --dialog local-1"));
    assert!(!text.contains("private-value"));
    assert!(notice["components"].is_null());
    assert_eq!(posts_with(&fake, CH, "Local details"), [] as [String; 0]);
    let local = hub.cli(&["work", "answer", "w-1", "local-1", r#"{"cancelled":true}"#]);
    assert!(local.status.success(), "{local:?}");
    desk_idle(&hub);
    assert_eq!(
        posts_with(&fake, &thread, "cataly work answer w-1 local-1").len(),
        1
    );
    assert!(hub.stop().success());
}
