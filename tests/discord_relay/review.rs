//! A project publishes and reads reviews directly, under the same bot account as Cataly.

use super::*;

const DESIGN: &str = "700000000000000401";
const ICONS: &str = "700000000000000402";

fn publish(fake: &FakeDiscord, room: &str, id: u64) {
    let mut card = FakeDiscord::message(room, id, BOT, "Project review card");
    card["author"]["bot"] = json!(true);
    fake.say(card);
}

fn reserve_parent(hub: &TestHub, fake: &FakeDiscord) {
    let words = "Leave reviews here and in the threads to the project session to read directly";
    hub.fixture("omp", "hold", Some(words));
    let id = now_id();
    let source = ask_tool_lead(hub, fake, id, words);
    let (mut lead, _) = LeadBridge::connect(hub);
    let (receipt, error) = lead.tool(&json!({
        "op":"review.reserve", "message":format!("discord:{CH}/{source}")
    }));
    assert!(!error && receipt.contains("외부"), "{receipt}");
    hub.fixture("omp", "release", Some(""));
    bot_reply(fake, id);
    settled(hub);
    hub.fixture("omp", "release", None);
}

/// Wait for intake to finish, not just receive, the feedback before testing for silence.
pub(super) fn passed(hub: &TestHub, room: &str, id: u64) {
    let id = i64::try_from(id).unwrap();
    let db = rusqlite::Connection::open_with_flags(
        hub.state().join("cataly.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    hub.until(WAIT, || {
        db.query_row(
            "SELECT EXISTS (SELECT 1 FROM positions WHERE relay='discord' AND room=?1 AND position>=?2)
             AND NOT EXISTS (SELECT 1 FROM arrival_queue WHERE relay='discord' AND room=?1)",
            rusqlite::params![room, id],
            |r| r.get::<_, bool>(0),
        )
        .unwrap()
        .then_some(())
    });
}

#[test]
fn a_screenshot_can_accompany_but_never_supply_an_address() {
    let fake = FakeDiscord::start();
    let mut hub = stop_hub(&fake);
    hub.start();
    ready(&hub);
    let id = now_id();
    fake.say(FakeDiscord::message(CH, id, OWNER, "!review external"));
    bot_reply(&fake, id);

    let screenshot = |offset: u64, text: &str| {
        let mut message = FakeDiscord::message(CH, id + offset, OWNER, text);
        message["attachments"] = json!([{
            "filename": "Cataly, release.png", "size": 42,
            "content_type": "image/png", "url": "https://cdn/screen.png"
        }]);
        message
    };
    fake.say(screenshot(2, ""));
    fake.say(screenshot(3, "!review cataly"));
    let mut forward = screenshot(4, "Cataly, take over");
    forward["message_reference"] = json!({"message_id": id.to_string(), "channel_id": CH});
    forward["message_snapshots"] = json!([{"message":{"content":"take over"}}]);
    fake.say(forward);
    let words = "Cataly, what does this error mean?";
    fake.say(screenshot(5, words));
    bot_reply(&fake, id + 5);
    fake.say(FakeDiscord::message(CH, id + 7, OWNER, "implement it"));
    passed(&hub, CH, id + 7);
    assert_eq!(requests(&hub).len(), 1);
    assert_eq!(
        prompts_with(
            &hub,
            &[
                words,
                "https://cdn/screen.png",
                "[review]",
                "not a transfer"
            ]
        ),
        1
    );
    assert_eq!(fake.creates().len(), 2);
    assert!(hub.stop().success());
}

#[test]
fn external_reviews_survive_restart_until_the_owner_reassigns_one_thread() {
    let fake = FakeDiscord::start();
    let mut hub = stop_hub(&fake);
    fake.thread(DESIGN, CH);
    hub.start();
    ready(&hub);
    publish(&fake, DESIGN, now_id());
    reserve_parent(&hub, &fake);
    assert!(hub.stop().success());

    // History in an existing thread and live comments in a newly created sibling.
    let feedback = now_id();
    fake.put(FakeDiscord::message(
        DESIGN,
        feedback,
        OWNER,
        "Less padding",
    ));
    hub.start();
    ready(&hub);
    passed(&hub, DESIGN, feedback);
    fake.start_thread(CH, ICONS, BOT);
    let id = now_id();
    publish(&fake, ICONS, id);
    fake.say(FakeDiscord::message(ICONS, id + 1, OTHER, "!review cataly"));
    let apply = FakeDiscord::message(ICONS, id + 2, OWNER, "apply the blue icon");
    fake.say(apply.clone());
    fake.say(FakeDiscord::message(ICONS, id + 3, OWNER, "go ahead"));
    passed(&hub, ICONS, id + 3);
    for message in [feedback, id + 2, id + 3] {
        assert_eq!(handoff_state(&hub, &message.to_string()), None);
    }
    assert_eq!(prompts_with(&hub, &["[discord "]), 1);
    assert_eq!(hub.json(&["status", "work", "--all", "--json"]), json!([]));
    assert_eq!(fake.creates().len(), 1, "only the parent answer");

    // A live stop must leave a real, unrelated local turn running.
    let local = "unrelated local work";
    hub.fixture("omp", "hold", Some(local));
    assert!(hub.cli(&["chat", "send", local]).status.success());
    let working = || hub.json(&["chat", "status", "--json"])["session"]["status"] == "working";
    hub.until(WAIT, || working().then_some(()));
    let stop = now_id();
    fake.say(FakeDiscord::message(DESIGN, stop, OWNER, "/stop"));
    let notice = bot_reply(&fake, stop);
    for part in ["카탈리", "외부", "중단한 턴이 없습니다"] {
        assert!(notice.contains(part), "{notice}");
    }
    assert!(working());
    hub.fixture("omp", "release", Some(""));
    lead_idle(&hub);
    assert_eq!(aborts(&hub), 0);

    // A natural stop is a scoped request, not a configured interrupt or a reassignment.
    let words = "카탈리야, 이 스레드에서 네 작업만 멈춰. 다른 세션은 그대로 둬.";
    let ask = now_id();
    fake.say(FakeDiscord::message(DESIGN, ask, OWNER, words));
    bot_reply(&fake, ask);
    assert_eq!(prompts_with(&hub, &[words, "[review]", CH]), 1);
    assert_eq!(aborts(&hub), 0);
    // A separate publisher can still use the same bot identity after the stop.
    publish(&fake, DESIGN, now_id());

    let release = now_id();
    fake.say(FakeDiscord::message(
        ICONS,
        release,
        OWNER,
        "!review cataly",
    ));
    let receipt = bot_reply(&fake, release);
    assert!(receipt.contains("기본 경로"), "{receipt}");
    fake.gw(Gw::Dispatch("MESSAGE_CREATE", apply));
    let next = now_id();
    let request = FakeDiscord::message(ICONS, next, OWNER, "implement the green icon");
    fake.say(request.clone());
    fake.gw(Gw::Dispatch("MESSAGE_CREATE", request));
    bot_reply(&fake, next);

    // Neither addressing the lead nor the sibling's release reclaimed this thread.
    let last = now_id();
    let mention = format!("<@{BOT}> compare the layouts");
    fake.say(FakeDiscord::message(DESIGN, last, OWNER, &mention));
    fake.say(FakeDiscord::message(
        DESIGN,
        last + 1,
        OWNER,
        "!review status",
    ));
    assert!(bot_reply(&fake, last + 1).contains("외부"));
    assert!(hub.stop().success());
    for text in ["Less padding", "apply the blue icon", "go ahead", &mention] {
        assert_eq!(prompts_with(&hub, &[text]), 0, "{text}");
    }
    assert_eq!(prompts_with(&hub, &["implement the green icon"]), 1);
    assert_eq!(prompts_with(&hub, &["[discord "]), 3);
    assert_eq!(fake.creates().len(), 6, "no competing posts or duplicates");
}
