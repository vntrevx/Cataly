//! The owner's Bot Hub bots (DESIGN 5.4) through the real hub, the fake Discord and a fake Bot Hub
//! (`tests/support/bothub.rs`): their channels and threads, who speaks there, what the thread says
//! while a bot has not answered, and what calls the owner in.

use super::*;
use std::collections::BTreeMap;
use support::bothub::FakeBothub;

struct Bots {
    fake: FakeDiscord,
    bothub: FakeBothub,
    hub: TestHub,
    lead: LeadBridge,
}

impl Bots {
    /// A hub registered with the fake Bot Hub, once both connected bots have their channel.
    fn start() -> Self {
        let bots = Self::with_home(0, None);
        bots.fake
            .wait(WAIT, |f| (rooms(f)?.1.len() == 2).then_some(()));
        bots
    }

    /// The same with this type and parent of the home channel.
    fn with_home(kind: u64, parent: Option<&str>) -> Self {
        let fake = FakeDiscord::start();
        let bothub = FakeBothub::start();
        let mut hub = relay_hub(&fake, &[], "");
        fake.channel(CH, kind, parent);
        let config = std::fs::read_to_string(hub.config_path()).unwrap();
        let config = config.replace("[lead]", "[cataly]");
        hub.write_config(&format!("{config}{}", bothub.config(&hub)));
        hub.start();
        ready(&hub);
        let (lead, _) = LeadBridge::connect(&hub);
        Self {
            fake,
            bothub,
            hub,
            lead,
        }
    }

    /// Restarts the hub, with `meanwhile` done to its store.
    fn restart(&mut self, meanwhile: impl FnOnce(&rusqlite::Connection)) {
        assert!(self.hub.stop().success());
        meanwhile(&rusqlite::Connection::open(self.hub.state().join("cataly.db")).unwrap());
        self.hub.start();
        ready(&self.hub);
        self.lead = LeadBridge::connect(&self.hub).0;
    }

    fn tool(&mut self, op: &Value) -> Value {
        let (text, refused) = self.lead.tool(op);
        assert!(!refused, "{op}: {text}");
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }

    /// Opens a task with `bot`; its thread.
    fn open(&mut self, key: &str, bot: &str, request: &str) -> String {
        let opened = self.tool(&json!({
            "op": "work.open", "bots": [bot], "key": key, "title": key, "request": request,
        }));
        let thread = opened["thread"].as_str().unwrap();
        thread.strip_prefix("discord:").unwrap().to_string()
    }

    fn send(&mut self, key: &str, text: &str) {
        self.tool(&json!({ "op": "work.send", "key": key, "text": text }));
    }

    /// The first message of the thread with these words.
    fn said(&self, thread: &str, words: &str) -> Value {
        self.fake.wait(WAIT, |f| {
            let mut all = f.messages_in(thread).into_iter();
            all.find(|m| words_of(m).contains(words))
        })
    }

    /// How many messages of the thread have these words.
    fn count(&self, thread: &str, words: &str) -> usize {
        let all = self.fake.messages_in(thread);
        all.iter().filter(|m| words_of(m).contains(words)).count()
    }

    /// The task once none of its requests is under way.
    fn settled(&self, key: &str) -> Value {
        self.hub.until(WAIT, || {
            let task = self.hub.json(&["status", "work", key, "--json"])[0].clone();
            (task["waiting"] == 0).then_some(task)
        })
    }

    /// Waits until Bot Hub has the first request of the task and the hub has stored so.
    fn asked(&self, key: &str) {
        let db = rusqlite::Connection::open(self.hub.state().join("cataly.db")).unwrap();
        self.hub.until(WAIT, || {
            db.query_row(
                "SELECT doc ->> '$.turns[0].stage.asked.job' FROM coord
                 WHERE kind = 'bot_task' AND id = ?1",
                [key],
                |row| row.get::<_, Option<String>>(0),
            )
            .unwrap()
        });
    }

    /// How often Cataly brought the owner into the thread (`PUT`) or took him out (`DELETE`).
    fn members(&self, method: &str, thread: &str) -> usize {
        let path = format!("/channels/{thread}/thread-members/{OWNER}");
        self.fake.calls(method, &path).len()
    }

    fn end(mut self) {
        assert!(self.hub.stop().success());
    }
}

/// The bots' category and its channels by name, once there is one.
fn rooms(fake: &FakeDiscord) -> Option<(String, BTreeMap<String, String>)> {
    let categories = fake.channels(4, None);
    assert!(categories.len() <= 1, "{categories:?}");
    let category = categories.into_values().next()?;
    let channels = fake.channels(0, Some(&category));
    Some((category, channels))
}

fn words_of(message: &Value) -> &str {
    message["content"].as_str().unwrap()
}

/// Whether the bot itself said it: through a webhook, with a name and a picture of its own.
fn spoke(message: &Value, name: &str) -> bool {
    let author = &message["author"];
    let picture = author["avatar"].as_str().unwrap_or_default();
    message["webhook_id"].is_string() && author["username"] == name && picture.contains("/avatars/")
}

/// Moves the time a request went to Bot Hub back.
fn asked_earlier(db: &rusqlite::Connection, ms: i64) {
    let changed = db.execute(
        "UPDATE coord SET doc = json_set(doc, '$.turns[0].stage.asked.at_ms',
           json_extract(doc, '$.turns[0].stage.asked.at_ms') - ?1)
         WHERE kind = 'bot_task' AND doc ->> '$.turns[0].stage.asked.at_ms' IS NOT NULL",
        [ms],
    );
    assert_eq!(changed.unwrap(), 1);
}

#[test]
fn a_bot_answers_under_its_own_name() {
    let mut bots = Bots::start();
    let thread = bots.open("talk", "modu", "FIRST");
    let (request, answer) = (bots.said(&thread, "FIRST"), bots.said(&thread, "답: FIRST"));
    assert_eq!(request["author"]["id"], BOT, "Cataly asks: {request}");
    assert!(words_of(&request).starts_with("**Modu에게**"), "{request}");
    assert!(spoke(&answer, "Modu"), "{answer}");
    let request = request["id"].as_str().unwrap();
    bots.fake.wait(WAIT, |f| {
        (reactions(f, request) == ["PUT ⏳", "PUT ✅", "DELETE ⏳"]).then_some(())
    });

    // A long answer goes on in further messages, a longer one is a file after its start.
    let whole =
        |text: &str, times: usize| json!({ "state": "completed", "output": text.repeat(times) });
    bots.bothub.goes("LONG", whole("가나 ", 900));
    bots.send("talk", "LONG");
    bots.settled("talk");
    assert_eq!(bots.count(&thread, "가나"), 2);
    bots.bothub.goes("FILE", whole("다라 ", 2_200));
    bots.send("talk", "FILE");
    bots.settled("talk");
    let all = bots.fake.messages_in(&thread);
    let (long, file) = (
        all.iter().filter(|m| words_of(m).contains("가나")),
        all.iter()
            .filter(|m| m["attachments"][0]["filename"] == "answer.md"),
    );
    assert_eq!(file.clone().count(), 1);
    assert!(long.chain(file).all(|m| spoke(m, "Modu")), "{all:?}");
    bots.end();
}

#[test]
fn an_answer_shows_once_whatever_happens_to_the_webhook() {
    let mut bots = Bots::start();
    let thread = bots.open("talk", "modu", "FIRST");
    bots.settled("talk");
    // Discord has the message, but Cataly never hears so and tries again.
    bots.fake.lose_webhook_answer();
    bots.send("talk", "LOST");
    bots.settled("talk");
    assert_eq!(bots.count(&thread, "답: LOST"), 1);
    // The same words to a later request are a new answer.
    bots.send("talk", "FIRST");
    bots.settled("talk");
    assert_eq!(bots.count(&thread, "답: FIRST"), 2);

    bots.fake.delete_webhooks(false);
    bots.send("talk", "AGAIN");
    assert!(spoke(&bots.said(&thread, "답: AGAIN"), "Modu"));
    // Without Manage Webhooks Cataly posts it and names the bot.
    bots.fake.delete_webhooks(true);
    bots.send("talk", "PLAIN");
    let plain = bots.said(&thread, "답: PLAIN");
    assert_eq!(plain["author"]["id"], BOT, "{plain}");
    assert!(words_of(&plain).starts_with("**Modu**\n"), "{plain}");
    bots.settled("talk");
    assert_eq!(bots.count(&thread, "답: AGAIN"), 1);
    assert_eq!(bots.count(&thread, "답: PLAIN"), 1);
    bots.end();
}

#[test]
fn only_a_bot_that_cannot_go_on_calls_the_owner() {
    let mut bots = Bots::start();
    // One account is out of quota: the request goes to the bot's next one as a new job.
    let used_up = json!({ "state": "quota_exhausted", "error": "modu_limit" });
    bots.bothub.goes("QUOTA", used_up);
    let thread = bots.open("talk", "modu", "QUOTA");
    assert!(spoke(&bots.said(&thread, "답: QUOTA"), "Modu"));
    let keys = bots.bothub.asked("QUOTA");
    assert!(keys.len() == 2 && keys[0] != keys[1], "{keys:?}");

    // One that may have arrived is not sent again; the bot itself still takes requests.
    bots.bothub.goes("UNSURE", json!({ "state": "uncertain" }));
    bots.send("talk", "UNSURE");
    bots.said(&thread, "다시 부탁해도 됩니다");
    assert_eq!(bots.settled("talk")["owner_in_thread"], false);
    assert_eq!(bots.bothub.asked("UNSURE").len(), 1);
    assert_eq!(bots.members("PUT", &thread), 0);

    // No account is left: only the owner can lift that. He is let go once the bot answers again.
    bots.bothub.refuse("HELD", "accounts_paused");
    bots.send("talk", "HELD");
    bots.said(&thread, "resume modu --account");
    assert_eq!(bots.settled("talk")["owner_in_thread"], true);
    assert_eq!(bots.members("PUT", &thread), 1);
    bots.send("talk", "BACK");
    bots.said(&thread, "답: BACK");
    bots.fake.wait(WAIT, |_| {
        (bots.members("DELETE", &thread) > 0).then_some(())
    });
    assert_eq!(bots.settled("talk")["owner_in_thread"], false);
    bots.end();
}

#[test]
fn a_waiting_request_says_why_once() {
    let mut bots = Bots::start();
    // Nothing tells whether the bot's app is there, so its silence is told after a while.
    bots.bothub
        .goes("SLOW", json!({ "state": "running", "sent_at": 1_000_000 }));
    let slow = bots.open("slow", "dots", "SLOW");
    let late = "10분 넘게 오지 않았습니다";
    bots.said(&slow, late);
    bots.bothub.finish("SLOW");
    assert!(spoke(&bots.said(&slow, "답: SLOW"), "Dots"));
    assert_eq!(bots.count(&slow, late), 1);
    assert_eq!(bots.members("PUT", &slow), 0);
    bots.settled("slow");

    // A bot on hold is for the owner to look at. The request goes on when the hold is lifted.
    bots.bothub.goes("HELD", json!({ "state": "queued" }));
    let held = bots.open("held", "modu", "HELD");
    bots.asked("held");
    bots.bothub.pause(Some("quota_exhausted"));
    bots.restart(|db| asked_earlier(db, 60_000));
    let notice = bots.said(&held, "`quota_exhausted`");
    assert_eq!(notice["author"]["id"], BOT, "{notice}");
    assert_eq!(bots.members("PUT", &held), 1);
    bots.bothub.pause(None);
    bots.bothub.finish("HELD");
    assert!(spoke(&bots.said(&held, "답: HELD"), "Modu"));
    bots.settled("held");
    assert_eq!(bots.count(&held, "`quota_exhausted`"), 1);
    bots.end();
}

#[test]
fn every_connected_bot_has_its_own_channel() {
    let mut bots = Bots::start();
    let (category, before) = rooms(&bots.fake).unwrap();
    let named = |f: &FakeDiscord, id: &str| f.channel_now(id).unwrap()["name"].clone();
    assert_eq!(named(&bots.fake, &category), "봇허브");
    assert!(before.keys().eq(["dots", "modu"]), "{before:?}");
    let (dots, modu) = (before["dots"].clone(), before["modu"].clone());

    // A channel he renames names its bot, unless another bot goes by that name. A name Cataly is
    // told keeps its spelling.
    bots.fake.rename_channel(&dots, "rem17");
    bots.fake.rename_channel(&modu, "dots");
    let called = |bots: &mut Bots, bot: &str| {
        let all = bots.tool(&json!({ "op": "work.bots" }));
        let mut all = all.as_array().unwrap().iter();
        all.find(|b| b["bot"] == bot).unwrap()["name"].clone()
    };
    assert_eq!(called(&mut bots, "dots"), "rem17");
    assert_eq!(called(&mut bots, "modu"), "Modu");
    bots.tool(&json!({ "op": "work.bots", "bots": ["rem17"], "name": "REM17" }));
    assert_eq!(called(&mut bots, "dots"), "REM17");
    assert_eq!(named(&bots.fake, &dots), "rem17");
    bots.tool(&json!({ "op": "work.bots", "bots": ["modu"], "name": "모두의 AI" }));
    assert_eq!(named(&bots.fake, &modu), "모두의-ai");

    // Each task is a thread of its own, however its bot is called. So is what he writes there.
    let one = bots.open("one", "모두의-ai", "ONE");
    let two = bots.open("two", "모두의 AI", "TWO");
    let own = now_id();
    bots.fake
        .say(FakeDiscord::message(&modu, own, OWNER, "THREE"));
    let own = own.to_string();
    for (thread, answer) in [(&one, "답: ONE"), (&two, "답: TWO"), (&own, "답: THREE")] {
        assert!(spoke(&bots.said(thread, answer), "모두의 AI"));
        let thread = bots.fake.channel_now(thread).unwrap();
        assert_eq!(thread["parent_id"], modu.as_str());
    }

    // A restart makes no channel again. One he deleted comes back with new work for its bot.
    bots.fake.delete_channel(&dots);
    let made = |f: &FakeDiscord| f.calls("POST", &format!("/guilds/{GUILD}/channels")).len();
    let first = made(&bots.fake);
    bots.restart(|_| {});
    bots.send("one", "AFTER");
    bots.said(&one, "답: AFTER");
    assert_eq!(made(&bots.fake), first);
    bots.open("back", "REM17", "BACK");
    let (same, after) = rooms(&bots.fake).unwrap();
    assert_eq!(same, category);
    assert!(after.keys().eq(["rem17", "모두의-ai"]), "{after:?}");
    assert_ne!(after["rem17"], dots);
    assert_eq!(after["모두의-ai"], modu);
    bots.settled("back");
    bots.end();
}

#[test]
fn a_request_stopped_while_it_is_posted_keeps_no_mark() {
    let mut bots = Bots::start();
    let thread = bots.open("talk", "modu", "FIRST");
    bots.settled("talk");
    let posted = bots.fake.hold_create(&thread);
    bots.send("talk", "NEXT");
    bots.send("talk", "SECOND");
    let next = bots.said(&thread, "NEXT")["id"]
        .as_str()
        .unwrap()
        .to_string();
    // The stop waits for the post, which Discord has but has not confirmed.
    std::thread::scope(|scope| {
        let Bots { lead, hub, .. } = &mut bots;
        let stop = scope.spawn(|| lead.tool(&json!({ "op": "work.stop", "key": "talk" })));
        hub.json(&["status", "work", "talk", "--json"]);
        posted.send(()).unwrap();
        let (text, refused) = stop.join().unwrap();
        assert!(!refused, "{text}");
    });
    bots.send("talk", "AFTER");
    bots.said(&thread, "답: AFTER");
    bots.settled("talk");
    let marks = reactions(&bots.fake, &next);
    assert_ne!(
        marks.last().map(String::as_str),
        Some("PUT ⏳"),
        "{marks:?}"
    );
    assert_eq!(bots.count(&thread, "답: NEXT"), 0);
    assert_eq!(bots.count(&thread, "SECOND"), 0);
    bots.end();
}

/// Cataly asks Bot Hub why a request waits. The task ends before Bot Hub answers.
#[test]
fn a_task_closed_during_the_look_at_its_bot_stays_quiet() {
    let mut bots = Bots::start();
    bots.bothub.goes("HELD", json!({ "state": "queued" }));
    let thread = bots.open("held", "modu", "HELD");
    bots.asked("held");
    bots.bothub.pause(Some("quota_exhausted"));
    let look = bots.bothub.hold("hub_status");
    bots.restart(|db| asked_earlier(db, 60_000));
    // One is for the channels, the other for this task.
    bots.hub
        .until(WAIT, || (bots.bothub.held() == 2).then_some(()));
    bots.tool(&json!({ "op": "work.close", "key": "held" }));
    drop(look);
    let other = bots.open("other", "modu", "OTHER");
    bots.said(&other, "답: OTHER");
    assert_eq!(bots.count(&thread, "-# "), 0);
    assert_eq!(bots.members("PUT", &thread), 0);
    bots.end();
}

/// The bots' channels show to whoever sees the home channel. A private thread shows to its members.
#[test]
fn a_private_thread_as_home_gives_the_bots_no_channels() {
    let mut bots = Bots::with_home(12, Some("600000000000000077"));
    let (why, refused) = bots.lead.tool(&json!({
        "op": "work.open", "bots": ["modu"], "key": "talk", "title": "talk", "request": "FIRST",
    }));
    assert!(refused && why.contains("private thread"), "{why}");
    assert!(rooms(&bots.fake).is_none());
    assert_eq!(bots.bothub.asked("FIRST").len(), 0);
    bots.end();
}
