//! The decisions board (`[decisions]`): one message per open decision in its Discord room, kept by
//! Cataly's tool and the store, never closed by the hub.

use serde_json::{Value, json};

use super::support::discord::GUILD;
use super::{BOT, CH, FakeDiscord, LeadBridge, OTHER, OWNER, TestHub, WAIT, ready, relay_hub};

const BOARD: &str = "600000000000000077";
/// A thread for the board, under a channel the hub does not watch.
const BOARD_PARENT: &str = "600000000000000078";
const BOARD_THREAD: &str = "600000000000000079";
const ASKED: &str = "800000000000000501";

/// A Discord ID made now, as a message the owner writes now has: the board tells his answers by it.
fn fresh_id(after: u64) -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    // A millisecond on, so it is after anything the hub stamped before.
    let ms = u64::try_from(now).unwrap() + 1 - 1_420_070_400_000;
    // Separate fixture messages by a Discord worker ID so the fake's sequential bot replies
    // between them cannot claim a fixture's ID, even when they all land in one millisecond.
    (ms << 22) + (after << 12)
}

fn board_config(destination: Option<&str>) -> String {
    let mut out = format!(
        "[outgoing]\nplaceholder_words = [\"TODO\"]\n\
         [destinations.decisions]\nkind = \"discord\"\nchannel = \"{}\"\n",
        destination.unwrap_or(BOARD)
    );
    if destination.is_some() {
        out.push_str("[decisions]\ndestination = \"decisions\"\n");
    }
    out
}

fn board_hub(fake: &FakeDiscord, destination: Option<&str>) -> TestHub {
    fake.channel(BOARD, 0, None);
    fake.channel(BOARD_PARENT, 0, None);
    fake.thread(BOARD_THREAD, BOARD_PARENT);
    for room in [BOARD, BOARD_THREAD] {
        fake.strict_edits(room);
    }
    fake.put(FakeDiscord::message(
        CH,
        ASKED.parse().unwrap(),
        BOT,
        "Which database should we use for the service?",
    ));
    relay_hub(fake, &[], &board_config(destination))
}

/// Points the board elsewhere (or turns it off) and applies the config.
fn reload(hub: &TestHub, destination: Option<&str>) {
    let file = hub.config_path();
    let text = std::fs::read_to_string(&file).unwrap();
    let start = text.find("[outgoing]").unwrap();
    let end = text[start..]
        .find("[jobs.")
        .map_or(text.len(), |i| start + i);
    let next = format!(
        "{}{}\n{}",
        &text[..start],
        board_config(destination),
        &text[end..]
    );
    hub.write_config(&next);
    let out = hub.cli(&["config", "reload"]);
    assert!(out.status.success(), "{out:?}");
}

fn open(lead: &mut LeadBridge, key: &str, title: &str, summary: &str) -> (String, bool) {
    lead.tool(&json!({
        "op": "decision.open",
        "key": key,
        "title": title,
        "text": summary,
        "message": format!("discord:{CH}/{ASKED}"),
    }))
}

fn open_ok(lead: &mut LeadBridge, key: &str, title: &str, summary: &str) -> String {
    let (said, error) = open(lead, key, title, summary);
    assert!(!error, "{said}");
    said
}

fn op(lead: &mut LeadBridge, input: &Value) -> String {
    let (said, error) = lead.tool(input);
    assert!(!error, "{said}");
    said
}

fn list(lead: &mut LeadBridge) -> String {
    op(lead, &json!({ "op": "decisions" }))
}

fn close_input(key: &str, room: &str, message: u64) -> Value {
    json!({ "op": "decision.close", "key": key, "message": format!("discord:{room}/{message}") })
}

/// An actual owner hand-off, never a synthetic row in the store.
fn owner_says(fake: &FakeDiscord, hub: &TestHub, room: &str, text: &str) -> u64 {
    let id = fresh_id(1);
    fake.say(FakeDiscord::message(room, id, OWNER, text));
    handed(hub, room, id);
    id
}

fn handed(hub: &TestHub, room: &str, id: u64) {
    // The relay's seen reaction is independent of, and can precede, this durable hand-off.
    let db = rusqlite::Connection::open_with_flags(
        hub.state().join("cataly.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let id = id.to_string();
    hub.until(WAIT, || {
        let recorded: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM handoffs WHERE relay = 'discord' AND room = ?1 \
                 AND message = ?2 AND state IN ('handed', 'delivered'))",
                [room, id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        recorded.then_some(())
    });
}

fn resolve(
    fake: &FakeDiscord,
    hub: &TestHub,
    lead: &mut LeadBridge,
    key: &str,
    text: &str,
) -> String {
    let id = owner_says(fake, hub, CH, text);
    op(lead, &close_input(key, CH, id))
}

/// The bot's messages in `room`, oldest first: (ID, content).
fn shown(fake: &FakeDiscord, room: &str) -> Vec<(String, String)> {
    fake.bot_messages(room)
        .iter()
        .map(|m| {
            (
                m["id"].as_str().unwrap().to_string(),
                m["content"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn only_post(fake: &FakeDiscord, room: &str) -> (String, String) {
    let posts = shown(fake, room);
    assert_eq!(posts.len(), 1, "{posts:?}");
    posts.into_iter().next().unwrap()
}

fn assert_no_message_deletes(fake: &FakeDiscord) {
    let mut deletes = fake.calls("DELETE", "/messages/");
    // Completing an owner message can delete its seen reaction. Only the DELETE that ends
    // at a message ID deletes the message itself.
    deletes.retain(|request| {
        request
            .path
            .rsplit_once("/messages/")
            .is_some_and(|(_, id)| id.parse::<u64>().is_ok())
    });
    assert_eq!(deletes.len(), 0, "message deletes: {deletes:?}");
}

fn link() -> String {
    format!("https://discord.com/channels/{GUILD}/{CH}/{ASKED}")
}

fn told(hub: &TestHub) -> Vec<Value> {
    hub.events()
        .into_iter()
        .filter(|e| e["kind"] == "decision.replied")
        .collect()
}

/// Without `[decisions]` nothing is posted and the ops refuse with how to turn it on.
#[test]
fn without_the_board_nothing_changes() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, None);
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    let (said, error) = open(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    assert!(
        error && said.contains("[decisions] destination") && said.contains("nothing was kept"),
        "{said}"
    );
    let listed = list(&mut lead);
    assert!(
        listed.contains("board is off") && listed.contains("no open decisions"),
        "{listed}"
    );
    let (said, error) = lead.tool(&json!({ "op": "decision.close", "key": "db" }));
    assert!(error && said.contains("no open decision db"), "{said}");
    assert_eq!(fake.creates().len(), 0);
    assert_no_message_deletes(&fake);
    assert_eq!(told(&hub), Vec::<Value>::new());
    assert!(hub.stop().success());
}

#[test]
fn only_an_existing_source_and_watched_reply_route_open_a_decision() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, Some(BOARD));
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    let mut args = json!({
        "op": "decision.open",
        "key": "db",
        "title": "Pick a database",
        "text": "SQLite or Postgres",
        "message": format!("discord:{BOARD}/{ASKED}"),
    });
    // Exact ID exists in CH, but not the cited room.
    let (said, error) = lead.tool(&args);
    assert!(
        error && said.contains("message:") && said.contains("nothing was kept"),
        "{said}"
    );
    assert_eq!(list(&mut lead), "no open decisions");
    args["message"] = json!(format!("discord:{CH}/{ASKED}"));
    for room in [BOARD, BOARD_THREAD] {
        // Both are readable by the bot, but neither can deliver the owner's reply to intake.
        args["room"] = json!(format!("discord:{room}"));
        let (said, error) = lead.tool(&args);
        assert!(
            error && said.contains("reply route") && said.contains("nothing was kept"),
            "{said}"
        );
        assert_eq!(shown(&fake, BOARD), Vec::new());
    }
    open_ok(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    assert_eq!(shown(&fake, BOARD).len(), 1);
    // Missing evidence during an update must not replace the previous question or its route.
    let before = shown(&fake, BOARD);
    fake.remove(CH, ASKED);
    let (said, error) = open(&mut lead, "db", "Changed decision", "Different choice");
    assert!(error && said.contains("could not be read"), "{said}");
    assert_eq!(shown(&fake, BOARD), before);
    assert!(list(&mut lead).contains("- db: Pick a database"));
    assert!(hub.stop().success());
}

#[test]
fn only_a_new_original_owner_reply_on_the_selected_route_can_resolve() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, Some(BOARD));
    fake.thread(ASKED, CH);
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    let earlier = owner_says(&fake, &hub, ASKED, "Use Postgres for the previous service.");
    op(
        &mut lead,
        &json!({
            "op": "decision.open", "key": "db", "title": "Pick a database",
            "text": "SQLite or Postgres",
            "message": format!("discord:{CH}/{ASKED}"), "room": format!("discord:{ASKED}"),
        }),
    );
    let off_route = owner_says(&fake, &hub, CH, "Use Postgres for this service.");
    let other = fresh_id(2);
    fake.say(FakeDiscord::message(ASKED, other, OTHER, "Use Postgres."));
    let edited = fresh_id(3);
    let mut raw = FakeDiscord::message(ASKED, edited, OWNER, "Use Postgres.");
    raw["edited_timestamp"] = json!("2026-12-11T12:02:00Z");
    fake.say(raw);
    let not_admitted = fresh_id(4);
    fake.put(FakeDiscord::message(
        ASKED,
        not_admitted,
        OWNER,
        "Use Postgres.",
    ));
    for (args, why) in [
        (json!({ "op": "decision.close", "key": "db" }), "message"),
        (close_input("db", ASKED, earlier), "latest ask"),
        (close_input("db", CH, off_route), "reply route"),
        (close_input("db", ASKED, other), "not an original"),
        (close_input("db", ASKED, edited), "not an original"),
        (
            close_input("db", ASKED, not_admitted),
            "no matching owner hand-off",
        ),
        (close_input("db", ASKED, fresh_id(5)), "could not be read"),
    ] {
        let (said, error) = lead.tool(&args);
        assert!(error && said.contains(why), "{args}: {said}");
    }
    assert_eq!(shown(&fake, BOARD).len(), 1);
    assert!(
        fake.calls("DELETE", &format!("/channels/{BOARD}/messages"))
            .is_empty()
    );
    let choice = fresh_id(6);
    let mut reply = FakeDiscord::message(ASKED, choice, OWNER, "Use SQLite for this service.");
    reply["type"] = json!(19);
    reply["message_reference"] =
        json!({ "type": 0, "channel_id": ASKED, "message_id": earlier.to_string() });
    fake.say(reply);
    handed(&hub, ASKED, choice);
    let said = op(&mut lead, &close_input("db", ASKED, choice));
    assert!(
        said.contains(&format!("closed on discord:{ASKED}/{choice}")),
        "{said}"
    );
    assert_eq!(shown(&fake, BOARD), Vec::new());
    assert!(hub.stop().success());
}

/// One message per decision: opened, edited under the same key, kept across a restart, deleted on
/// close; a message deleted by hand is posted again at the next change and closes without error.
#[test]
fn each_decision_is_one_message_kept_across_restarts() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, Some(BOARD));
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    let said = open_ok(
        &mut lead,
        "db",
        "Pick a database",
        "SQLite or Postgres\nfor one host",
    );
    assert!(said.contains("decision db opened"), "{said}");
    let (db, body) = only_post(&fake, BOARD);
    let head = format!(
        "⏳ **Pick a database**\nSQLite or Postgres\nfor one host\n→ {}\n-# db · <t:",
        link()
    );
    assert!(
        body.starts_with(&head) && body.contains(":R>부터 대기 · ref:"),
        "{body}"
    );
    let create = &fake.calls("POST", &format!("/channels/{BOARD}/messages"))[0];
    assert_eq!(create.body["allowed_mentions"]["parse"], json!([]));

    // `[outgoing]` applies; a refused change keeps the message as it was.
    let (said, error) = open(&mut lead, "db", "Pick a database", "TODO later");
    assert!(error && said.contains("placeholder word"), "{said}");
    assert_eq!(shown(&fake, BOARD)[0].1, body);

    // The same key edits the same message; another key is another message.
    let said = open_ok(
        &mut lead,
        "db",
        "Pick a database now",
        "Postgres, @everyone agrees",
    );
    assert!(said.contains("decision db updated"), "{said}");
    let posts = shown(&fake, BOARD);
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0].0, db);
    assert!(
        posts[0]
            .1
            .starts_with("⏳ **Pick a database now**\nPostgres, @everyone agrees\n"),
        "{posts:?}"
    );
    assert_eq!(fake.calls("PATCH", &format!("/messages/{db}")).len(), 1);
    open_ok(&mut lead, "name", "Name the service", "Two candidates");
    let posts = shown(&fake, BOARD);
    assert_eq!(posts.len(), 2, "{posts:?}");
    let name = posts[1].0.clone();

    // Kept across a restart.
    drop(lead);
    assert!(hub.stop().success());
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    let listed = list(&mut lead);
    let lines: Vec<&str> = listed.lines().collect();
    assert_eq!(lines.len(), 2, "{listed}");
    assert!(
        lines[0].starts_with("- db: Pick a database now (open since ")
            && lines[1].starts_with("- name: Name the service"),
        "{listed}"
    );
    assert!(
        listed.contains(&format!("links discord:{CH}/{ASKED}")),
        "{listed}"
    );

    // Closing deletes its message.
    let said = resolve(
        &fake,
        &hub,
        &mut lead,
        "db",
        "Use Postgres for the database.",
    );
    assert!(said.contains("decision db closed"), "{said}");
    assert_eq!(
        fake.calls("DELETE", &format!("/channels/{BOARD}/messages/{db}"))
            .len(),
        1
    );
    let posts = shown(&fake, BOARD);
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0].0, name);
    let (said, error) = lead.tool(&json!({ "op": "decision.close", "key": "db" }));
    assert!(error && said.contains("no open decision db"), "{said}");

    // Deleted by hand: posted again at its next change.
    fake.remove(BOARD, &name);
    open_ok(
        &mut lead,
        "name",
        "Name the service",
        "Three candidates now",
    );
    let posts = shown(&fake, BOARD);
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_ne!(posts[0].0, name, "a new message");
    assert!(posts[0].1.contains("Three candidates now"), "{posts:?}");

    // Deleted by hand, then closed: forgotten without an error.
    fake.remove(BOARD, &posts[0].0);
    let said = resolve(&fake, &hub, &mut lead, "name", "Name the service Pearl.");
    assert!(said.contains("decision name closed"), "{said}");
    assert_eq!(list(&mut lead), "no open decisions");
    assert_eq!(shown(&fake, BOARD), Vec::new());
    assert!(hub.stop().success());
}

/// A create whose outcome is unknown stays in doubt until the room's history is read, and is then
/// found there: the decision ends up with one message, edited, never a second one.
#[test]
fn a_post_in_doubt_is_found_again_not_posted_twice() {
    recover_unconfirmed_post(&[500, 500, 500, 500]);
}

#[test]
fn a_success_without_a_message_receipt_requires_reconciliation_before_another_create() {
    // The server stored the message but returned a 200 body with no channel or message ID.
    recover_unconfirmed_post(&[200]);
}

fn recover_unconfirmed_post(statuses: &[u16]) {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, Some(BOARD));
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    fake.script_in(BOARD, statuses);
    let history = fake.hold_history(BOARD);
    let (said, error) = open(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    assert!(error && said.contains("may have been posted"), "{said}");
    let listed = list(&mut lead);
    assert!(listed.contains("in doubt"), "{listed}");
    let posts = shown(&fake, BOARD);
    assert_eq!(posts.len(), 1, "{posts:?}");
    drop(history);
    hub.until(WAIT, || {
        let listed = list(&mut lead);
        (!listed.contains("in doubt") && !listed.contains("not ")).then_some(())
    });
    assert_eq!(shown(&fake, BOARD).len(), 1, "{:?}", shown(&fake, BOARD));
    assert_eq!(
        fake.calls("POST", &format!("/channels/{BOARD}/messages"))
            .len(),
        statuses.len()
    );
    assert_eq!(
        fake.calls("PATCH", &format!("/messages/{}", posts[0].0))
            .len(),
        1,
        "the message found is the one kept"
    );
    let said = resolve(&fake, &hub, &mut lead, "db", "Use SQLite for the database.");
    assert!(said.contains("closed"), "{said}");
    assert_eq!(shown(&fake, BOARD), Vec::new());
    assert!(hub.stop().success());
}

#[test]
fn a_same_bot_post_with_the_public_key_is_not_adopted_for_a_failed_create() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, Some(BOARD));
    let collision = "800000000000000701";
    let unrelated = "An unrelated reply quoting the board's footer.\n-# db · <t:100:R>부터 대기";
    fake.put(FakeDiscord::message(
        BOARD,
        collision.parse().unwrap(),
        BOT,
        unrelated,
    ));
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    fake.script_in(BOARD, &[502, 502, 502, 502]);
    let (said, error) = open(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    assert!(error && said.contains("may have been posted"), "{said}");
    hub.until(WAIT, || (shown(&fake, BOARD).len() == 2).then_some(()));
    let posts = shown(&fake, BOARD);
    assert_eq!(posts[0], (collision.into(), unrelated.into()));
    let said = resolve(&fake, &hub, &mut lead, "db", "Use SQLite for this service.");
    assert!(said.contains("closed"), "{said}");
    assert_eq!(
        shown(&fake, BOARD),
        vec![(collision.into(), unrelated.into())]
    );
    assert!(
        fake.calls("PATCH", &format!("/messages/{collision}"))
            .is_empty()
    );
    assert!(hub.stop().success());
}

/// A history the bot may not read leaves a post in doubt as it is: Discord answers an empty page
/// without Read Message History, which is never taken for absence, so nothing is posted again;
/// closing it forgets it, telling that its message could not be reached.
#[test]
fn an_unreadable_history_never_counts_as_absence() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, Some(BOARD));
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    // The create never lands, but its outcome is unknown; the history reads empty and the
    // permission check refuses.
    fake.script_in(BOARD, &[502, 502, 502, 502]);
    fake.fail_reads(&format!("/channels/{BOARD}/threads/archived/public"), 403);
    let (said, error) = open(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    assert!(error && said.contains("may have been posted"), "{said}");
    let creates = fake
        .calls("POST", &format!("/channels/{BOARD}/messages"))
        .len();
    let listed = hub.until(WAIT, || {
        let listed = list(&mut lead);
        listed.contains("last try: HTTP 403").then_some(listed)
    });
    assert!(listed.contains("in doubt"), "{listed}");
    let read = fake.calls("GET", &format!("/channels/{BOARD}/messages"));
    assert!(!read.is_empty(), "the history was read");
    assert_eq!(
        fake.calls("POST", &format!("/channels/{BOARD}/messages"))
            .len(),
        creates,
        "nothing posted again"
    );
    let said = resolve(&fake, &hub, &mut lead, "db", "Use SQLite for the database.");
    assert!(
        said.contains("decision db closed") && said.contains("could not be reached"),
        "{said}"
    );
    assert_no_message_deletes(&fake);
    assert_eq!(list(&mut lead), "no open decisions");
    assert!(hub.stop().success());
}

/// The owner writing where a decision was asked marks its message and tells Cataly once, naming the
/// room he wrote in; it stays open until Cataly closes it, and opening it again watches again.
#[test]
fn the_owner_writing_where_it_was_asked_marks_it_and_tells_cataly() {
    let fake = FakeDiscord::start();
    // The thread started from the linked message takes its ID.
    fake.thread(ASKED, CH);
    let mut hub = board_hub(&fake, Some(BOARD));
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    open_ok(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    assert!(!shown(&fake, BOARD)[0].1.contains('💬'));
    let chatter = fresh_id(1);
    fake.say(FakeDiscord::message(
        ASKED,
        chatter,
        OWNER,
        "I'll have time to consider it later today.",
    ));
    let marked = hub.until(WAIT, || {
        shown(&fake, BOARD)
            .first()
            .filter(|(_, body)| body.contains("\n💬 질문한 곳에 새 글 <t:"))
            .cloned()
    });
    assert!(marked.1.contains("부터 대기 · ref:"), "{marked:?}");
    let events = told(&hub);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["urgent"], false);
    let text = events[0]["text"].as_str().unwrap();
    assert!(
        text.contains(&format!("the owner wrote in discord:{ASKED} "))
            && text.contains("decision db (Pick a database)")
            && text.contains(&format!("discord:{ASKED}/{chatter}"))
            && text.contains("activity hint")
            && text.contains("decision.close"),
        "{text}"
    );
    let listed = list(&mut lead);
    assert!(
        listed.contains("the owner wrote there at")
            && listed.contains(&format!("discord:{ASKED}/{chatter}, a hint only")),
        "{listed}"
    );
    let (said, error) = lead.tool(&json!({ "op": "decision.close", "key": "db" }));
    assert!(error && said.contains("message"), "{said}");
    assert!(
        list(&mut lead).contains("- db:"),
        "chatter did not resolve it"
    );

    // Opened again: asked again, so the mark goes until he writes again, here in the room.
    open_ok(
        &mut lead,
        "db",
        "Pick a database",
        "Still SQLite or Postgres",
    );
    assert!(
        !shown(&fake, BOARD)[0].1.contains('💬'),
        "{:?}",
        shown(&fake, BOARD)
    );
    let choice = fresh_id(2);
    fake.say(FakeDiscord::message(CH, choice, OWNER, "Use Postgres."));
    handed(&hub, CH, choice);
    let events = hub.until(WAIT, || {
        let events = told(&hub);
        (events.len() == 2).then_some(events)
    });
    let text = events[1]["text"].as_str().unwrap();
    assert!(
        text.contains(&format!("the owner wrote in discord:{CH} ")),
        "{text}"
    );
    hub.until(WAIT, || {
        shown(&fake, BOARD)[0].1.contains('💬').then_some(())
    });
    let said = op(&mut lead, &close_input("db", CH, choice));
    assert!(
        said.contains(&format!("closed on discord:{CH}/{choice}")),
        "{said}"
    );
    assert_eq!(shown(&fake, BOARD), Vec::new());
    assert!(hub.stop().success());
}

/// A board in a thread Discord archived is opened again to edit its message; a board moved to
/// another room takes its messages along; a board turned off leaves its decisions as they are.
#[test]
fn the_board_follows_its_room_and_rests_while_off() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, Some(BOARD_THREAD));
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    open_ok(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    let posts = shown(&fake, BOARD_THREAD);
    assert_eq!(posts.len(), 1, "{posts:?}");
    let first = posts[0].0.clone();

    fake.archive(BOARD_THREAD);
    open_ok(
        &mut lead,
        "db",
        "Pick a database",
        "Postgres for several hosts",
    );
    let thread = format!("/channels/{BOARD_THREAD}");
    let reopened: Vec<_> = fake
        .calls("PATCH", &thread)
        .into_iter()
        .filter(|c| c.path == thread)
        .collect();
    assert_eq!(reopened.len(), 1, "{reopened:?}");
    assert_eq!(reopened[0].body["archived"], false);
    let posts = shown(&fake, BOARD_THREAD);
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0].0, first);
    assert!(
        posts[0].1.contains("Postgres for several hosts"),
        "{posts:?}"
    );

    // A previous room the bot may not reach holds the move: its message is not left behind.
    fake.deny(BOARD_THREAD, 50_001);
    reload(&hub, Some(BOARD));
    let (said, error) = open(&mut lead, "db", "Pick a database", "Postgres, decided soon");
    assert!(
        error && said.contains("board's previous room") && said.contains("kept"),
        "{said}"
    );
    assert_eq!(shown(&fake, BOARD), Vec::new());
    assert_eq!(shown(&fake, BOARD_THREAD).len(), 1);
    fake.deny(BOARD_THREAD, 0);
    open_ok(&mut lead, "db", "Pick a database", "Postgres, decided soon");
    assert_eq!(shown(&fake, BOARD_THREAD), Vec::new());
    let posts = shown(&fake, BOARD);
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(posts[0].1.contains("Postgres, decided soon"), "{posts:?}");

    reload(&hub, None);
    let (said, error) = lead.tool(&json!({ "op": "decision.close", "key": "db" }));
    assert!(
        error && said.contains("board is off") && said.contains("left as they are"),
        "{said}"
    );
    let listed = list(&mut lead);
    assert!(
        listed.contains("board is off") && listed.contains("- db: Pick a database"),
        "{listed}"
    );
    assert_eq!(shown(&fake, BOARD).len(), 1);
    assert_eq!(
        fake.calls("DELETE", &format!("/channels/{BOARD}/")).len(),
        0
    );
    assert!(hub.stop().success());
}

/// A board moved away and back within Discord's nonce window posts a new message in the first
/// room again, not one Discord answers with the message deleted there by the first move.
#[test]
fn a_board_moved_away_and_back_shows_the_decision_again() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, Some(BOARD));
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    open_ok(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    let first = shown(&fake, BOARD);
    assert_eq!(first.len(), 1, "{first:?}");
    reload(&hub, Some(BOARD_THREAD));
    open_ok(&mut lead, "db", "Pick a database", "In the thread now");
    assert_eq!(shown(&fake, BOARD), Vec::new());
    assert_eq!(shown(&fake, BOARD_THREAD).len(), 1);
    reload(&hub, Some(BOARD));
    open_ok(&mut lead, "db", "Pick a database", "Back in the channel");
    assert_eq!(shown(&fake, BOARD_THREAD), Vec::new());
    let back = shown(&fake, BOARD);
    assert_eq!(back.len(), 1, "{back:?}");
    assert_ne!(back[0].0, first[0].0, "a new message, not the deleted one");
    assert!(back[0].1.contains("Back in the channel"), "{back:?}");
    // The message the board records is the one shown: closing deletes it.
    let said = resolve(&fake, &hub, &mut lead, "db", "Use SQLite for the database.");
    assert!(said.contains("closed"), "{said}");
    assert_eq!(shown(&fake, BOARD), Vec::new());
    assert!(hub.stop().success());
}

/// A create in doubt sent by one bot account is held, not posted again, once the token names
/// another bot: the new account cannot see whether the first one's post is there. Closing it
/// forgets it and says the post may be left.
#[test]
fn a_post_in_doubt_is_held_after_the_bot_account_changes() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, Some(BOARD));
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    // The create lands but its outcome is unknown; reading the history is refused, so the pass
    // that looks for it fails and waits a minute: none resolves it before the account changes.
    let history = format!("/channels/{BOARD}/messages");
    fake.fail_reads(&history, 403);
    fake.script_in(BOARD, &[500, 500, 500, 500]);
    let (said, error) = open(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    assert!(error && said.contains("may have been posted"), "{said}");
    assert_eq!(shown(&fake, BOARD).len(), 1);
    hub.until(WAIT, || {
        list(&mut lead).contains("last try: HTTP 403").then_some(())
    });
    // Another bot's token; the history reads again.
    fake.set_bot("500000000000000099");
    std::fs::write(hub.root.join("token"), "other-bot-token").unwrap();
    fake.allow_reads(&history);
    let creates = fake.calls("POST", &history).len();
    let (said, error) = open(
        &mut lead,
        "db",
        "Pick a database",
        "Still SQLite or Postgres",
    );
    assert!(
        error && said.contains("another bot account") && said.contains("held"),
        "{said}"
    );
    assert_eq!(
        fake.calls("POST", &history).len(),
        creates,
        "not posted again"
    );
    let listed = list(&mut lead);
    assert!(listed.contains("in doubt"), "{listed}");
    let said = resolve(&fake, &hub, &mut lead, "db", "Use SQLite for the database.");
    assert!(
        said.contains("decision db closed") && said.contains("could not be reached"),
        "{said}"
    );
    assert_no_message_deletes(&fake);
    assert_eq!(fake.calls("POST", &history).len(), creates);
    assert!(hub.stop().success());
}
