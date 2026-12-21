//! A content filter offers a new conversation, not another attempt at any previous request.

use super::*;

const FIRST: u64 = 800_000_000_000_000_091;
const SECOND: u64 = FIRST + 100;

fn lead_session(hub: &TestHub) -> (String, PathBuf) {
    let lead = hub.json(&["chat", "status", "--json"]);
    (
        lead["session"]["session_id"].as_str().unwrap().to_string(),
        PathBuf::from(lead["session"]["session_file"].as_str().unwrap()),
    )
}

fn start_filtered(hub: &mut TestHub) -> (String, PathBuf) {
    hub.fixture("omp", "fail", Some("FILTERED"));
    hub.start();
    ready(hub);
    lead_session(hub)
}

fn public_text(card: &Value) -> &str {
    let text = card["content"].as_str().unwrap();
    assert!(!text.trim().is_empty(), "{card}");
    for private in [
        "FILTERED",
        "Provider",
        "finish",
        "content_filter",
        "--force",
    ] {
        assert!(!text.contains(private), "{card}");
    }
    text
}

fn offer(fake: &FakeDiscord, room: &str, source: u64, request: &str) -> Value {
    fake.say(FakeDiscord::message(room, source, OWNER, request));
    let card = fake.wait(WAIT, |f| {
        f.bot_messages(room).into_iter().find(|m| {
            m["content"]
                .as_str()
                .is_some_and(|text| text.contains("콘텐츠 필터"))
        })
    });
    let text = public_text(&card);
    assert!(
        text.contains("확인") && text.contains("새 메시지"),
        "{text}"
    );
    assert!(text.contains("보내지 않"), "{text}");
    card
}

fn command_offer(fake: &FakeDiscord) -> Value {
    let card = offer(fake, CH, FIRST, "private FILTERED request");
    let text = public_text(&card);
    let (_, after_stop) = text.split_once("cataly chat stop").unwrap();
    assert!(after_stop.contains("cataly chat start --fresh"), "{text}");
    assert!(card["components"].as_array().is_none_or(Vec::is_empty));
    card
}

fn closed(fake: &FakeDiscord, room: &str, card: &Value) {
    let edited = fake.wait(WAIT, |f| {
        f.bot_messages(room).into_iter().find(|m| {
            m["id"] == card["id"]
                && m["content"] != card["content"]
                && m["components"].as_array().is_none_or(Vec::is_empty)
        })
    });
    let text = public_text(&edited);
    assert!(!text.contains("cataly chat"), "{text}");
}

/// Wait for a subsequent round trip before checking *all* posts, including unlinked answers and
/// repeated creates Discord might have deduplicated. Only the new request gets a reply.
fn new_answer(fake: &FakeDiscord, notices: usize) {
    // A hub restart may have advanced the position past the notice itself.
    let new = now_id();
    fake.say(FakeDiscord::message(CH, new, OWNER, "new owner request"));
    assert_eq!(bot_reply(fake, new), "ok");
    let posts = fake.creates();
    assert_eq!(posts.len(), notices + 1, "{posts:?}");
    let replies: Vec<_> = posts.iter().filter_map(reference).collect();
    assert_eq!(replies, [new.to_string()]);
}

fn clean_restart(hub: &TestHub, fake: &FakeDiscord, old: &(String, PathBuf), refused: &[&str]) {
    ready(hub);
    let (id, file) = lead_session(hub);
    assert_ne!(id, old.0, "a new session, not a resume");
    assert_ne!(file, old.1);
    new_answer(fake, refused.len());
    assert_eq!(lead_session(hub).0, id, "only one restart");
    let before = requests_in(&old.1);
    assert_eq!(before.len(), refused.len(), "{before:?}");
    for (entry, request) in before.iter().zip(refused) {
        assert!(entry.contains(request), "{entry}");
        assert_eq!(prompts_with(hub, &[request]), 1, "replayed {request}");
    }
    let transcript = std::fs::read_to_string(&file).unwrap();
    assert!(!transcript.contains("FILTERED"), "{transcript}");
    let after = requests_in(&file);
    assert_eq!(after.len(), 1, "{after:?}");
    assert!(after[0].contains("new owner request"), "{after:?}");
}

#[test]
fn only_the_owner_can_restart_once_and_the_refused_request_stays_in_the_old_file() {
    let fake = FakeDiscord::start();
    let mut hub = relay_hub(&fake, &[], "");
    let old = start_filtered(&mut hub);
    let request = "private FILTERED request";
    let card = offer(&fake, CH, FIRST, request);
    let id = card["id"].as_str().unwrap();
    let restart = button(&card, 0);
    assert_eq!(
        card["components"][0]["components"][0]["label"],
        "새 세션으로 재시작"
    );
    let event = hub.until(WAIT, || {
        hub.events()
            .into_iter()
            .find(|e| e["kind"] == "session.filtered")
    });
    assert!(
        event["text"].as_str().unwrap().contains("content_filter"),
        "{event}"
    );

    fake.press(OTHER, CH, id, &restart);
    let refusal = callback(&fake, 0);
    assert_eq!(refusal.body["type"], 4);
    assert_eq!(refusal.body["data"]["flags"], 64);
    assert_eq!(lead_session(&hub).0, old.0);

    // Even a provider that would now accept the old request must not see it again.
    hub.fixture("omp", "fail", None);
    fake.press(OWNER, CH, id, &restart);
    assert_eq!(callback(&fake, 1).body["type"], 6);
    closed(&fake, CH, &card);
    fake.press(OWNER, CH, id, &restart);
    assert_eq!(callback(&fake, 2).body["type"], 4);
    clean_restart(&hub, &fake, &old, &[request]);
    assert_eq!(fake.calls("POST", "/callback").len(), 3);
    assert!(hub.stop().success());
}

#[test]
fn a_second_refusal_in_another_room_replaces_the_offer_without_joining_requests() {
    const ROOM: &str = "600000000000000007";
    let fake = FakeDiscord::start();
    let mut hub = relay_hub(&fake, &[], "");
    fake.channel(ROOM, 0, None);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&config.replace(
        &format!("channels = [\"{CH}\"]"),
        &format!("channels = [\"{CH}\", \"{ROOM}\"]"),
    ));
    let old = start_filtered(&mut hub);
    let requests = ["first FILTERED task", "second FILTERED task"];
    let first = offer(&fake, CH, FIRST, requests[0]);
    let second = offer(&fake, ROOM, SECOND, requests[1]);
    closed(&fake, CH, &first);
    fake.press(OWNER, CH, first["id"].as_str().unwrap(), &button(&first, 0));
    assert_eq!(callback(&fake, 0).body["type"], 4);
    assert_eq!(lead_session(&hub).0, old.0);

    hub.fixture("omp", "fail", None);
    fake.press(
        OWNER,
        ROOM,
        second["id"].as_str().unwrap(),
        &button(&second, 0),
    );
    assert_eq!(callback(&fake, 1).body["type"], 6);
    closed(&fake, ROOM, &second);
    clean_restart(&hub, &fake, &old, &requests);
    assert!(hub.stop().success());
}

fn without_buttons(fake: &FakeDiscord) -> TestHub {
    fake.set_interactions_url("https://example.invalid/interactions");
    relay_hub(fake, &[], "")
}

#[test]
fn plain_stop_and_fresh_start_do_not_resend_the_refused_request() {
    let fake = FakeDiscord::start();
    let mut hub = without_buttons(&fake);
    let old = start_filtered(&mut hub);
    let card = command_offer(&fake);
    hub.fixture("omp", "fail", None);
    let stop = hub.cli(&["chat", "stop"]);
    assert!(stop.status.success(), "{stop:?}");
    let start = hub.cli(&["chat", "start", "--fresh"]);
    assert!(start.status.success(), "{start:?}");
    closed(&fake, CH, &card);
    clean_restart(&hub, &fake, &old, &["private FILTERED request"]);
    assert!(hub.stop().success());
}

#[test]
fn a_successful_turn_withdraws_the_command_notice() {
    let fake = FakeDiscord::start();
    let mut hub = without_buttons(&fake);
    let old = start_filtered(&mut hub);
    let card = command_offer(&fake);
    new_answer(&fake, 1);
    closed(&fake, CH, &card);
    assert_eq!(lead_session(&hub), old);
    assert_eq!(prompts_with(&hub, &["FILTERED"]), 1);
    assert!(hub.stop().success());
}

#[test]
fn a_hub_restart_withdraws_the_command_notice_before_another_turn() {
    let fake = FakeDiscord::start();
    let mut hub = without_buttons(&fake);
    start_filtered(&mut hub);
    let card = command_offer(&fake);
    // The notice is published by edit after registration. Only the new hub can withdraw it.
    hub.crash();
    hub.start();
    ready(&hub);
    closed(&fake, CH, &card);
    new_answer(&fake, 1);
    assert_eq!(prompts_with(&hub, &["FILTERED"]), 1);
    assert!(hub.stop().success());
}
