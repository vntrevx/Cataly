//! The decisions board (`[decisions]`): one Discord room where Cataly keeps one message per
//! decision the owner still has to make. Cataly's tool opens a decision (`decision.open`: a key, a
//! title, a short summary and the message it links), opening it again under its key edits the same
//! message, and closing it (`decision.close`) deletes the message, so the room shows exactly the
//! open ones.
//!
//! Decisions are kept in the store as coordination documents of kind [`DECISION`], so they outlive
//! the hub. The store, not the room, is the record: a message deleted by hand is posted again at
//! the decision's next change, and closing a decision whose message is gone just forgets it. A
//! create is marked before it is sent; one whose outcome is unknown is looked for among the bot's
//! messages in the room (by the decision's key on their last line), read back to when it was sent,
//! before another create, and a history that cannot be read, or not that far back, is never taken
//! for absence.
//!
//! A decision is never closed by the hub. When the owner writes where it was asked (the room
//! `decision.open` names, and the thread started from the linked message), the hub marks its
//! message and tells Cataly once with a quiet `decision.replied` event: whether his words settle it
//! is Cataly's call. With the board off, the kept decisions are left as they are: not watched,
//! changed or deleted.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, OwnedMutexGuard, watch};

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
/// Discord's message limit, in UTF-16 units.
const MESSAGE_MAX: usize = 2000;
/// How often the hub looks for the owner's answers and posts what could not be posted.
const EVERY: Duration = Duration::from_secs(15);
/// A post that failed is not tried again by the hub before this.
const RETRY_MS: i64 = 60_000;
/// A history page, and the pages searched for a create in doubt before it stays in doubt.
const PAGE: u8 = 100;
const PAGES: usize = 20;
/// How far Discord's clock may be behind this machine's when the history is searched.
const SKEW_MS: i64 = 300_000;

/// One open decision as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Decision {
    key: String,
    title: String,
    summary: String,
    /// The message it links, as `discord:<room>/<message>`.
    message: String,
    link: String,
    /// Rooms where an owner message written after `asked_ms` marks it answered.
    watch: Vec<String>,
    /// When it was first opened: the board shows it waiting since then.
    opened_ms: i64,
    /// When it was last opened or changed: only owner messages written later answer it.
    asked_ms: i64,
    /// When the owner first wrote where it was asked, after `asked_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replied_ms: Option<i64>,
    /// The room its message is in, and the message; `None` before the first post.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    posted: Option<String>,
    /// A create was sent at `tried_ms` whose outcome is not known yet.
    #[serde(default)]
    doubt: bool,
    /// The bot account that sent the last create: a create in doubt is looked for only among its
    /// messages, so another account holds it rather than posting it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bot: Option<String>,
    #[serde(default)]
    tried_ms: i64,
    /// The message does not show the decision as stored yet.
    #[serde(default)]
    stale: bool,
    /// Creates confirmed absent so far: the next one takes a fresh nonce.
    #[serde(default)]
    creates: u32,
    /// Times it was opened: with `opened_ms`, which asking a `decision.replied` event is for.
    #[serde(default)]
    asks: u32,
}

impl Decision {
    /// Which asking of the decision this is, as its `decision.replied` event names it.
    fn ask(&self) -> String {
        format!("{}.{}", self.opened_ms, self.asks)
    }

    /// The start of the last line, by which a message of the decision is found again.
    fn mark(&self) -> String {
        format!("-# {} · ", self.key)
    }

    /// Whether `content` is a message of this decision: its last line names the key.
    fn shown_by(&self, content: &str) -> bool {
        content
            .rsplit('\n')
            .next()
            .is_some_and(|last| last.starts_with(&self.mark()))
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
        out.push('\n');
        out.push_str(&self.mark());
        let _ = match lang {
            Language::Korean => write!(out, "<t:{}:R>부터 대기", secs(self.opened_ms)),
            Language::English => write!(out, "waiting since <t:{}:R>", secs(self.opened_ms)),
        };
        out
    }

    /// Whether every message it may come to show fits in one Discord message: marked answered, in
    /// either language.
    fn fits(&self) -> bool {
        let marked = Self {
            replied_ms: Some(self.asked_ms),
            ..self.clone()
        };
        [Language::Korean, Language::English]
            .iter()
            .all(|lang| marked.body(*lang).encode_utf16().count() <= MESSAGE_MAX)
    }
}

/// A decision key: 1 to 64 letters, digits, `-`, `_` or `.`, and nothing that reads as a secret,
/// as the key is shown on the board as it is.
fn key_of(input: &Value) -> Result<String, String> {
    let key = p::KEY.text(input).unwrap_or_default();
    let valid = !key.is_empty()
        && key.len() <= 64
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if !valid {
        return Err("key: 1 to 64 letters, digits, '-', '_' or '.'".into());
    }
    if crate::sys::secrets::mask(key) != key {
        return Err("key: it reads as a secret; choose a plain name".into());
    }
    Ok(key.to_string())
}

/// A Discord room or message ID from a citation.
fn snowflake(text: &str, what: &str) -> Result<Snowflake, String> {
    Snowflake::parse(text).ok_or_else(|| format!("{what}: '{text}' is not a Discord ID"))
}

/// The first of the owner's messages `(room, message)` written after `since_ms`, by the time in its
/// ID, as `(room, written at)`.
fn first_answer(messages: &[(String, String)], since_ms: i64) -> Option<(String, i64)> {
    messages
        .iter()
        .filter_map(|(room, message)| {
            let at = Snowflake::parse(message)?.sent_ms();
            (at > since_ms).then(|| (room.clone(), at))
        })
        .min_by_key(|(_, at)| *at)
}

/// The message a decision links and the rooms where it was asked.
struct Linked {
    room: Snowflake,
    message: Snowflake,
    watch: Vec<String>,
}

/// `message` and `room` of `decision.open`: where it was asked is the room named, else the
/// message's room, and the thread started from the message, which takes the message's ID.
fn linked(input: &Value) -> Result<Linked, String> {
    let cited = p::MESSAGE.need(input, 400, true)?;
    let (relay, room, message) = super::owner::cited(cited.trim())
        .ok_or("message: the message the decision links, as discord:<room>/<message>")?;
    if relay != "discord" {
        return Err("message: the decisions board links Discord messages only".into());
    }
    let (room, message) = (snowflake(room, "message")?, snowflake(message, "message")?);
    let asked = match p::ROOM.text(input) {
        Some(named) => {
            let place = named.strip_prefix("discord:").ok_or(
                "room: where you asked it, as discord:<room>; only Discord rooms are watched",
            )?;
            snowflake(place, "room")?
        }
        None => room,
    };
    let mut watch = vec![asked.to_string()];
    if asked != message {
        watch.push(message.to_string());
    }
    Ok(Linked {
        room,
        message,
        watch,
    })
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

/// The `[outgoing]` checks on a board message, before anything is sent.
fn outgoing(config: &Config, content: &str) -> Result<(), String> {
    crate::relay::text::check(content, &config.outgoing)
        .map_err(|e| format!("refused by [outgoing]: {e}"))
}

/// A failed step: `closed` when Discord refused the room itself (gone, or no access), so the
/// message there cannot be reached; `gone` when the room no longer exists, so neither can it be
/// there.
struct Failed {
    closed: bool,
    gone: bool,
    why: String,
}

impl From<RestError> for Failed {
    fn from(e: RestError) -> Self {
        Self {
            closed: e.closed() && !e.archived(),
            gone: e.unknown_channel(),
            why: why(&e),
        }
    }
}

impl From<String> for Failed {
    fn from(why: String) -> Self {
        Self {
            closed: false,
            gone: false,
            why,
        }
    }
}

/// Deletes a message; one already gone counts as deleted, an archived thread is opened first.
async fn remove(rest: &Rest, channel: Snowflake, message: &str) -> Result<(), Failed> {
    let message = snowflake(message, "decision message")?;
    let mut result = rest.delete(channel, message).await;
    if result.as_ref().is_err_and(RestError::archived) {
        rest.unarchive(channel).await?;
        result = rest.delete(channel, message).await;
    }
    match result {
        Err(e) if e.unknown_message() => Ok(()),
        other => other.map_err(Failed::from),
    }
}

/// Replaces a message's content; an archived thread is opened first.
async fn edit(
    rest: &Rest,
    channel: Snowflake,
    message: Snowflake,
    content: &str,
) -> Result<(), RestError> {
    let body = json!({ "content": content });
    match rest.edit(channel, message, body.clone()).await {
        Err(e) if e.archived() => {
            rest.unarchive(channel).await?;
            rest.edit(channel, message, body).await
        }
        other => other,
    }
}

/// The open decisions and the task that marks the owner's answers.
pub(crate) struct Decisions {
    jobs: Jobs,
    store: Store,
    /// One writer per decision: every change of one holds its key's lock.
    keys: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Held while a new decision is counted and saved, so at most [`OPEN_MAX`] are open.
    adding: Mutex<()>,
    /// Decisions whose message failed to post: not tried again by the hub before the time, and why.
    retry: StdMutex<HashMap<String, (i64, String)>>,
    /// The last reason the owner's answers could not be read, logged once.
    trouble: StdMutex<Option<String>>,
}

impl Decisions {
    pub(crate) fn new(jobs: Jobs, store: Store) -> Arc<Self> {
        Arc::new(Self {
            jobs,
            store,
            keys: StdMutex::new(HashMap::new()),
            adding: Mutex::new(()),
            retry: StdMutex::new(HashMap::new()),
            trouble: StdMutex::new(None),
        })
    }

    fn config(&self) -> Arc<Config> {
        Arc::clone(&self.jobs.ctx().config.borrow())
    }

    fn rest(&self, config: &Config) -> Result<Arc<Rest>, String> {
        self.jobs
            .ctx()
            .discord(config)
            .map_err(|e| format!("decisions: Discord is not set up: {e}"))
    }

    /// The board's room and a Discord client, or why there is none.
    async fn board(&self, config: &Config) -> Result<(Arc<Rest>, Snowflake), String> {
        let Some(dest) = config.decisions.as_deref() else {
            return Err(
                "the decisions board is off: the owner turns it on with [decisions] destination \
                 in config.toml"
                    .into(),
            );
        };
        let Some(Destination::Discord { channel }) = config.destination(dest) else {
            return Err(format!("decisions: '{dest}' is not a Discord destination"));
        };
        let rest = self.rest(config)?;
        let channel = rest.resolve(&channel).await?;
        Ok((rest, channel))
    }

    /// The lock of one decision's key. Locks no one holds or waits for are dropped as another is
    /// taken: a lock is shared only under the map's own lock, so none is dropped while in use.
    async fn key_lock(&self, key: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
            keys.retain(|_, lock| Arc::strong_count(lock) > 1);
            Arc::clone(keys.entry(key.to_string()).or_default())
        };
        lock.lock_owned().await
    }

    fn retry(&self) -> std::sync::MutexGuard<'_, HashMap<String, (i64, String)>> {
        self.retry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a failed post: tried again a minute from now, or at the next pass for a create in
    /// doubt Cataly just sent (looking for it only reads), its reason logged once.
    fn failed(&self, key: &str, why: &str, wait: bool) {
        let due = if wait { now_ms() + RETRY_MS } else { 0 };
        let first = self
            .retry()
            .insert(key.to_string(), (due, why.to_string()))
            .is_none();
        if first {
            log::warn(
                "decision message not up to date; tried again in a minute",
                &[("decision", &key), ("error", &why)],
            );
        }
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
            .map_err(|e| format!("decision {key} not closed: {e}"))?;
        self.retry().remove(key);
        Ok(())
    }

    /// The open decisions in the order they were opened, and those that no longer parse.
    async fn all(&self) -> Result<(Vec<Decision>, Vec<String>), String> {
        let (mut open, damaged) = docs::all::<Decision>(&self.store, DECISION)
            .await
            .map_err(|e| format!("decisions not read: {e}"))?;
        open.sort_by(|(a, _), (b, _)| (a.opened_ms, &a.key).cmp(&(b.opened_ms, &b.key)));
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
        let (open, damaged) = self.all().await?;
        let mut out = String::new();
        if self.config().decisions.is_none() {
            out.push_str(
                "the decisions board is off ([decisions] destination is not set); kept decisions \
                 are left as they are\n",
            );
        }
        if open.is_empty() {
            out.push_str("no open decisions");
        }
        let retry = self.retry().clone();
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
            if let Some((_, why)) = retry.get(&d.key) {
                let _ = write!(out, "; last try: {}", one_line(why, 200));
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
        const NOTHING: &str = "nothing was kept; open it again";
        let key = key_of(input)?;
        let mask = |t: &str| crate::sys::secrets::mask(t).into_owned();
        // Masked whole before it is cut, so no part of a secret is left.
        let title = one_line(&mask(p::TITLE.need(input, 400, true)?), TITLE_MAX);
        let summary = p::TEXT.need(input, SUMMARY_MAX * 4, false)?.trim();
        if summary.is_empty() || summary.chars().count() > SUMMARY_MAX {
            return Err(format!("text: 1 to {SUMMARY_MAX} characters"));
        }
        let linked = linked(input)?;
        // The config is read under the decision's lock, so a reload meanwhile is seen.
        let _held = self.key_lock(&key).await;
        let config = self.config();
        let (rest, channel) = self
            .board(&config)
            .await
            .map_err(|e| format!("{e}; {NOTHING}"))?;
        // The link names the server of the message's own room; a direct message has none.
        let guild = rest
            .channel(linked.room)
            .await
            .map_err(|e| format!("message: its room could not be read ({}); {NOTHING}", e.why))?
            .get("guild_id")
            .and_then(Value::as_str)
            .unwrap_or("@me")
            .to_string();
        let link = format!(
            "https://discord.com/channels/{guild}/{}/{}",
            linked.room, linked.message
        );
        let prior = self.get(&key).await?;
        let now = now_ms();
        let mut d = Decision {
            key: key.clone(),
            title,
            summary: mask(summary),
            message: format!("discord:{}/{}", linked.room, linked.message),
            link,
            watch: linked.watch,
            opened_ms: prior.as_ref().map_or(now, |p| p.opened_ms),
            asked_ms: now,
            replied_ms: None,
            channel: prior.as_ref().and_then(|p| p.channel.clone()),
            posted: prior.as_ref().and_then(|p| p.posted.clone()),
            doubt: prior.as_ref().is_some_and(|p| p.doubt),
            bot: prior.as_ref().and_then(|p| p.bot.clone()),
            tried_ms: prior.as_ref().map_or(0, |p| p.tried_ms),
            stale: true,
            creates: prior.as_ref().map_or(0, |p| p.creates),
            asks: prior.as_ref().map_or(0, |p| p.asks).saturating_add(1),
        };
        if !d.fits() {
            return Err("the title and text are too long for one Discord message".into());
        }
        // As it shows now and once marked answered.
        let marked = Decision {
            replied_ms: Some(now),
            ..d.clone()
        };
        for shown in [&d, &marked] {
            outgoing(&config, &shown.body(config.hub.language))?;
        }
        if prior.is_none() {
            let _adding = self.adding.lock().await;
            let (open, _) = self.all().await?;
            if open.len() >= OPEN_MAX {
                return Err(format!(
                    "at most {OPEN_MAX} open decisions; close one with decision.close"
                ));
            }
            self.save(&d).await?;
        } else {
            self.save(&d).await?;
        }
        self.retry().remove(&key);
        let verb = if prior.is_some() { "updated" } else { "opened" };
        match self.show(&rest, channel, &mut d, &config).await {
            Ok(()) => Ok(format!(
                "decision {key} {verb} on the board; close it with decision.close once the owner \
                 has decided"
            )),
            Err(e) => {
                self.failed(&key, &e, !d.doubt);
                Err(format!(
                    "decision {key} {verb} and kept, but its board message is not up to date: {e}. \
                     Cataly tries again within a minute; nothing to repeat"
                ))
            }
        }
    }

    /// `decision.close`: deletes its message and forgets it.
    async fn close(&self, input: &Value) -> Result<String, String> {
        let key = key_of(input)?;
        let _held = self.key_lock(&key).await;
        let config = self.config();
        let id = key.clone();
        let doc = self
            .store
            .read(move |r| r.coord(DECISION, &id))
            .await
            .map_err(|e| format!("decision {key} not closed: {e}"))?
            .ok_or_else(|| format!("no open decision {key}: decisions lists the open ones"))?;
        if config.decisions.is_none() {
            return Err(format!(
                "the decisions board is off ([decisions] destination is not set): decision {key} \
                 and its message are left as they are"
            ));
        }
        let d = match serde_json::from_str::<Decision>(&doc.body) {
            Ok(d) => d,
            // A record that no longer parses is forgotten; its message, if any, stays.
            Err(e) => {
                self.forget(&key).await?;
                return Ok(format!(
                    "decision {key} closed; its record was damaged ({e}), so its board message, if \
                     any, was left for you to delete"
                ));
            }
        };
        let mut note = String::new();
        if let Some(channel) = d.channel.as_deref() {
            let rest = self.rest(&config)?;
            let channel = snowflake(channel, "decision room")?;
            let gone = match self.message_of(&rest, channel, &d).await {
                Ok(None) => Ok(()),
                Ok(Some(message)) => remove(&rest, channel, &message).await,
                Err(e) => Err(e),
            };
            match gone {
                Ok(()) => {}
                Err(Failed {
                    closed: true, why, ..
                }) => {
                    let _ = write!(
                        note,
                        "; its board room could not be reached ({why}), so its message, if it is \
                         still there, is left for you to delete"
                    );
                }
                Err(Failed { why, .. }) => {
                    return Err(format!(
                        "decision {key} is still open: its board message was not deleted: {why}"
                    ));
                }
            }
        }
        self.forget(&key).await?;
        Ok(format!(
            "decision {key} closed and taken off the board{note}"
        ))
    }

    /// The decision's message in `channel`: the one posted, or for a create in doubt the one found.
    async fn message_of(
        &self,
        rest: &Rest,
        channel: Snowflake,
        d: &Decision,
    ) -> Result<Option<String>, Failed> {
        if d.doubt {
            self.find(rest, channel, d).await
        } else {
            Ok(d.posted.clone())
        }
    }

    /// The decision's message among the bot's messages in `channel`, read back to when its create
    /// in doubt was sent; `Err` when the history could not be read, or not that far back, which
    /// never counts as absence.
    async fn find(
        &self,
        rest: &Rest,
        channel: Snowflake,
        d: &Decision,
    ) -> Result<Option<String>, Failed> {
        let bot = rest.bot_id().await?;
        if let Some(sent) = d.bot.as_deref().filter(|sent| *sent != bot.to_string()) {
            // Its post may be there under the other account, which this one cannot tell: held
            // rather than taken for absence, like a room the bot may not reach.
            return Err(Failed {
                closed: true,
                gone: false,
                why: format!(
                    "its post in doubt was sent by another bot account ({sent}), not this one \
                     ({bot}); it is held, and closing it leaves that post, if any, to you"
                ),
            });
        }
        let floor = d.tried_ms - SKEW_MS;
        let mut before = None;
        for _ in 0..PAGES {
            let page = rest.messages(channel, before, PAGE).await?;
            // Without Read Message History, Discord answers an empty page.
            if page.is_empty() {
                rest.history_readable(channel).await?;
            }
            let mut oldest = None;
            for m in &page {
                // A page it cannot tell apart is never taken for absence.
                let unclear =
                    || Failed::from("the decisions room's history is unclear".to_string());
                let id = m
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(Snowflake::parse)
                    .ok_or_else(unclear)?;
                let author = m
                    .pointer("/author/id")
                    .and_then(Value::as_str)
                    .and_then(Snowflake::parse)
                    .ok_or_else(unclear)?;
                oldest = Some(id);
                if author != bot {
                    continue;
                }
                let content = m
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(unclear)?;
                // An older message of the same key (left by a close whose room could not be
                // reached) is as good: it is edited to show this one.
                if d.shown_by(content) {
                    return Ok(Some(id.to_string()));
                }
            }
            match oldest {
                Some(oldest) if page.len() == usize::from(PAGE) && oldest.sent_ms() >= floor => {
                    before = Some(oldest);
                }
                _ => return Ok(None),
            }
        }
        Err(Failed::from(format!(
            "its post in doubt was not found in the room's last {} messages; looked for again",
            PAGES * usize::from(PAGE)
        )))
    }

    /// Brings the decision's message in `channel` up to date: moves it from another room, finds a
    /// create in doubt, edits it, or (absent or deleted by hand) creates it. Saves each step. The
    /// message is checked against `[outgoing]` before anything is sent.
    async fn show(
        &self,
        rest: &Rest,
        channel: Snowflake,
        d: &mut Decision,
        config: &Config,
    ) -> Result<(), String> {
        let content = d.body(config.hub.language);
        outgoing(config, &content)?;
        let here = channel.to_string();
        if let Some(old) = d.channel.clone().filter(|c| *c != here) {
            // The board moved: the message in the old room goes first. A room that no longer
            // exists has none; one the bot may not reach holds the move, so no message is lost.
            let old_room = snowflake(&old, "decision room")?;
            let gone = match self.message_of(rest, old_room, d).await {
                Ok(None) => Ok(()),
                Ok(Some(m)) => remove(rest, old_room, &m).await,
                Err(e) => Err(e),
            };
            match gone {
                Ok(()) | Err(Failed { gone: true, .. }) => {}
                Err(Failed { why, .. }) => {
                    return Err(format!(
                        "its message in the board's previous room {old} could not be deleted \
                         ({why}); it moves once that room can be reached, or close it"
                    ));
                }
            }
            d.channel = None;
            d.posted = None;
            d.doubt = false;
            // A fresh nonce: going back to a room within Discord's nonce window must not get the
            // message deleted there before.
            d.creates = d.creates.saturating_add(1);
            self.save(d).await?;
        }
        if d.doubt {
            match self.find(rest, channel, d).await {
                Ok(Some(found)) => d.posted = Some(found),
                Ok(None) => d.creates = d.creates.saturating_add(1),
                Err(e) => return Err(e.why),
            }
            d.doubt = false;
            self.save(d).await?;
        }
        if let Some(posted) = d.posted.clone() {
            match edit(
                rest,
                channel,
                snowflake(&posted, "decision message")?,
                &content,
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
        d.bot = Some(rest.bot_id().await?.to_string());
        d.doubt = true;
        d.tried_ms = now_ms();
        self.save(d).await?;
        // A nonce of its own per room: Discord may answer a nonce with the same author's earlier
        // message, wherever it is.
        let seed = format!("decision:{}:{}:{}:{channel}", d.key, d.opened_ms, d.creates);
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

    /// One pass with the board on: marks decisions the owner answered, telling Cataly once each,
    /// and brings messages that are not up to date up to date, at most once a minute after a
    /// failure.
    async fn pass(&self) {
        if self.config().decisions.is_none() {
            return;
        }
        let open = match self.all().await {
            Ok((open, _)) => open,
            Err(e) => return self.trouble(Some(e)),
        };
        for listed in open {
            let _held = self.key_lock(&listed.key).await;
            // The config as it is now: a reload while an earlier decision was posted counts.
            let config = self.config();
            if config.decisions.is_none() {
                return;
            }
            // Read again under its lock: it may have changed or closed meanwhile.
            let mut d = match self.get(&listed.key).await {
                Ok(Some(d)) => d,
                Ok(None) => continue,
                Err(e) => {
                    self.trouble(Some(e));
                    continue;
                }
            };
            if d.replied_ms.is_none() {
                let (watch, since) = (d.watch.clone(), d.asked_ms);
                let read = self
                    .store
                    .read(move |r| r.owner_messages_since("discord", &watch, since))
                    .await;
                match read {
                    Ok(messages) => {
                        self.trouble(None);
                        if let Some((room, at)) = first_answer(&messages, d.asked_ms) {
                            self.replied(&mut d, &room, at).await;
                        }
                    }
                    Err(e) => self.trouble(Some(e.to_string())),
                }
            }
            let due = self
                .retry()
                .get(&d.key)
                .is_none_or(|(at, _)| *at <= now_ms());
            if !(d.stale || d.doubt) || !due {
                continue;
            }
            let shown = match self.board(&config).await {
                Ok((rest, channel)) => self.show(&rest, channel, &mut d, &config).await,
                Err(e) => Err(e),
            };
            match shown {
                Ok(()) => {
                    self.retry().remove(&d.key);
                }
                Err(e) => self.failed(&d.key, &e, true),
            }
        }
    }

    /// Logs why the owner's answers could not be read, once per reason.
    fn trouble(&self, why: Option<String>) {
        let mut last = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(e) = why.as_ref().filter(|w| last.as_ref() != Some(*w)) {
            log::warn("decision answers not read", &[("error", e)]);
        }
        *last = why;
    }

    /// Tells Cataly the owner wrote in `room` where `d` was asked, unless an earlier pass did, then
    /// marks it; a failed event is tried again at the next pass.
    async fn replied(&self, d: &mut Decision, room: &str, at: i64) {
        let (key, ask) = (d.key.clone(), d.ask());
        let told = self.store.read(move |r| r.decision_told(&key, &ask)).await;
        match told {
            Ok(true) => {}
            Ok(false) => {
                let emit = Emit::new(EventKind::DecisionReplied, Severity::Info, false, &d.key)
                    .with("key", &d.key)
                    .with("ask", d.ask())
                    .with("title", &d.title)
                    .with("room", format!("discord:{room}"))
                    .with("at", crate::jobs::instant_text(at));
                if let Err(e) = self.jobs.hub_event(emit).await {
                    return self.trouble(Some(format!("decision answer not told: {e}")));
                }
            }
            Err(e) => return self.trouble(Some(e.to_string())),
        }
        d.replied_ms = Some(at);
        d.stale = true;
        if let Err(e) = self.save(d).await {
            self.trouble(Some(e));
        }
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
            bot: None,
            tried_ms: 0,
            stale: true,
            creates: 0,
            asks: 1,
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
    }

    #[test]
    fn a_message_is_the_decisions_only_by_its_last_line() {
        let d = decision();
        assert!(d.shown_by(&d.body(Language::Korean)));
        assert!(d.shown_by(&d.body(Language::English)));
        // A later reply quoting the board, or naming the key on another line, is not it.
        let quoted = format!("> {}", d.body(Language::Korean).replace('\n', "\n> "));
        assert!(!d.shown_by(&quoted));
        assert!(!d.shown_by("-# db-choice · waiting\nand more below"));
        let other = Decision {
            key: "db".into(),
            ..decision()
        };
        assert!(!other.shown_by(&d.body(Language::English)));
    }

    #[test]
    fn a_decision_fits_only_with_room_for_the_answer_line() {
        let mut d = decision();
        d.link = format!(
            "https://discord.com/channels/{0}/{0}/{0}",
            "100000000000000020"
        );
        d.key = "db".into();
        d.title = "Pick a database".into();
        // Fits as opened (1970 units in Korean), not once marked answered.
        d.summary = "😀".repeat(915);
        assert!(d.body(Language::Korean).encode_utf16().count() <= MESSAGE_MAX);
        assert!(!d.fits());
        d.summary = "😀".repeat(890);
        assert!(d.fits());
    }

    #[test]
    fn an_answer_is_a_message_written_after_the_question() {
        let asked = 1_800_000_000_000;
        let id_at = |ms: i64| Snowflake::at_ms(ms).to_string();
        let messages = vec![
            // Written before it was asked, handed on after: not an answer.
            ("10".to_string(), id_at(asked - 60_000)),
            ("20".to_string(), id_at(asked + 9_000)),
            ("10".to_string(), id_at(asked + 5_000)),
            ("10".to_string(), "not-an-id".to_string()),
        ];
        let (room, at) = first_answer(&messages, asked).unwrap();
        assert_eq!(room, "10");
        assert!((asked + 4_000..=asked + 5_000).contains(&at), "{at}");
        assert_eq!(first_answer(&messages[..1], asked), None);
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
            json!({ "key": "k".repeat(65) }),
        ] {
            assert!(key_of(&bad).is_err(), "{bad}");
        }
        let token = format!("ghp_{}", "A1b2C3d4E5".repeat(4).get(..36).unwrap());
        let refused = key_of(&json!({ "key": token })).unwrap_err();
        assert!(
            refused.contains("reads as a secret") && !refused.contains(&token),
            "{refused}"
        );
    }
}
