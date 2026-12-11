//! The decisions board (`[decisions]`): one message per open decision in its Discord room, kept by
//! Cataly's tool and the store, never closed by the hub.

use serde_json::{Value, json};

use super::support::discord::{BOT, GUILD};
use super::{CH, FakeDiscord, LeadBridge, OWNER, TestHub, WAIT, ready, relay_hub, wait_handed};

const BOARD: &str = "600000000000000077";
const ASKED: &str = "800000000000000501";

fn board_hub(fake: &FakeDiscord, on: bool) -> TestHub {
    fake.channel(BOARD, 0, None);
    fake.strict_edits(BOARD);
    let extra = if on {
        format!(
            "[destinations.decisions]\nkind = \"discord\"\nchannel = \"{BOARD}\"\n\
             [decisions]\ndestination = \"decisions\"\n"
        )
    } else {
        String::new()
    };
    relay_hub(fake, &[], &extra)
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

fn op(lead: &mut LeadBridge, input: &Value) -> String {
    let (said, error) = lead.tool(input);
    assert!(!error, "{said}");
    said
}

/// The board's messages by the bot, oldest first: (ID, content).
fn shown(fake: &FakeDiscord) -> Vec<(String, String)> {
    fake.bot_messages(BOARD)
        .iter()
        .map(|m| {
            (
                m["id"].as_str().unwrap().to_string(),
                m["content"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn link() -> String {
    format!("https://discord.com/channels/{GUILD}/{CH}/{ASKED}")
}

/// Without `[decisions]` nothing is posted and the ops refuse with how to turn it on.
#[test]
fn without_the_board_nothing_changes() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, false);
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    let (said, error) = open(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    assert!(error && said.contains("[decisions] destination"), "{said}");
    let listed = op(&mut lead, &json!({ "op": "decisions" }));
    assert!(
        listed.contains("board is off") && listed.contains("no open decisions"),
        "{listed}"
    );
    let (said, error) = lead.tool(&json!({ "op": "decision.close", "key": "db" }));
    assert!(error && said.contains("no open decision db"), "{said}");
    assert!(fake.creates().is_empty(), "{:?}", fake.creates());
    assert!(fake.calls("DELETE", "/messages/").is_empty());
    assert!(hub.events().iter().all(|e| e["kind"] != "decision.replied"));
    assert!(hub.stop().success());
}

/// One message per decision: opened, edited under the same key, kept across a restart, deleted on
/// close; a message deleted by hand is posted again at the next change and closes without error.
#[test]
fn each_decision_is_one_message_kept_across_restarts() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, true);
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    let said = open_ok(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    assert!(said.contains("decision db opened"), "{said}");
    let posts = shown(&fake);
    assert_eq!(posts.len(), 1, "{posts:?}");
    let (db, body) = posts[0].clone();
    let head = format!(
        "⏳ **Pick a database**\nSQLite or Postgres\n→ {}\n-# db · <t:",
        link()
    );
    assert!(
        body.starts_with(&head) && body.ends_with(":R>부터 대기"),
        "{body}"
    );
    let create = &fake.calls("POST", &format!("/channels/{BOARD}/messages"))[0];
    assert_eq!(create.body["allowed_mentions"]["parse"], json!([]));

    // The same key edits the same message; another key is another message.
    let said = open_ok(
        &mut lead,
        "db",
        "Pick a database now",
        "Postgres, @everyone agrees",
    );
    assert!(said.contains("decision db updated"), "{said}");
    let posts = shown(&fake);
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
    let posts = shown(&fake);
    assert_eq!(posts.len(), 2, "{posts:?}");
    let name = posts[1].0.clone();

    // Kept across a restart.
    drop(lead);
    assert!(hub.stop().success());
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    let listed = op(&mut lead, &json!({ "op": "decisions" }));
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
    let said = op(&mut lead, &json!({ "op": "decision.close", "key": "db" }));
    assert!(said.contains("decision db closed"), "{said}");
    assert_eq!(
        fake.calls("DELETE", &format!("/channels/{BOARD}/messages/{db}"))
            .len(),
        1
    );
    let posts = shown(&fake);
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
    let posts = shown(&fake);
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_ne!(posts[0].0, name, "a new message");
    assert!(posts[0].1.contains("Three candidates now"), "{posts:?}");

    // Deleted by hand, then closed: forgotten without an error.
    fake.remove(BOARD, &posts[0].0);
    let said = op(&mut lead, &json!({ "op": "decision.close", "key": "name" }));
    assert!(said.contains("decision name closed"), "{said}");
    let listed = op(&mut lead, &json!({ "op": "decisions" }));
    assert_eq!(listed, "no open decisions");
    assert_eq!(shown(&fake), Vec::new());
    assert!(hub.stop().success());
}

fn open_ok(lead: &mut LeadBridge, key: &str, title: &str, summary: &str) -> String {
    let (said, error) = open(lead, key, title, summary);
    assert!(!error, "{said}");
    said
}

/// A create whose outcome is unknown is found in the room's history before any other create: the
/// decision ends up with one message.
#[test]
fn a_post_in_doubt_is_found_again_not_posted_twice() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, true);
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    // Every attempt of the create posts it and then fails: the hub cannot tell.
    fake.script_in(BOARD, &[500, 500, 500, 500]);
    let (said, error) = open(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    assert!(error && said.contains("may have been posted"), "{said}");
    let listed = op(&mut lead, &json!({ "op": "decisions" }));
    assert!(listed.contains("in doubt"), "{listed}");
    hub.until(WAIT, || {
        let listed = op(&mut lead, &json!({ "op": "decisions" }));
        (!listed.contains("in doubt") && !listed.contains("not posted")).then_some(())
    });
    let posts = shown(&fake);
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(posts[0].1.contains("-# db · "), "{posts:?}");
    let reads = fake.calls("GET", &format!("/channels/{BOARD}/messages"));
    assert!(!reads.is_empty(), "the history was read");
    let said = op(&mut lead, &json!({ "op": "decision.close", "key": "db" }));
    assert!(said.contains("closed"), "{said}");
    assert_eq!(shown(&fake), Vec::new());
    assert!(hub.stop().success());
}

/// The owner writing where a decision was asked marks its message and tells Cataly once; the
/// decision stays open until Cataly closes it, and opening it again watches again.
#[test]
fn the_owner_writing_where_it_was_asked_marks_it_and_tells_cataly() {
    let fake = FakeDiscord::start();
    let mut hub = board_hub(&fake, true);
    hub.start();
    ready(&hub);
    let (mut lead, _) = LeadBridge::connect(&hub);
    open_ok(&mut lead, "db", "Pick a database", "SQLite or Postgres");
    assert!(!shown(&fake)[0].1.contains('💬'));
    fake.say(FakeDiscord::message(
        CH,
        800_000_000_000_000_502,
        OWNER,
        "Postgres, please",
    ));
    wait_handed(&hub, "800000000000000502");
    let marked = hub.until(WAIT, || {
        let posts = shown(&fake);
        posts
            .first()
            .filter(|(_, body)| body.contains("\n💬 질문한 곳에 새 글 <t:"))
            .cloned()
    });
    assert!(marked.1.ends_with("부터 대기"), "{marked:?}");
    let told: Vec<Value> = hub
        .events()
        .into_iter()
        .filter(|e| e["kind"] == "decision.replied")
        .collect();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["urgent"], false);
    let text = told[0]["text"].as_str().unwrap();
    assert!(
        text.contains(&format!("the owner wrote in discord:{CH}"))
            && text.contains("decision db (Pick a database)")
            && text.contains("decision.close"),
        "{text}"
    );
    let listed = op(&mut lead, &json!({ "op": "decisions" }));
    assert!(listed.contains("the owner wrote there at"), "{listed}");
    // Opened again: asked again, so the mark goes until he writes again.
    open_ok(
        &mut lead,
        "db",
        "Pick a database",
        "Still SQLite or Postgres",
    );
    assert!(!shown(&fake)[0].1.contains('💬'), "{:?}", shown(&fake));
    assert_eq!(fake.bot_messages(BOARD)[0]["author"]["id"], BOT);
    assert!(hub.stop().success());
}
