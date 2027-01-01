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
        let bots = Self::with(|_| {});
        bots.fake
            .wait(WAIT, |f| (rooms(f)?.1.len() == 2).then_some(()));
        bots
    }

    /// The same with `before` done to Discord first, and no wait for the channels.
    fn with(before: impl FnOnce(&FakeDiscord)) -> Self {
        let fake = FakeDiscord::start();
        let bothub = FakeBothub::start();
        let mut hub = relay_hub(&fake, &[], "");
        before(&fake);
        let config = std::fs::read_to_string(hub.config_path()).unwrap();
        let config = config.replace("[lead]", "[cataly]\nstop_words = [\"중지\"]");
        hub.write_config(&format!(
            "{config}{}[outgoing]\nplaceholder_words = [\"lorem ipsum\"]\n",
            bothub.config(&hub)
        ));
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
        self.resume();
    }

    fn resume(&mut self) {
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

    /// Both operations cancel pending work. The lead has to cite the owner's request.
    fn ending(&mut self, op: &str, key: &str) -> Value {
        let mut input = json!({ "op": op, "key": key });
        let (text, refused) = self.lead.tool(&input);
        assert!(refused, "uncited {op}: {text}");
        let id = ask_tool_lead(&self.hub, &self.fake, now_id(), &format!("{op} {key}"));
        input["message"] = json!(format!("discord:{CH}/{id}"));
        input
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

    /// Let the restarted hub see the same wait through at least one whole poll. The fake keeps
    /// nonces forever, so count posts as well as the messages Discord actually shows.
    fn wait_said_once(&self, request: &str, thread: &str, notice: &str, lead: &str) {
        let looks = self.bothub.looks(request);
        self.hub.until(WAIT, || {
            (self.bothub.looks(request) >= looks + 2).then_some(())
        });
        let posts = self
            .fake
            .calls("POST", &format!("/channels/{thread}/messages"));
        let sent = posts.iter().filter(|p| words_of(&p.body).contains(notice));
        assert_eq!((sent.count(), self.heard(lead)), (1, 1));
        assert_eq!(self.count(thread, notice), 1);
        assert_eq!(self.bothub.asked(request).len(), 1);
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

    /// How many events told Cataly these words.
    fn heard(&self, words: &str) -> i64 {
        let db = rusqlite::Connection::open(self.hub.state().join("cataly.db")).unwrap();
        db.query_row(
            "SELECT count(*) FROM events WHERE kind = 'work.message' AND instr(body, ?1) > 0",
            [words],
            |row| row.get(0),
        )
        .unwrap()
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
pub(super) fn rooms(fake: &FakeDiscord) -> Option<(String, BTreeMap<String, String>)> {
    let categories = fake.channels(4, None);
    assert!(categories.len() <= 1, "{categories:?}");
    let category = categories.into_values().next()?;
    let channels = fake.channels(0, Some(&category));
    Some((category, channels))
}

/// How many categories and channels Cataly has made.
fn made(fake: &FakeDiscord) -> usize {
    let path = format!("/guilds/{GUILD}/channels");
    fake.calls("POST", &path).len()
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
    // The latest round is kept whole for delivery, even when it is too long for work.read.
    bots.bothub.goes("HUGE", whole("다라 ", 20_000));
    bots.send("talk", "HUGE");
    bots.settled("talk");
    let read = bots.tool(&json!({ "op": "work.read", "key": "talk", "count": 1 }));
    let text = read[0]["text"].as_str().unwrap();
    assert!(text.starts_with("다라 ") && text.ends_with(" (cut)"));
    assert!(text.len() <= 128 * 1024);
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

    // An earlier invitation from Cataly can look exactly like the first ordinary part.
    // It cannot force the real answer away from the webhook.
    let (a, b) = ("A".repeat(1200), "B".repeat(1100));
    bots.bothub.goes("INVITE", json!({ "state": "running" }));
    bots.send("talk", "INVITE");
    bots.asked("talk");
    bots.tool(&json!({"op":"work.invite", "key":"talk", "text":format!("**Modu**\n{a}")}));
    bots.bothub.now(
        "INVITE",
        Some(&json!({"state":"completed", "output":format!("{a}\n{b}")})),
    );
    bots.settled("talk");
    assert!(spoke(&bots.said(&thread, &b), "Modu"));
    assert_eq!(bots.count(&thread, &a), 2);

    bots.fake.delete_webhooks(false);
    bots.send("talk", "AGAIN");
    assert!(spoke(&bots.said(&thread, "답: AGAIN"), "Modu"));
    bots.settled("talk");
    // Discord takes the post, but the hub crashes before the ACK and the webhook goes
    // away. The original still counts; a copy by another webhook with the same name does not.
    for (words, copied) in [("COPY", true), ("REPLACED", false)] {
        bots.bothub.goes(words, json!({ "state": "running" }));
        bots.send("talk", words);
        bots.asked("talk");
        let hook = bots.fake.calls("POST", "/webhooks/").pop().unwrap().path;
        let reply = bots.fake.hold("POST", &hook);
        bots.bothub.finish(words);
        let text = format!("답: {words}");
        let mut posted = bots.said(&thread, &text);
        bots.hub.crash();
        drop(reply);
        bots.fake.delete_webhooks(false);
        if copied {
            bots.fake.remove(&thread, posted["id"].as_str().unwrap());
            posted["author"]["id"] = json!(OTHER);
            posted["webhook_id"] = json!(OTHER);
            bots.fake.put(posted);
        } else {
            // The lost ACK can be farther back than one Discord history page.
            let last: u64 = posted["id"].as_str().unwrap().parse().unwrap();
            for n in 1..=105 {
                bots.fake
                    .put(FakeDiscord::message(&thread, last + n, OTHER, "chatter"));
            }
        }
        bots.resume();
        bots.settled("talk");
        assert_eq!(bots.bothub.asked(words).len(), 1);
        assert_eq!(bots.count(&thread, &text), 1 + usize::from(copied));
    }
    // Without Manage Webhooks Cataly posts it and names the bot.
    bots.fake.delete_webhooks(true);
    bots.bothub.goes("PLAIN", json!({ "state": "running" }));
    bots.send("talk", "PLAIN");
    bots.asked("talk");
    let reply = bots.fake.hold_create(&thread);
    bots.bothub.finish("PLAIN");
    let plain = bots.said(&thread, "답: PLAIN");
    assert_eq!(plain["author"]["id"], BOT, "{plain}");
    assert!(words_of(&plain).starts_with("**Modu**\n"), "{plain}");
    // The plain post arrived before the crash. Getting webhooks back cannot repeat it.
    bots.hub.crash();
    drop(reply);
    bots.fake.delete_webhooks(false);
    bots.resume();
    bots.settled("talk");
    assert_eq!(bots.count(&thread, "답: AGAIN"), 1);
    assert_eq!(bots.count(&thread, "답: PLAIN"), 1);
    bots.end();
}

/// The webhook goes while its first part of a long answer is posted. The rest comes through a new
/// one, or from Cataly where it may make none.
#[test]
fn an_answer_goes_on_where_its_webhook_was_lost() {
    let mut bots = Bots::start();
    let thread = bots.open("talk", "modu", "FIRST");
    bots.settled("talk");
    for (words, refuse) in [("가나 ", false), ("다라 ", true)] {
        let long = json!({ "state": "completed", "output": words.repeat(900) });
        bots.bothub.goes(words.trim(), long);
        let hook = bots.fake.calls("POST", "/webhooks/").pop().unwrap().path;
        let first = bots.fake.hold("POST", &hook);
        bots.send("talk", words.trim());
        bots.said(&thread, words);
        bots.fake.delete_webhooks(refuse);
        first.send(()).unwrap();
        bots.settled("talk");
        let all = bots.fake.messages_in(&thread);
        let parts: Vec<&Value> = all.iter().filter(|m| words_of(m).contains(words)).collect();
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(spoke(parts[0], "Modu"), "{parts:?}");
        assert_eq!(spoke(parts[1], "Modu"), !refuse, "{parts:?}");
        if refuse {
            assert!(words_of(parts[1]).starts_with("**Modu**\n"), "{parts:?}");
        }
    }
    bots.end();
}

/// Discord cannot show the answer for now. Cataly need not wait for that and hears it once.
#[test]
fn cataly_hears_an_answer_once_even_over_a_restart() {
    let mut bots = Bots::start();
    bots.bothub.goes("ASK", json!({ "state": "running" }));
    let mut open = json!({
        "op": "work.open", "bots": ["modu"], "key": "talk", "title": "talk",
        "request": "ASK", "request_id": "open.1",
    });
    let opened = bots.tool(&open);
    let thread = opened["thread"]
        .as_str()
        .unwrap()
        .strip_prefix("discord:")
        .unwrap()
        .to_string();
    bots.said(&thread, "ASK");
    bots.asked("talk");
    bots.fake.script_in(&thread, &[502; 100]);
    bots.bothub.finish("ASK");
    bots.hub
        .until(WAIT, || (bots.heard("답: ASK") == 1).then_some(()));
    assert_eq!(
        bots.heard("답: ASK\n\nThe thread does not show all of this."),
        1
    );
    let mut send = json!({ "op": "work.send", "key": "talk", "text": "NEXT", "id": "next.1" });
    bots.tool(&send);
    bots.restart(|_| {});
    bots.fake.unscript_in(&thread);
    assert_eq!(bots.tool(&open)["repeat"], true);
    assert!(bots.tool(&send).as_str().unwrap().contains("Duplicate"));
    open["key"] = json!("another");
    send["bots"] = json!(["dots"]);
    for op in [open, send] {
        let (why, refused) = bots.lead.tool(&op);
        assert!(refused && why.contains("request ID"), "{op}: {why}");
    }
    bots.settled("talk");
    assert_eq!(bots.bothub.asked("ASK").len(), 1);
    assert_eq!(bots.bothub.asked("NEXT").len(), 1);
    assert_eq!(bots.count(&thread, "답: ASK"), 1);
    assert_eq!(bots.heard("답: ASK"), 1);
    bots.end();
}

#[test]
fn a_lost_request_acknowledgement_does_not_renew_its_nonce() {
    let mut bots = Bots::start();
    let thread = bots.open("talk", "modu", "FIRST");
    bots.settled("talk");
    let reply = bots.fake.hold_create(&thread);
    bots.send("talk", "LOST");
    bots.said(&thread, "LOST");
    bots.hub.crash();
    drop(reply);
    let db = rusqlite::Connection::open(bots.hub.state().join("cataly.db")).unwrap();
    let changed = db
        .execute(
            "UPDATE coord SET doc = json_set(doc, '$.turns[0].post_attempted_ms', 1)
         WHERE kind = 'bot_task' AND doc ->> '$.turns[0].post_attempted_ms' IS NOT NULL",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(db);
    bots.resume();
    bots.said(&thread, "답: LOST");
    bots.settled("talk");
    let posts = bots
        .fake
        .calls("POST", &format!("/channels/{thread}/messages"));
    assert_eq!(
        posts
            .iter()
            .filter(|p| words_of(&p.body).contains("LOST"))
            .count(),
        1
    );
    assert_eq!(bots.bothub.asked("LOST").len(), 1);
    bots.end();
}

#[test]
fn an_answer_that_is_not_in_the_thread_is_not_marked_done() {
    let mut bots = Bots::start();
    let blocked = ["PUT ⏳", "PUT ⚠️", "DELETE ⏳"];
    // Discord takes it neither from the bot nor from Cataly.
    bots.bothub.goes("ASK", json!({ "state": "running" }));
    let thread = bots.open("talk", "modu", "ASK");
    let request = bots.said(&thread, "ASK")["id"]
        .as_str()
        .unwrap()
        .to_string();
    bots.asked("talk");
    bots.fake.delete_webhooks(true);
    bots.fake.script_in(&thread, &[403]);
    bots.bothub.finish("ASK");
    bots.fake
        .wait(WAIT, |f| (reactions(f, &request) == blocked).then_some(()));
    assert_eq!(bots.count(&thread, "답: ASK"), 0);
    bots.settled("talk");
    assert_eq!(
        bots.heard("답: ASK\n\nThe thread does not show all of this."),
        1
    );

    // `[outgoing]` keeps out what a bot says as it does what Cataly says.
    let secret = json!({ "state": "completed", "output": "Lorem ipsum dolor" });
    bots.bothub.goes("NEXT", secret.clone());
    bots.send("talk", "NEXT");
    bots.said(&thread, "`[outgoing]`");
    let request = bots.said(&thread, "NEXT")["id"]
        .as_str()
        .unwrap()
        .to_string();
    bots.fake
        .wait(WAIT, |f| (reactions(f, &request) == blocked).then_some(()));
    bots.settled("talk");
    assert_eq!(bots.count(&thread, "Lorem"), 0);
    assert_eq!(bots.heard("Lorem ipsum dolor"), 1);
    for op in [
        json!({ "op": "work.send", "key": "talk", "text": "lorem ipsum" }),
        json!({ "op": "work.invite", "key": "talk", "text": "lorem ipsum" }),
        json!({ "op": "work.open", "key": "new", "bots": ["modu"], "title": "new", "request": "lorem ipsum" }),
    ] {
        let (why, refused) = bots.lead.tool(&op);
        assert!(refused && why.contains("lorem ipsum"), "{op}: {why}");
    }
    assert_eq!(bots.count(&thread, "lorem"), 0);
    assert_eq!(bots.members("PUT", &thread), 0);

    // An attachment is not an instruction. Show the refusal without starting a turn.
    let id = now_id();
    let mut file = FakeDiscord::message(&thread, id, OWNER, "");
    file["attachments"] = json!([{"filename":"a.txt","url":"https://cdn.example/a","size":1}]);
    bots.fake.say(file);
    review::passed(&bots.hub, &thread, id);
    assert_eq!(reactions(&bots.fake, &id.to_string()), [blocked[1]]);
    assert_eq!(bots.count(&thread, "cdn.example/a"), 0);

    // Cataly hears of the first bot's missing answer although the second one's is still on its way.
    bots.fake.delete_webhooks(false);
    bots.bothub.goes("BOTH", secret);
    bots.bothub.goes("BOTH", json!({ "state": "running" }));
    bots.tool(
        &json!({ "op": "work.send", "key": "talk", "bots": ["modu", "dots"], "text": "BOTH" }),
    );
    bots.hub.until(WAIT, || {
        (bots.bothub.asked("BOTH").len() == 2).then_some(())
    });
    bots.asked("talk");
    bots.fake.script_in(&thread, &[502]);
    bots.bothub.finish("BOTH");
    assert!(spoke(&bots.said(&thread, "답: BOTH"), "Dots"));
    bots.settled("talk");
    assert_eq!(
        bots.heard("답: BOTH\n\nThe thread does not show all of this."),
        1
    );
    bots.end();
}

#[test]
fn only_a_bot_that_cannot_go_on_calls_the_owner() {
    let mut bots = Bots::start();
    // A quota refusal stops the whole request, even if another account or speaker is available.
    let used_up = json!({ "state": "quota_exhausted", "error": "modu_limit" });
    bots.bothub.goes("QUOTA", used_up);
    let opened = bots.tool(&json!({
        "op": "work.open", "key": "talk", "title": "talk", "bots": ["modu", "dots"],
        "request": "QUOTA", "request_id": "first",
    }));
    let thread = opened["thread"]
        .as_str()
        .unwrap()
        .trim_start_matches("discord:")
        .to_string();
    bots.said(&thread, "사용 한도를 다 써서 요청을 중단했습니다");
    let task = bots.settled("talk");
    assert_eq!(task["state"], "held");
    assert_eq!(task["owner_in_thread"], true);
    assert_eq!(bots.members("PUT", &thread), 1);
    assert_eq!(bots.count(&thread, "답: QUOTA"), 0);
    assert_eq!(bots.bothub.asked("QUOTA").len(), 1);
    bots.bothub
        .goes("LOGIN", json!({ "state": "login_required" }));
    bots.send("talk", "LOGIN");
    bots.said(&thread, "로그인이 풀려 이번 요청을 중단했습니다");
    assert_eq!(bots.settled("talk")["state"], "held");
    assert_eq!(bots.bothub.asked("LOGIN").len(), 1);
    bots.send("talk", "RESUMED");
    assert!(spoke(&bots.said(&thread, "답: RESUMED"), "Modu"));
    assert_eq!(bots.settled("talk")["owner_in_thread"], false);
    assert_eq!(bots.members("DELETE", &thread), 1);

    // One that may have arrived is not sent again; the bot itself still takes requests.
    bots.bothub.goes("UNSURE", json!({ "state": "uncertain" }));
    bots.send("talk", "UNSURE");
    bots.said(&thread, "다시 부탁해도 됩니다");
    assert_eq!(bots.settled("talk")["owner_in_thread"], false);
    assert_eq!(bots.bothub.asked("UNSURE").len(), 1);
    assert_eq!(bots.members("PUT", &thread), 1);

    // No account is left: only the owner can lift that. He is let go once the bot answers again.
    bots.bothub.refuse("HELD", "accounts_paused");
    bots.send("talk", "HELD");
    bots.said(&thread, "resume modu --account");
    assert_eq!(bots.settled("talk")["owner_in_thread"], true);
    assert_eq!(bots.members("PUT", &thread), 2);
    // His stop ends the hold as well, in the thread or in the bot's channel.
    let modu = rooms(&bots.fake).unwrap().1["modu"].clone();
    for room in [&thread, &modu] {
        bots.bothub.refuse("HELD", "accounts_paused");
        bots.send("talk", "HELD");
        assert_eq!(bots.settled("talk")["state"], "held");
        bots.fake
            .say(FakeDiscord::message(room, now_id(), OWNER, "중지"));
        bots.hub.until(WAIT, || {
            (bots.settled("talk")["state"] == "idle").then_some(())
        });
    }
    bots.send("talk", "BACK");
    bots.said(&thread, "답: BACK");
    bots.fake.wait(WAIT, |_| {
        (bots.members("DELETE", &thread) > 1).then_some(())
    });
    assert_eq!(bots.settled("talk")["owner_in_thread"], false);
    bots.end();
}

#[test]
fn a_waiting_request_says_why_once() {
    let mut bots = Bots::start();
    // Nothing tells whether the bot's app is there, so its silence is told after ten minutes.
    let sent = |minutes_ago: u64| {
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        json!({ "state": "running", "sent_at": since_epoch.as_secs() - minutes_ago * 60 })
    };
    bots.bothub.goes("SLOW", sent(9));
    let slow = bots.open("slow", "dots", "SLOW");
    let late = "10분 넘게 오지 않았습니다";
    // The second look comes after all that the first one led to.
    bots.hub
        .until(WAIT, || (bots.bothub.looks("SLOW") > 1).then_some(()));
    assert_eq!(bots.count(&slow, late), 0);
    bots.bothub.now("SLOW", Some(&sent(11)));
    bots.said(&slow, late);
    let heard = "has not answered for over 10 minutes";
    bots.hub
        .until(WAIT, || (bots.heard(heard) == 1).then_some(()));
    bots.restart(|_| {});
    bots.wait_said_once("SLOW", &slow, late, heard);
    bots.bothub.finish("SLOW");
    assert!(spoke(&bots.said(&slow, "답: SLOW"), "Dots"));
    assert_eq!(bots.count(&slow, late), 1);
    assert_eq!(bots.members("PUT", &slow), 0);
    bots.settled("slow");
    assert_eq!(bots.heard("답: SLOW"), 1);

    // A bot on hold is for the owner to look at. The request goes on when the hold is lifted.
    bots.bothub.goes("HELD", json!({ "state": "queued" }));
    let held = bots.open("held", "modu", "HELD");
    bots.asked("held");
    bots.bothub.pause(Some("quota_exhausted"));
    let acknowledgement = bots.fake.hold_create(&held);
    bots.restart(|db| asked_earlier(db, 60_000));
    let notice = bots.said(&held, "`quota_exhausted`");
    assert_eq!(notice["author"]["id"], BOT, "{notice}");
    // Discord has the notice, but the hub never gets its reply.
    bots.hub.crash();
    drop(acknowledgement);
    bots.resume();
    bots.wait_said_once("HELD", &held, "`quota_exhausted`", "Bot Hub paused Modu");
    assert_eq!(bots.members("PUT", &held), 1);
    assert_eq!(bots.heard("Another bot can take it over"), 0);
    bots.bothub.pause(Some("login_required"));
    bots.restart(|db| asked_earlier(db, 60_000));
    bots.said(&held, "`login_required`");
    assert_eq!(bots.bothub.asked("HELD").len(), 1);
    assert_eq!(bots.members("PUT", &held), 1);
    bots.bothub.pause(None);
    // A different reason still gets its own notice on the same turn.
    bots.bothub.now("HELD", Some(&sent(11)));
    bots.said(&held, late);
    bots.bothub.finish("HELD");
    assert!(spoke(&bots.said(&held, "답: HELD"), "Modu"));
    bots.settled("held");
    assert_eq!(bots.count(&held, "`quota_exhausted`"), 1);
    assert_eq!(bots.count(&held, late), 1);
    assert_eq!(bots.heard(heard), 2);
    assert_eq!(bots.heard("답: HELD"), 1);
    assert_eq!(bots.members("DELETE", &held), 1);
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

    // He can call several bots by the names he has just given their channels, also by one that
    // another bot had.
    bots.fake.rename_channel(&dots, "nova");
    bots.fake.rename_channel(&modu, "rem17");
    // Even a single previously known name must resolve to its new channel.
    let moved = bots.open("moved", "rem17", "MOVED");
    bots.said(&moved, "답: MOVED");
    assert_eq!(bots.fake.channel_now(&moved).unwrap()["parent_id"], modu);
    let own = now_id();
    bots.fake
        .say(FakeDiscord::message(&modu, own, OWNER, "rem17, nova, BOTH"));
    let own = own.to_string();
    for name in ["rem17", "nova"] {
        bots.fake.wait(WAIT, |f| {
            let mut all = f.messages_in(&own).into_iter();
            all.find(|m| words_of(m).contains("BOTH") && spoke(m, name))
        });
    }

    // A restart makes no channel again. One he deleted comes back with new work for its bot.
    bots.fake.delete_channel(&dots);
    let first = made(&bots.fake);
    bots.restart(|_| {});
    bots.send("one", "AFTER");
    bots.said(&one, "답: AFTER");
    assert_eq!(made(&bots.fake), first);
    bots.open("back", "nova", "BACK");
    let (same, after) = rooms(&bots.fake).unwrap();
    assert_eq!(same, category);
    assert!(after.keys().eq(["nova", "rem17"]), "{after:?}");
    assert_ne!(after["nova"], dots);
    assert_eq!(after["rem17"], modu);
    bots.settled("back");
    bots.end();
}

#[test]
fn a_request_stopped_while_it_is_posted_keeps_no_mark() {
    let mut bots = Bots::start();
    let thread = bots.open("talk", "modu", "FIRST");
    bots.settled("talk");
    let op = bots.ending("work.stop", "talk");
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
        let stop = scope.spawn(|| lead.tool(&op));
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
    let close = bots.ending("work.close", "held");
    bots.tool(&close);
    drop(look);
    let other = bots.open("other", "modu", "OTHER");
    bots.said(&other, "답: OTHER");
    assert_eq!(bots.count(&thread, "-# "), 0);
    assert_eq!(bots.members("PUT", &thread), 0);
    bots.end();
}

/// Discord makes the category and a channel, but Cataly hears neither. It takes them over, but no
/// channel that shows to more people than home does.
#[test]
fn a_channel_made_without_an_answer_is_not_made_again() {
    let hidden = json!([{ "id": GUILD, "type": 0, "allow": "0", "deny": "1024" }]);
    let mut bots = Bots::with(|f| {
        f.channel(CH, 0, None);
        f.overwrites(CH, hidden.clone());
        f.lose_channel_answers(2);
    });
    bots.fake.wait(WAIT, |f| (made(f) == 2).then_some(()));
    let (category, half) = rooms(&bots.fake).unwrap();
    assert!(half.keys().eq(["modu"]), "{half:?}");
    let thread = bots.open("one", "modu", "ONE");
    bots.said(&thread, "답: ONE");
    bots.open("two", "dots", "TWO");
    bots.settled("two");
    assert_eq!(made(&bots.fake), 3);
    let (same, all) = rooms(&bots.fake).unwrap();
    assert_eq!((same, &all["modu"]), (category, &half["modu"]));
    let thread = bots.fake.channel_now(&thread).unwrap();
    assert_eq!(thread["parent_id"], half["modu"].as_str());

    // Someone clones the channel for all to see and deletes it.
    let clone = bots.fake.clone_channel(&half["modu"]);
    bots.fake.overwrites(&clone, json!([]));
    let same = bots.fake.clone_channel(&half["modu"]);
    bots.fake
        .put(FakeDiscord::message(&same, now_id(), OWNER, "BEFORE"));
    bots.fake.delete_channel(&half["modu"]);
    let thread = bots.open("three", "modu", "THREE");
    bots.said(&thread, "답: THREE");
    assert_eq!(made(&bots.fake), 4);
    let thread = bots.fake.channel_now(&thread).unwrap();
    let own = thread["parent_id"].as_str().unwrap();
    assert_ne!(own, clone);
    assert_ne!(own, same);
    assert_eq!(bots.bothub.asked("BEFORE").len(), 0);
    let own = bots.fake.channel_now(own).unwrap();
    assert_eq!(own["permission_overwrites"], hidden);
    bots.settled("three");
    // Widening a recorded room is no safer than a public clone, even if its ID is unchanged.
    bots.fake.overwrites(own["id"].as_str().unwrap(), json!([]));
    let room = thread["id"].as_str().unwrap();
    let id = now_id();
    bots.hub
        .fixture("omp", "answer.json", Some(r#""LOCAL LEAD REPLY""#));
    bots.fake
        .say(FakeDiscord::message(room, id, OWNER, "카탈리야, 요약해줘"));
    review::passed(&bots.hub, room, id);
    assert_eq!(handoff_state(&bots.hub, &id.to_string()), None);
    assert_eq!(bots.count(room, "LOCAL LEAD REPLY"), 0);
    bots.send("three", "PRIVATE");
    bots.settled("three");
    assert_eq!(bots.count(thread["id"].as_str().unwrap(), "PRIVATE"), 0);
    let next = bots.open("four", "modu", "FOUR");
    bots.said(&next, "답: FOUR");
    let fourth = bots.fake.channel_now(&next).unwrap();
    assert_ne!(fourth["parent_id"], own["id"]);
    bots.settled("four");

    // Moving home to another server leaves the old channel out of the new listing.
    // Replacing it must not let a pending lead reply through there.
    let old = fourth["parent_id"].as_str().unwrap();
    let second = "600000000000000002";
    let guild = "500000000000000004";
    bots.fake.named(second, "second", 0, guild);
    let config = std::fs::read_to_string(bots.hub.config_path()).unwrap();
    let watch = |home: &str| {
        config.replace(
            &format!("channels = [\"{CH}\"]"),
            &format!("channels = [\"{CH}\", \"{second}\"]\nhome = \"{home}\""),
        )
    };
    bots.hub.write_config(&watch(CH));
    bots.restart(|_| {});
    bots.hub.fixture("omp", "hold", Some("OLD ROOM"));
    let id = now_id();
    bots.fake
        .say(FakeDiscord::message(old, id, OWNER, "Cataly, OLD ROOM"));
    let source = id.to_string();
    bots.hub.until(WAIT, || {
        (handoff_state(&bots.hub, &source).as_deref() == Some("delivered")).then_some(())
    });
    assert_eq!(answer_state(&bots.hub, &source), "waiting");
    bots.hub.write_config(&watch(second));
    assert!(bots.hub.cli(&["config", "reload"]).status.success());
    bots.bothub.goes("FIVE", json!({ "state": "queued" }));
    let next = bots.open("five", "modu", "FIVE");
    let thread = bots.fake.wait(WAIT, |f| f.channel_now(&next));
    let new = thread["parent_id"].as_str().unwrap();
    assert_eq!(bots.fake.channel_now(new).unwrap()["guild_id"], guild);
    bots.hub.fixture("omp", "release", Some(""));
    let answer = bots.hub.until(WAIT, || {
        let state = answer_state(&bots.hub, &source);
        matches!(state.as_str(), "dropped" | "posted").then_some(state)
    });
    assert_eq!(bots.count(old, "LOCAL LEAD REPLY"), 0);
    assert_eq!(answer, "dropped");
    bots.end();
}

/// He is brought into the thread he started while Cataly closes its task.
#[test]
fn a_task_closed_while_its_thread_is_made_lets_the_owner_go() {
    let mut bots = Bots::start();
    let modu = rooms(&bots.fake).unwrap().1["modu"].clone();
    let own = now_id();
    bots.fake.hold_thread_starts(true);
    bots.fake
        .say(FakeDiscord::message(&modu, own, OWNER, "HELLO"));
    let start = format!("/channels/{modu}/messages/{own}/threads");
    bots.fake
        .wait(WAIT, |f| (f.calls("POST", &start).len() == 1).then_some(()));
    let key = format!("modu-{own}");
    let op = bots.ending("work.close", &key);
    std::thread::scope(|scope| {
        let Bots {
            lead, hub, fake, ..
        } = &mut bots;
        let close = scope.spawn(move || lead.tool(&op));
        hub.json(&["status", "work", &key, "--json"]);
        fake.hold_thread_starts(false);
        let (text, refused) = close.join().unwrap();
        assert!(!refused, "{text}");
    });
    let own = own.to_string();
    assert_eq!(bots.members("PUT", &own), 1);
    assert_eq!(bots.members("DELETE", &own), 1);
    bots.end();
}

/// Discord takes its time over one channel's webhook. The bots elsewhere answer all the same.
#[test]
fn a_slow_channel_holds_up_no_other() {
    let mut bots = Bots::start();
    let dots = rooms(&bots.fake).unwrap().1["dots"].clone();
    let hooks = format!("/channels/{dots}/webhooks");
    let slow = bots.fake.hold("GET", &hooks);
    let one = bots.open("one", "dots", "ONE");
    bots.fake
        .wait(WAIT, |f| (f.calls("GET", &hooks).len() == 1).then_some(()));
    let two = bots.open("two", "modu", "TWO");
    bots.said(&two, "답: TWO");
    assert_eq!(bots.count(&one, "답: ONE"), 0);
    slow.send(()).unwrap();
    bots.said(&one, "답: ONE");
    bots.end();
}

/// The bots' channels show to whoever sees the home channel. A private thread shows to its members.
#[test]
fn a_private_thread_as_home_gives_the_bots_no_channels() {
    let mut bots = Bots::with(|f| f.channel(CH, 12, Some("600000000000000077")));
    let (why, refused) = bots.lead.tool(&json!({
        "op": "work.open", "bots": ["modu"], "key": "talk", "title": "talk", "request": "FIRST",
    }));
    assert!(refused && why.contains("private thread"), "{why}");
    assert!(rooms(&bots.fake).is_none());
    assert_eq!(bots.bothub.asked("FIRST").len(), 0);
    bots.end();
}

#[test]
fn a_bot_needs_a_shareable_request_and_an_enabled_connection() {
    let mut bots = Bots::start();
    let id = ask_tool_lead(&bots.hub, &bots.fake, now_id(), "private notes");
    let mut op = json!({ "op": "work.open", "bots": ["modu"], "key": "one", "title": "one",
                         "origin": format!("discord:{CH}/{id}") });
    let (why, refused) = bots.lead.tool(&op);
    assert!(refused && why.contains("request"), "{why}");
    op["request"] = json!("PUBLIC");
    op["bots"] = json!(vec!["modu"; 9]);
    let (why, refused) = bots.lead.tool(&op);
    assert!(refused && why.contains("8 speakers"), "{why}");
    assert_eq!(bots.bothub.asked("private notes").len(), 0);
    assert_eq!(bots.bothub.asked("PUBLIC").len(), 0);

    let (why, refused) = bots.lead.tool(&json!({
        "op":"work.bots", "bots":["modu"], "name":"lorem ipsum",
    }));
    assert!(refused && why.contains("lorem ipsum"), "{why}");

    let thread = bots.open("one", "modu", "FIRST");
    bots.settled("one");
    assert!(bots.hub.stop().success());
    let config = std::fs::read_to_string(bots.hub.config_path()).unwrap();
    let (config, _) = config.split_once("[cataly.bothub]").unwrap();
    let cwd = support::toml_path(&bots.hub.root.join("work"));
    bots.hub.write_config(&format!(
        "{config}[work]\nmodel = \"fake/primary\"\ncwd = {cwd}\n"
    ));
    bots.resume();
    let mut local = json!({
        "op":"open", "key":"one", "title":"Local only", "brief":"LOCAL WORK",
        "checks":[{"kind":"command","argv":["true"]}],
    });
    let why = bots.hub.call("lane", local.clone()).unwrap_err();
    assert!(why.contains("reserved by a bot task"), "{why}");
    local["key"] = json!("other");
    local["thread"] = json!(format!("discord:{thread}"));
    let why = bots.hub.call("lane", local).unwrap_err();
    assert!(
        why.contains("reserved by a bot task") && why.contains(&thread),
        "{why}"
    );
    let (why, refused) = bots.lead.tool(&json!({
        "op": "work.send", "key": "one", "text": "DISABLED", "bots": ["modu"],
    }));
    assert!(refused && why.contains("[cataly.bothub]"), "{why}");
    assert_eq!(
        bots.hub.json(&["status", "work", "--all", "--json"]),
        json!([])
    );
    assert_eq!(bots.bothub.asked("DISABLED").len(), 0);
    bots.end();
}
