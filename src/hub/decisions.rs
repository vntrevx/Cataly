//! The decisions board (`[decisions]`): one Discord room where Cataly keeps one message per
//! decision the owner still has to make. Cataly's tool opens a decision (`decision.open`: a key, a
//! title, a short summary and the message it links), opening it again under its key edits the same
//! message, and closing it (`decision.close`) deletes the message, so the room shows exactly the
//! open ones.
//!
//! Decisions are kept in the store as coordination documents of kind [`DECISION`], so they outlive
//! the hub. The store, not the room, is the record: a message deleted by hand is posted again at
//! the decision's next change, and closing a decision whose message is gone just forgets it. A
//! create is marked before it is sent; one whose outcome is unknown is looked for in the room's
//! recent history (by the bot, with the decision's key in its last line) before another create,
//! and a history that cannot be read is never taken for absence.
//!
//! A decision is never closed by the hub. When the owner writes where it was asked (the room
//! `decision.open` names, and the thread started from the linked message), the hub marks its
//! message and tells Cataly once with a quiet `decision.replied` event: whether his words settle it
//! is Cataly's call.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, watch};

use crate::config::{Config, Destination, Language};
use crate::jobs::Jobs;
use crate::jobs::event::{Emit, EventKind, Severity, one_line};
use crate::lanes::docs;
use crate::log;
use crate::params as p;
use crate::relay::discord::{Rest, RestError, Snowflake, nonce};
use crate::store::Store;
use crate::store::coord::{CoordWrite, DECISION};
use crate::sys::now_ms;

/// Open decisions kept at once.
const OPEN_MAX: usize = 50;
/// The longest title and summary, in characters.
const TITLE_MAX: usize = 100;
const SUMMARY_MAX: usize = 1000;
/// How often the hub looks for the owner's answers and posts what could not be posted.
const EVERY: Duration = Duration::from_secs(15);
/// A post that failed is not tried again by the hub before this.
const RETRY_MS: i64 = 60_000;
/// The recent history searched for a create whose outcome is unknown.
const HISTORY: u8 = 100;

/// One open decision as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Decision {
    key: String,
    title: String,
    summary: String,
    /// The message it links, as `discord:<room>/<message>`.
    message: String,
    link: String,
    /// Rooms where an owner message after `asked_ms` marks it answered.
    watch: Vec<String>,
    /// When it was first opened: the board shows it waiting since then.
    opened_ms: i64,
    /// When it was last opened or changed: only later owner messages answer it.
    asked_ms: i64,
    /// When the owner first wrote where it was asked, after `asked_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replied_ms: Option<i64>,
    /// The room its message is in, and the message; `None` before the first post.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    posted: Option<String>,
    /// A create was sent whose outcome is not known yet.
    #[serde(default)]
    doubt: bool,
    /// The message does not show the decision as stored yet.
    #[serde(default)]
    stale: bool,
    /// Creates confirmed absent so far: the next one takes a fresh nonce.
    #[serde(default)]
    creates: u32,
}

impl Decision {
    /// The last line, by which a message of the decision is found again.
    fn mark(&self) -> String {
        format!("\n-# {} · ", self.key)
    }

    /// The message the board shows: title, summary, link, the owner's answer if any, and the key
    /// with the time it has waited, as Discord shows it in the reader's zone.
    fn body(&self, lang: Language) -> String {
        let secs = |ms: i64| ms.div_euclid(1000);
        let mut out = format!("⏳ **{}**\n{}\n→ {}", self.title, self.summary, self.link);
        if let Some(at) = self.replied_ms {
            let _ = match lang {
                Language::Korean => write!(out, "\n💬 질문한 곳에 새 글 <t:{}:R>", secs(at)),
                Language::English => write!(out, "\n💬 the owner wrote there <t:{}:R>", secs(at)),
            };
        }
        out.push_str(&self.mark());
        let _ = match lang {
            Language::Korean => write!(out, "<t:{}:R>부터 대기", secs(self.opened_ms)),
            Language::English => write!(out, "waiting since <t:{}:R>", secs(self.opened_ms)),
        };
        out
    }
}

/// A decision key: 1 to 64 letters, digits, `-`, `_` or `.`.
fn key_of(input: &Value) -> Result<String, String> {
    let key = p::KEY.text(input).unwrap_or_default();
    let valid = !key.is_empty()
        && key.len() <= 64
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if valid {
        Ok(key.to_string())
    } else {
        Err("key: 1 to 64 letters, digits, '-', '_' or '.'".into())
    }
}

/// A Discord room or message ID from a citation.
fn snowflake(text: &str, what: &str) -> Result<Snowflake, String> {
    Snowflake::parse(text).ok_or_else(|| format!("{what}: '{text}' is not a Discord ID"))
}

/// The board's room and a Discord client, or why there is none.
async fn board(config: &Config, rest: Option<Arc<Rest>>) -> Result<(Arc<Rest>, Snowflake), String> {
    let Some(dest) = config.decisions.as_deref() else {
        return Err(
            "the decisions board is off: the owner turns it on with [decisions] destination in \
             config.toml"
                .into(),
        );
    };
    let Some(Destination::Discord { channel }) = config.destination(dest) else {
        return Err(format!("decisions: '{dest}' is not a Discord destination"));
    };
    let rest = rest.ok_or("decisions: Discord is not set up")?;
    let channel = rest.resolve(&channel).await?;
    Ok((rest, channel))
}

/// Why a post failed, with the permissions to check when Discord refused it.
fn why(error: &RestError) -> String {
    if error.status == Some(403) {
        format!(
            "{}; check that the Cataly bot may view the decisions room, send messages there (Send \
             Messages in Threads for a thread) and read its history",
            error.why
        )
    } else {
        error.why.clone()
    }
}

/// The open decisions and the task that marks the owner's answers.
pub(crate) struct Decisions {
    jobs: Jobs,
    store: Store,
    /// Every op and every pass of the task holds it, so one decision has one writer at a time.
    lock: Mutex<HashMap<String, i64>>,
}

impl Decisions {
    pub(crate) fn new(jobs: Jobs, store: Store) -> Arc<Self> {
        Arc::new(Self {
            jobs,
            store,
            lock: Mutex::new(HashMap::new()),
        })
    }

    fn config(&self) -> Arc<Config> {
        Arc::clone(&self.jobs.ctx().config.borrow())
    }

    fn rest(&self, config: &Config) -> Option<Arc<Rest>> {
        self.jobs.ctx().discord(config).ok()
    }

    async fn get(&self, key: &str) -> Result<Option<Decision>, String> {
        Ok(docs::get::<Decision>(&self.store, DECISION, key)
            .await?
            .map(|(d, _)| d))
    }

    async fn save(&self, d: &Decision) -> Result<(), String> {
        docs::put(&self.store, DECISION, &d.key, d, None)
            .await
            .map(drop)
            .map_err(|e| format!("decision {} not saved: {e}", d.key))
    }

    async fn forget(&self, key: &str) -> Result<(), String> {
        self.store
            .coord(CoordWrite::Delete {
                kind: DECISION.into(),
                id: key.into(),
            })
            .await
            .map(drop)
            .map_err(|e| format!("decision {key} not closed: {e}"))
    }

    /// The open decisions in the order they were opened, and those that no longer parse.
    async fn all(&self) -> Result<(Vec<Decision>, Vec<String>), String> {
        let (mut open, damaged) = docs::all::<Decision>(&self.store, DECISION)
            .await
            .map_err(|e| format!("decisions not read: {e}"))?;
        open.sort_by_key(|(d, _)| (d.opened_ms, d.key.clone()));
        Ok((open.into_iter().map(|(d, _)| d).collect(), damaged))
    }

    /// How many decisions are open, for the ops panel.
    pub(crate) async fn count(store: &Store) -> Option<usize> {
        store
            .read(|r| r.coord_all(DECISION))
            .await
            .ok()
            .map(|d| d.len())
    }

    /// `decisions`, `decision.open` and `decision.close`.
    pub(crate) async fn op(&self, op: &str, input: &Value) -> Result<String, String> {
        match op {
            "decisions" => self.list().await,
            "decision.open" => self.open(input).await,
            _ => self.close(input).await,
        }
    }

    async fn list(&self) -> Result<String, String> {
        let _held = self.lock.lock().await;
        let (open, damaged) = self.all().await?;
        let mut out = String::new();
        if self.config().decisions.is_none() {
            out.push_str("the decisions board is off ([decisions] destination is not set)\n");
        }
        if open.is_empty() {
            out.push_str("no open decisions");
        }
        for d in &open {
            let _ = write!(
                out,
                "- {}: {} (open since {}; links {}",
                d.key,
                d.title,
                crate::jobs::instant_text(d.opened_ms),
                d.message
            );
            if let Some(at) = d.replied_ms {
                let _ = write!(
                    out,
                    "; the owner wrote there at {}",
                    crate::jobs::instant_text(at)
                );
            }
            match (&d.posted, d.doubt, d.stale) {
                (_, true, _) => out.push_str("; its post is in doubt, looked for again"),
                (None, _, _) => out.push_str("; not posted yet"),
                (Some(_), _, true) => out.push_str("; its message is not updated yet"),
                _ => {}
            }
            out.push_str(")\n");
        }
        for d in damaged {
            let _ = writeln!(out, "- damaged, close it by its key: {d}");
        }
        Ok(out.trim_end().to_string())
    }

    /// `decision.open`: opens a decision, or changes the open one with that key.
    async fn open(&self, input: &Value) -> Result<String, String> {
        let config = self.config();
        let (rest, channel) = board(&config, self.rest(&config)).await?;
        let key = key_of(input)?;
        let title = one_line(p::TITLE.need(input, 400, true)?, TITLE_MAX);
        let summary = p::TEXT.need(input, SUMMARY_MAX * 4, true)?;
        if summary.chars().count() > SUMMARY_MAX {
            return Err(format!("text: at most {SUMMARY_MAX} characters"));
        }
        let cited = p::MESSAGE.need(input, 400, true)?;
        let (relay, room, message) = super::owner::cited(cited.trim())
            .ok_or("message: the message the decision links, as discord:<room>/<message>")?;
        if relay != "discord" {
            return Err("message: the decisions board links Discord messages only".into());
        }
        let (room_id, message_id) = (snowflake(room, "message")?, snowflake(message, "message")?);
        // Where it was asked: the room named, else the message's room; and the thread started
        // from the message, which takes the message's ID.
        let asked = match p::ROOM.text(input) {
            Some(named) => {
                let place = named.strip_prefix("discord:").ok_or(
                    "room: where you asked it, as discord:<room>; only Discord rooms are watched",
                )?;
                snowflake(place, "room")?.to_string()
            }
            None => room.to_string(),
        };
        let mut watch = vec![asked];
        if !watch.contains(&message.to_string()) {
            watch.push(message.to_string());
        }
        let guild = match config.discord.guild {
            Some(g) => g.to_string(),
            None => rest
                .channel(room_id)
                .await
                .map_err(|e| format!("message: its room could not be read: {}", e.why))?
                .get("guild_id")
                .and_then(Value::as_str)
                .unwrap_or("@me")
                .to_string(),
        };
        let link = format!("https://discord.com/channels/{guild}/{room_id}/{message_id}");
        let mut held = self.lock.lock().await;
        let now = now_ms();
        let prior = self.get(&key).await?;
        if prior.is_none() {
            let (open, _) = self.all().await?;
            if open.len() >= OPEN_MAX {
                return Err(format!(
                    "at most {OPEN_MAX} open decisions; close one with decision.close"
                ));
            }
        }
        let mask = |t: &str| crate::sys::secrets::mask(t).into_owned();
        let mut d = Decision {
            key: key.clone(),
            title: mask(&title),
            summary: mask(summary.trim()),
            message: format!("discord:{room}/{message}"),
            link,
            watch,
            opened_ms: prior.as_ref().map_or(now, |p| p.opened_ms),
            asked_ms: now,
            replied_ms: None,
            channel: prior.as_ref().and_then(|p| p.channel.clone()),
            posted: prior.as_ref().and_then(|p| p.posted.clone()),
            doubt: prior.as_ref().is_some_and(|p| p.doubt),
            stale: true,
            creates: prior.as_ref().map_or(0, |p| p.creates),
        };
        if d.body(config.hub.language).encode_utf16().count() > 2000 {
            return Err("the title and text are too long for one Discord message".into());
        }
        self.save(&d).await?;
        held.remove(&key);
        let verb = if prior.is_some() { "updated" } else { "opened" };
        match self.show(&rest, channel, &mut d, config.hub.language).await {
            Ok(()) => Ok(format!(
                "decision {key} {verb} on the board; close it with decision.close once the owner \
                 has decided"
            )),
            Err(e) => Err(format!(
                "decision {key} {verb} and kept, but its board message is not up to date: {e}. \
                     Cataly tries again within a minute; nothing to repeat"
            )),
        }
    }

    /// `decision.close`: deletes its message and forgets it.
    async fn close(&self, input: &Value) -> Result<String, String> {
        let key = key_of(input)?;
        let config = self.config();
        let mut held = self.lock.lock().await;
        let id = key.clone();
        let doc = self
            .store
            .read(move |r| r.coord(DECISION, &id))
            .await
            .map_err(|e| format!("decision {key} not closed: {e}"))?
            .ok_or_else(|| format!("no open decision {key}: decisions lists the open ones"))?;
        let d = match serde_json::from_str::<Decision>(&doc.body) {
            Ok(d) => d,
            // A record that no longer parses is forgotten; its message, if any, stays.
            Err(e) => {
                self.forget(&key).await?;
                held.remove(&key);
                return Ok(format!(
                    "decision {key} closed; its record was damaged ({e}), so its board message, if \
                     any, was left for you to delete"
                ));
            }
        };
        if let Some(channel) = d.channel.as_deref() {
            let rest = self
                .rest(&config)
                .ok_or("decisions: Discord is not set up, so its message cannot be deleted")?;
            let channel = snowflake(channel, "decision room")?;
            let found = if d.doubt {
                self.find(&rest, channel, &d).await?
            } else {
                d.posted.clone()
            };
            if let Some(message) = found {
                let message = snowflake(&message, "decision message")?;
                match rest.delete(channel, message).await {
                    Ok(()) => {}
                    Err(e) if e.unknown_message() => {}
                    Err(e) => {
                        return Err(format!(
                            "decision {key} is still open: its board message was not deleted: {}",
                            why(&e)
                        ));
                    }
                }
            }
        }
        self.forget(&key).await?;
        held.remove(&key);
        Ok(format!("decision {key} closed and taken off the board"))
    }

    /// The decision's message among the bot's recent messages in `channel`; `Err` when the history
    /// could not be read, which never counts as absence.
    async fn find(
        &self,
        rest: &Rest,
        channel: Snowflake,
        d: &Decision,
    ) -> Result<Option<String>, String> {
        let bot = rest.bot_id().await?.to_string();
        let page = rest
            .messages(channel, None, HISTORY)
            .await
            .map_err(|e| format!("the decisions room's history could not be read: {}", e.why))?;
        let mark = d.mark();
        Ok(page.iter().find_map(|m| {
            let by_bot = m.pointer("/author/id").and_then(Value::as_str) == Some(bot.as_str());
            let content = m.get("content").and_then(Value::as_str).unwrap_or_default();
            (by_bot && content.contains(&mark))
                .then(|| m.get("id").and_then(Value::as_str).map(str::to_string))
                .flatten()
        }))
    }

    /// Brings the decision's message in `channel` up to date: moves it from another room, finds a
    /// create in doubt, edits it, or (absent or deleted by hand) creates it. Saves each step.
    async fn show(
        &self,
        rest: &Rest,
        channel: Snowflake,
        d: &mut Decision,
        lang: Language,
    ) -> Result<(), String> {
        let here = channel.to_string();
        if let Some(old) = d.channel.clone().filter(|c| *c != here) {
            // The board moved: the message in the old room goes first.
            let old_room = snowflake(&old, "decision room")?;
            let gone = if d.doubt {
                self.find(rest, old_room, d).await?
            } else {
                d.posted.clone()
            };
            if let Some(m) = gone {
                match rest
                    .delete(old_room, snowflake(&m, "decision message")?)
                    .await
                {
                    Ok(()) => {}
                    Err(e) if e.unknown_message() => {}
                    Err(e) => return Err(why(&e)),
                }
            }
            d.channel = None;
            d.posted = None;
            d.doubt = false;
            self.save(d).await?;
        }
        if d.doubt {
            match self.find(rest, channel, d).await? {
                Some(found) => d.posted = Some(found),
                None => d.creates = d.creates.saturating_add(1),
            }
            d.doubt = false;
            self.save(d).await?;
        }
        let content = d.body(lang);
        if let Some(posted) = d.posted.clone() {
            match rest
                .edit(
                    channel,
                    snowflake(&posted, "decision message")?,
                    json!({ "content": content }),
                )
                .await
            {
                Ok(()) => {
                    d.stale = false;
                    return self.save(d).await;
                }
                // Deleted by hand: posted again below.
                Err(e) if e.unknown_message() => {
                    d.posted = None;
                    d.creates = d.creates.saturating_add(1);
                }
                Err(e) => return Err(why(&e)),
            }
        }
        d.channel = Some(here);
        d.doubt = true;
        self.save(d).await?;
        let seed = format!("decision:{}:{}:{}", d.key, d.opened_ms, d.creates);
        let body = json!({ "content": content, "nonce": nonce(&seed, 0) });
        match rest.create(channel, body).await {
            Ok(v) => {
                d.posted = v.get("id").and_then(Value::as_str).map(str::to_string);
                d.doubt = false;
                d.stale = false;
                self.save(d).await
            }
            Err(e) if e.uncertain => Err(format!(
                "{}; it may have been posted, and is looked for before another post",
                e.why
            )),
            Err(e) => {
                d.doubt = false;
                self.save(d).await?;
                Err(why(&e))
            }
        }
    }

    /// One pass: marks decisions the owner wrote about, telling Cataly once each, and brings
    /// messages that are not up to date up to date, each at most once a minute after a failure.
    async fn pass(&self) {
        let mut held = self.lock.lock().await;
        let open = match self.all().await {
            Ok((open, _)) => open,
            Err(e) => {
                log::warn("decisions not read", &[("error", &e)]);
                return;
            }
        };
        if open.is_empty() {
            return;
        }
        let config = self.config();
        let now = now_ms();
        for mut d in open {
            if d.replied_ms.is_none() {
                let (watch, since) = (d.watch.clone(), d.asked_ms);
                let wrote = self
                    .store
                    .read(move |r| r.owner_wrote_since("discord", &watch, since))
                    .await;
                match wrote {
                    Ok(Some(at)) => {
                        if !self.replied(&mut d, at).await {
                            continue;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => log::warn("decision answers not read", &[("error", &e)]),
                }
            }
            if !(d.stale || d.doubt) || held.get(&d.key).is_some_and(|at| *at > now) {
                continue;
            }
            let shown = match board(&config, self.rest(&config)).await {
                Ok((rest, channel)) => self.show(&rest, channel, &mut d, config.hub.language).await,
                Err(e) => Err(e),
            };
            match shown {
                Ok(()) => {
                    held.remove(&d.key);
                }
                Err(e) => {
                    if !held.contains_key(&d.key) {
                        log::warn(
                            "decision message not updated; tried again in a minute",
                            &[("decision", &d.key), ("error", &e)],
                        );
                    }
                    held.insert(d.key.clone(), now + RETRY_MS);
                }
            }
        }
    }

    /// Tells Cataly the owner wrote where `d` was asked, then marks it; `false` when the event could
    /// not be recorded (tried again at the next pass).
    async fn replied(&self, d: &mut Decision, at: i64) -> bool {
        let room = d.watch.first().map_or("", String::as_str);
        let emit = Emit::new(EventKind::DecisionReplied, Severity::Info, false, &d.key)
            .with("key", &d.key)
            .with("title", &d.title)
            .with("room", format!("discord:{room}"))
            .with("at", crate::jobs::instant_text(at));
        if let Err(e) = self.jobs.hub_event(emit).await {
            log::warn(
                "decision answer not told; tried again",
                &[("decision", &d.key), ("error", &e)],
            );
            return false;
        }
        d.replied_ms = Some(at);
        d.stale = true;
        if let Err(e) = self.save(d).await {
            log::warn("decision answer not kept", &[("error", &e)]);
        }
        true
    }

    /// Passes every [`EVERY`] until the hub stops.
    pub(crate) async fn run(
        self: Arc<Self>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), String> {
        loop {
            if *stop.borrow() {
                return Ok(());
            }
            self.pass().await;
            tokio::select! {
                () = tokio::time::sleep(EVERY) => {}
                _ = stop.changed() => return Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision() -> Decision {
        Decision {
            key: "db-choice".into(),
            title: "Which database".into(),
            summary: "SQLite or Postgres for the new service".into(),
            message: "discord:100000000000000010/100000000000000020".into(),
            link: "https://discord.com/channels/9/100000000000000010/100000000000000020".into(),
            watch: vec!["100000000000000010".into(), "100000000000000020".into()],
            opened_ms: 1_800_000_000_000,
            asked_ms: 1_800_000_000_000,
            replied_ms: None,
            channel: None,
            posted: None,
            doubt: false,
            stale: true,
            creates: 0,
        }
    }

    #[test]
    fn the_message_shows_title_summary_link_and_how_long_it_waits() {
        let mut d = decision();
        assert_eq!(
            d.body(Language::English),
            "⏳ **Which database**\nSQLite or Postgres for the new service\n\
             → https://discord.com/channels/9/100000000000000010/100000000000000020\n\
             -# db-choice · waiting since <t:1800000000:R>"
        );
        d.replied_ms = Some(1_800_000_060_000);
        assert_eq!(
            d.body(Language::Korean),
            "⏳ **Which database**\nSQLite or Postgres for the new service\n\
             → https://discord.com/channels/9/100000000000000010/100000000000000020\n\
             💬 질문한 곳에 새 글 <t:1800000060:R>\n\
             -# db-choice · <t:1800000000:R>부터 대기"
        );
        assert!(d.body(Language::Korean).contains(&d.mark()));
    }

    #[test]
    fn the_panel_counts_open_decisions_only_with_the_board_on() {
        use crate::jobs::ops::render::{People, people_value};
        let mut p = People::default();
        let off = people_value(&p, Some(1), Language::English);
        assert!(off.ends_with("Unanswered messages 1"), "{off}");
        p.decisions = Some(2);
        let on = people_value(&p, Some(1), Language::Korean);
        assert!(on.ends_with("답 안 한 메시지 1 · 결정 대기 2"), "{on}");
        let on = people_value(&p, Some(1), Language::English);
        assert!(
            on.ends_with("Unanswered messages 1 · Open decisions 2"),
            "{on}"
        );
    }

    #[test]
    fn keys_are_short_plain_names() {
        assert_eq!(
            key_of(&json!({ "key": "pr-12.v2_a" })).unwrap(),
            "pr-12.v2_a"
        );
        for bad in [
            json!({}),
            json!({ "key": "" }),
            json!({ "key": "a b" }),
            json!({ "key": "a/b" }),
        ] {
            assert!(key_of(&bad).is_err(), "{bad}");
        }
        assert!(key_of(&json!({ "key": "k".repeat(65) })).is_err());
    }
}
