//! The owner's Bot Hub bots as lanes. A task Cataly gives a bot runs in Bot Hub instead of OMP, and
//! its whole conversation is a Discord thread (`relay::discord::bots`). Cataly uses bots as it uses
//! its own work sessions: it opens a task, reads the answer, asks again, brings in another bot or
//! closes it on the owner's request. The owner reads along; what he writes in a bot's thread, or in
//! its channel to start a task, goes straight to the bot.
//!
//! Each request is a turn (`turns`). Its stage is stored before the next step and its ID names the
//! job in Bot Hub, so a restart goes on where it was and a request never runs twice.

mod peer;
mod turns;
mod words;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, Notify, OnceCell, watch};

use super::{Caller, Lanes, Opening, ThreadStatus, docs, evidence, record};
use crate::config::session::{Bothub, LaneThreads};
use crate::config::{Config, Language};
use crate::host::{Runtime, inbox};
use crate::hub::owner;
use crate::jobs::Stream;
use crate::jobs::ops::status::LeadState;
use crate::jobs::ops::work::Line;
use crate::log;
use crate::params as p;
use crate::relay::discord::Snowflake;
use crate::relay::discord::bots::{BotRooms, Mark, NAME_MAX, Server};
use crate::relay::{Inbound, text};
use crate::store::Store;
use crate::store::lanes::LaneWrite;
use crate::store::lead::OwnerAdmission;
use crate::sys::{now_ms, secrets};
use peer::Failure;
use words::{
    address, calls, category_name, channel_topic, fits, needs_owner, plain_name, title_of,
};

/// Document kinds of `store::coord`: a bot's channel, the category they share, and one task.
pub(crate) const HOME: &str = "bot";
pub(crate) const CATEGORY: &str = "bot_category";
pub(crate) const TASK: &str = "bot_task";
/// The key of the only [`CATEGORY`].
const BOTHUB: &str = "bothub";
/// What Cataly keeps of a thread for later requests; the thread itself keeps everything.
const SAID_BYTES: usize = 128 * 1024;
const OWNER: &str = "owner";
const CATALY: &str = "cataly";
/// The outcome of the ops panel's Stop on a bot's task.
pub(crate) const STOPPED: &str = "the bot's request was stopped";

/// A bot's channel on Discord. It carries the bot's name, so renaming it renames the bot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Home {
    bot: String,
    /// What the owner calls the bot, once he has said so to Cataly or on Discord.
    name: Option<String>,
    channel: Option<String>,
    /// No longer watched, but previously admitted work may still address these channels.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    previous: BTreeSet<String>,
    /// The channel's name as Discord wrote it. Another one there now is the owner's.
    shown: Option<String>,
    /// What the owner writes in the channel from this instant on is for the bot.
    since_ms: i64,
    /// Only an unanswered create lets us recover a channel by anything but its saved ID.
    creating: Option<Creating>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Creating {
    category: String,
    name: String,
    topic: String,
    after: i64,
    until_ms: i64,
}

/// The category the bots' channels are made in. The owner may rename or move it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Category {
    id: String,
}

/// Why the owner is in a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Guest {
    /// The bot is blocked by something only he can lift; he leaves once it answers again.
    Called,
    /// Cataly asked him in.
    Asked,
    /// He writes there himself.
    Talking,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Waiting,
    /// Exactly what the bot is told, kept until Bot Hub has it: a repeat must not differ.
    Ready {
        prompt: String,
    },
    Asked {
        job: String,
        at_ms: i64,
    },
    Answered {
        text: String,
        problem: Option<String>,
        seconds: i64,
        delivery: Option<crate::relay::discord::bots::Delivery>,
    },
}

/// One bot's part in a request.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Turn {
    id: String,
    queued_ms: i64,
    round: u32,
    bot: String,
    /// Everyone who answers this request, in order.
    with: Vec<String>,
    /// The owner's message it answers; none when Cataly asked.
    message: Option<String>,
    text: String,
    /// The request is in the thread.
    shown: bool,
    /// Cataly's message that shows it there.
    #[serde(default)]
    post: Option<String>,
    /// Keep part boundaries even when the owner renames a bot during a post.
    post_head: Option<String>,
    /// First unconfirmed part and the start of its nonce window, if in doubt.
    #[serde(default)]
    post_part: usize,
    post_attempted_ms: Option<i64>,
    /// The kinds of wait already announced for this turn, across restarts.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    waits: BTreeSet<String>,
    /// Cataly has heard what its request got.
    #[serde(default)]
    told: bool,
    stage: Stage,
}

impl Turn {
    /// The message that asked, the owner's or Cataly's.
    fn request(&self) -> Option<&str> {
        self.message.as_deref().or(self.post.as_deref())
    }
}

/// One message of the thread.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Said {
    /// [`OWNER`], [`CATALY`] or a bot.
    by: String,
    round: u32,
    text: String,
    at_ms: i64,
    /// A request rather than an answer.
    asked: bool,
    /// Its message in Discord, once there is one.
    message: Option<String>,
    /// No answer: `text` is Bot Hub's code for why.
    failed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Task {
    key: String,
    title: String,
    /// The bot whose channel holds the thread; the owner's messages there are for it.
    bot: String,
    channel: String,
    /// The thread, which has the ID of the channel message it starts from.
    thread: String,
    made: bool,
    /// Cataly opened it and closes it; otherwise it is a conversation the owner started.
    cataly: bool,
    opened_ms: i64,
    touched_ms: i64,
    closed: bool,
    rounds: u32,
    asked: u32,
    turns: VecDeque<Turn>,
    said: Vec<Said>,
    /// What the channel message shows.
    mark: Option<Mark>,
    guest: Option<Guest>,
    /// A later speaker cannot lift another bot's hold.
    problems: BTreeMap<String, String>,
}

impl Task {
    fn new(key: String, title: &str, bot: &str, channel: &str, thread: String) -> Self {
        let now = now_ms();
        Self {
            key,
            title: title.to_string(),
            bot: bot.to_string(),
            channel: channel.to_string(),
            thread,
            made: false,
            cataly: false,
            opened_ms: now,
            touched_ms: now,
            closed: false,
            rounds: 0,
            asked: 0,
            turns: VecDeque::new(),
            said: Vec::new(),
            mark: None,
            guest: None,
            problems: BTreeMap::new(),
        }
    }

    /// Adds one request, which `bots` answer in this order, each reading those before.
    fn ask(&mut self, bots: &[String], text: &str, message: Option<&str>) {
        self.rounds += 1;
        self.closed = false;
        self.touched_ms = now_ms();
        for (place, bot) in bots.iter().enumerate() {
            self.asked += 1;
            self.turns.push_back(Turn {
                id: format!("{}.{}.{}", self.key, self.opened_ms, self.asked),
                queued_ms: self.touched_ms,
                round: self.rounds,
                bot: bot.clone(),
                with: bots.to_vec(),
                message: message.map(str::to_string),
                text: text.to_string(),
                shown: place > 0 || message.is_some(),
                post: None,
                post_head: None,
                post_part: 0,
                post_attempted_ms: None,
                waits: BTreeSet::new(),
                told: false,
                stage: Stage::Waiting,
            });
        }
    }

    fn heard(&self, message: &str) -> bool {
        let turns = self.turns.iter().map(|t| t.message.as_deref());
        let said = self.said.iter().map(|s| s.message.as_deref());
        turns.chain(said).any(|m| m == Some(message))
    }

    /// The message in the thread that asked in this round; none when the thread starts from it.
    fn request(&self, round: u32) -> Option<&str> {
        let said = self.said.iter().filter(|s| s.asked && s.round == round);
        let turns = self.turns.iter().filter(|t| t.round == round);
        said.filter_map(|s| s.message.as_deref())
            .chain(turns.filter_map(Turn::request))
            .find(|m| *m != self.thread)
    }

    /// The last message known of what was said so far.
    fn newest(&self) -> &str {
        let said = self.said.iter().filter_map(|s| s.message.as_deref());
        said.max_by_key(|m| Snowflake::parse(m))
            .unwrap_or(&self.thread)
    }

    /// Keeps the newest words within [`SAID_BYTES`], and all of this round, whose answers Cataly
    /// hears together at its end.
    fn remember(&mut self, said: Said) {
        let round = said.round;
        self.said.push(said);
        let mut kept = 0;
        let from = self.said.iter().rposition(|s| {
            kept += s.text.len();
            kept > SAID_BYTES && s.round != round
        });
        if let Some(from) = from {
            self.said.drain(..=from);
        }
    }

    fn first(&mut self, id: &str) -> Option<&mut Turn> {
        self.turns.front_mut().filter(|t| t.id == id)
    }

    fn problem(&self) -> Option<&str> {
        self.problems
            .values()
            .find(|code| needs_owner(code))
            .or_else(|| self.problems.values().next())
            .map(String::as_str)
    }

    /// Where it stands; `None` while nothing is under way and nobody is needed.
    fn status(&self) -> Option<ThreadStatus> {
        if self.closed {
            Some(ThreadStatus::Done)
        } else if !self.turns.is_empty() {
            Some(ThreadStatus::Working)
        } else if self.problem().is_some_and(needs_owner) {
            Some(ThreadStatus::NeedsYou)
        } else {
            None
        }
    }
}

/// One of the bots' rooms, as the owner's message found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Room {
    Task {
        key: String,
        bot: String,
    },
    /// The bot's channel, or a thread in it that is no task yet.
    Channel {
        bot: String,
        channel: String,
        thread: Option<String>,
    },
}

impl Room {
    fn bot(&self) -> &str {
        match self {
            Self::Task { bot, .. } | Self::Channel { bot, .. } => bot,
        }
    }
}

/// Each speaker gets the request and the ordered list, and costs one dispatch. Bound one
/// request, not the number of requests in a thread.
fn speakers(count: usize) -> Result<(), String> {
    const MAX: usize = 8;
    if count > MAX {
        return Err(format!(
            "bots: name at most {MAX} speakers per request, including repeats"
        ));
    }
    Ok(())
}

fn request_id<'a>(param: &p::Param, input: &'a Value) -> Result<Option<&'a str>, String> {
    if param.raw(input).is_none() {
        return Ok(None);
    }
    let id = param.some(input)?;
    if !inbox::valid_request_id(id) {
        return Err(format!("{} is not a valid request ID", param.name()));
    }
    Ok(Some(id))
}

/// A stored task as the index knows it.
struct Known {
    version: i64,
    bot: String,
    title: String,
    channel: String,
    status: Option<ThreadStatus>,
    round: u32,
    cataly: bool,
    opened_ms: i64,
}

/// The stored tasks and rooms in short, so that neither a message nor the ops panel reads them all.
#[derive(Default)]
struct Index {
    tasks: HashMap<String, Known>,
    /// Thread -> the key of its task.
    threads: HashMap<String, String>,
    /// By bot.
    homes: HashMap<String, Home>,
    category: Option<String>,
}

impl Index {
    /// Takes a task as stored at `version`; one that comes late changes nothing.
    fn task(&mut self, task: &Task, version: i64) {
        let known = self.tasks.get(&task.key);
        if known.is_some_and(|known| known.version >= version) {
            return;
        }
        self.threads.insert(task.thread.clone(), task.key.clone());
        self.tasks.insert(
            task.key.clone(),
            Known {
                version,
                bot: task.bot.clone(),
                title: task.title.clone(),
                channel: task.channel.clone(),
                status: task.status(),
                round: task.rounds,
                cataly: task.cataly,
                opened_ms: task.opened_ms,
            },
        );
    }

    /// Takes a bot's channel as stored; `true` when the channel is new here.
    fn home(&mut self, home: &Home) -> bool {
        let before = self.homes.insert(home.bot.clone(), home.clone());
        home.channel.is_some() && before.is_none_or(|b| b.channel != home.channel)
    }

    /// The bot whose channel this is.
    fn home_of(&self, channel: &str) -> Option<&Home> {
        self.homes
            .values()
            .find(|home| home.channel.as_deref() == Some(channel))
    }
}

fn lock(index: &Mutex<Index>) -> MutexGuard<'_, Index> {
    index.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct Bots {
    config: watch::Receiver<Arc<Config>>,
    store: Store,
    /// Woken for an event stored together with a task.
    stream: Stream,
    rooms: BotRooms,
    index: OnceCell<Mutex<Index>>,
    /// Make rooms one at a time. Keep the category name and last ID before an unanswered create.
    making: AsyncMutex<Option<(String, i64)>>,
    /// A stop and an answer commit in order for one task, independently of all others.
    posting: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    wake: Notify,
    /// Tells the Discord intake that a bot's channel is new.
    pub(crate) channel_added: Notify,
}

impl Bots {
    pub(crate) fn new(
        config: watch::Receiver<Arc<Config>>,
        store: Store,
        stream: Stream,
        rooms: BotRooms,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            store,
            stream,
            rooms,
            index: OnceCell::new(),
            making: AsyncMutex::new(None),
            posting: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            channel_added: Notify::new(),
        })
    }

    /// Opting in and registering are both required, even to recover old requests.
    pub(crate) fn configured(config: &Config) -> Option<&Bothub> {
        let bothub = config.lead.as_ref()?.bothub.as_ref()?;
        peer::authorization(bothub).ok()?;
        Some(bothub)
    }

    pub(crate) fn bind(
        &self,
        config: &Config,
        bothub: &Bothub,
        rest: Arc<crate::relay::discord::Rest>,
        writer: watch::Receiver<()>,
    ) -> crate::relay::discord::bots::Active<'_> {
        self.rooms.bind(&config.discord, bothub, rest, writer)
    }

    fn bothub(&self) -> Result<Bothub, String> {
        self.rooms
            .binding(&self.config.borrow())
            .map(|b| b.bothub.clone())
            .ok_or_else(|| "Bot Hub needs registration and a running Discord intake".into())
    }

    pub(crate) fn ready(&self) -> bool {
        self.rooms.binding(&self.config.borrow()).is_some()
    }

    /// A lead tool or a turn that outlives intake must drain before Discord reset commits.
    pub(crate) fn writer(&self) -> Option<watch::Receiver<()>> {
        Some(self.rooms.binding(&self.config.borrow())?.writer.clone())
    }

    fn language(&self) -> Language {
        self.config.borrow().hub.language
    }

    /// The `[outgoing]` checks, as on everything that Cataly posts.
    fn allowed(&self, words: &str) -> Result<(), String> {
        text::check(words, &self.config.borrow().outgoing)
            .map_err(|e| format!("refused by the outgoing text checks: {e}"))
    }

    async fn index(&self) -> Result<&Mutex<Index>, String> {
        self.index
            .get_or_try_init(|| async { self.read_store(true).await.map(Mutex::new) })
            .await
    }

    async fn read_store(&self, active: bool) -> Result<Index, String> {
        let (homes, damaged) = docs::all::<Home>(&self.store, HOME).await?;
        let (mut index, more) = if active {
            let category = docs::get::<Category>(&self.store, CATEGORY, BOTHUB).await?;
            let index = Index {
                category: category.map(|(category, _)| category.id),
                ..Index::default()
            };
            docs::fold(&self.store, TASK, index, |index, task, version| {
                index.task(&task, version);
            })
            .await?
        } else {
            // Even with Bot Hub off, an earlier Discord reply can still be pending.
            (Index::default(), Vec::new())
        };
        for error in damaged.iter().chain(&more) {
            log::warn("bot record not read", &[("error", &error)]);
        }
        for (home, _) in &homes {
            index.home(home);
        }
        Ok(index)
    }

    /// Re-read on every bind: an online Discord reset may have removed the old rooms and tasks.
    pub(crate) async fn load(&self, active: bool) -> Result<(), String> {
        *self.making.lock().await = None;
        let stored = self.read_store(active).await?;
        let index = self.index.get_or_init(|| async { Mutex::default() }).await;
        *lock(index) = stored;
        Ok(())
    }

    /// The bots' channels, for the Discord intake to watch.
    pub(crate) fn channels(&self) -> Vec<Snowflake> {
        self.index.get().map_or_else(Vec::new, |index| {
            let index = lock(index);
            index
                .homes
                .values()
                .filter_map(|home| Snowflake::parse(home.channel.as_deref()?))
                .collect()
        })
    }

    /// Since when (ms) the owner's messages in a bot's channel are for it.
    pub(crate) fn since(&self, channel: Snowflake) -> Option<i64> {
        let index = lock(self.index.get()?);
        index.home_of(&channel.to_string()).map(|h| h.since_ms)
    }

    /// What the owner calls the bot; until he names it, its name in Bot Hub.
    fn name(&self, bot: &str) -> String {
        let named = self
            .index
            .get()
            .and_then(|index| lock(index).homes.get(bot)?.name.clone());
        named
            .or_else(|| peer::given_name(&self.bothub().ok()?, bot))
            .filter(|name| self.allowed(name).is_ok())
            .unwrap_or_else(|| plain_name(bot))
    }

    fn names(&self, bots: &[String]) -> String {
        let names: Vec<String> = bots.iter().map(|b| self.name(b)).collect();
        names.join(", ")
    }

    async fn task(&self, key: &str) -> Result<Option<Task>, String> {
        let stored = docs::get::<Task>(&self.store, TASK, key).await?;
        Ok(stored.map(|(task, _)| task))
    }

    /// Stores a task over the version it was read at, and wakes its runner.
    async fn store_task(&self, task: &Task, read_at: i64) -> Result<(), String> {
        self.store_with(task, read_at, None).await
    }

    /// [`Self::store_task`] with its companion record, both or neither.
    async fn store_with(
        &self,
        task: &Task,
        read_at: i64,
        also: Option<docs::Also>,
    ) -> Result<(), String> {
        let told = matches!(also, Some(docs::Also::Notice(_)));
        let version =
            docs::put_with(&self.store, TASK, &task.key, task, Some(read_at), also).await?;
        if told {
            self.stream.wake_after_commit();
        }
        lock(self.index().await?).task(task, version);
        self.wake.notify_one();
        Ok(())
    }

    /// Changes a stored task, again from the start when another change came first.
    async fn change<T>(
        &self,
        key: &str,
        f: impl FnMut(&mut Task) -> T,
    ) -> Result<(Task, T), String> {
        self.change_with(key, None, f).await
    }

    /// [`Self::change`] with a companion record, both or neither.
    async fn change_with<T>(
        &self,
        key: &str,
        also: Option<docs::Also>,
        mut f: impl FnMut(&mut Task) -> T,
    ) -> Result<(Task, T), String> {
        loop {
            let (mut task, version) = docs::get::<Task>(&self.store, TASK, key)
                .await?
                .ok_or_else(|| format!("no bot task {key}"))?;
            let out = f(&mut task);
            match self.store_with(&task, version, also.clone()).await {
                Ok(()) => return Ok((task, out)),
                Err(e) if e == docs::MOVED => {}
                Err(e) => return Err(e),
            }
        }
    }

    // What Cataly asks for.

    /// One `work.*` operation on a bot's task; `None` when it is about an OMP work session.
    pub(super) async fn call<R: Runtime>(
        &self,
        lanes: &Lanes<R>,
        caller: &Caller,
        op: &str,
        input: &Value,
    ) -> Option<Result<Value, String>> {
        if let Some(value) = p::BOTS.raw(input)
            && !value.as_array().is_some_and(|names| {
                !names.is_empty()
                    && names
                        .iter()
                        .all(|n| n.as_str().is_some_and(|s| !s.trim().is_empty()))
            })
        {
            return Some(Err("bots: give a list of one or more bot names".into()));
        }
        if op == "bots" {
            return Some(self.list(input).await);
        }
        let named = p::BOTS.raw(input).is_some();
        if named && op == "open" {
            return Some(self.open(lanes, input).await);
        }
        if named && op != "send" {
            return Some(Err("bots is for work.bots, work.open or work.send".into()));
        }
        let Some(key) = p::KEY.text(input) else {
            return named.then(|| Err("key is required".into()));
        };
        let task = match self.task(key).await {
            Ok(task) => task,
            Err(e) => return Some(Err(e)),
        };
        let Some(task) = task else {
            return named.then(|| Err(format!("{key} is no bot's task; start one with work.open")));
        };
        Some(match op {
            "status" => Ok(json!([self.view(&task)])),
            "read" => Ok(self.read(&task, p::COUNT.uint(input))),
            "send" => self.send(&task, input).await,
            "invite" => self.invite(&task, p::TEXT.text(input)).await,
            "dismiss" => self.dismiss(&task).await,
            "stop" | "close" => self.end(caller, input, &task, op).await,
            "open" => Err(format!(
                "{key} is already a bot's task; go on with work.send"
            )),
            other => Err(format!(
                "work.{other} is for OMP work sessions; a bot's task takes work.send, work.read, \
                 work.status, work.invite, work.dismiss, work.stop and work.close"
            )),
        })
    }

    /// The bots Bot Hub lets Cataly use. With one bot and a name, that bot gets the name first.
    async fn list(&self, input: &Value) -> Result<Value, String> {
        let bothub = self.bothub()?;
        let routes = peer::routes(&bothub).await.map_err(|e| e.why())?;
        let _making = self.making.lock().await;
        if p::NAME.text(input).is_some() {
            let name = p::NAME.need(input, NAME_MAX, true)?;
            let names = p::BOTS.list(input);
            let [who] = names.as_slice() else {
                return Err("bots: give the one bot this name is for".into());
            };
            let known: Vec<_> = routes.keys().cloned().collect();
            self.rename(&known, who, name).await?;
        } else if let Err(e) = self.read_names().await {
            // Listing the bots still works while Discord is away.
            log::debug("bot names not read from Discord", &[("error", &e)]);
        }
        let homes = lock(self.index().await?).homes.clone();
        let bots = routes.iter().map(|(bot, route)| {
            let channel = homes.get(bot).and_then(|home| home.channel.as_ref());
            json!({
                "bot": bot, "name": self.name(bot), "on": route.configured,
                "paused": route.paused, "waiting": route.queued, "running": route.in_flight,
                "asked_in_5h": route.dispatches_5h, "limit_in_5h": route.limit(),
                "channel": channel.map(|c| format!("discord:{c}")),
            })
        });
        Ok(Value::Array(bots.collect()))
    }

    /// The bots Bot Hub lets Cataly ask; while it is away, those Cataly has used before, whose
    /// requests wait until it is back.
    async fn known(&self) -> Result<Vec<String>, String> {
        match peer::routes(&self.bothub()?).await {
            Ok(routes) => Ok(routes.into_keys().collect()),
            Err(refused @ Failure::Refused(_)) => Err(refused.why()),
            Err(_) => Ok(lock(self.index().await?).homes.keys().cloned().collect()),
        }
    }

    /// The one among `known` that `word` means: by its Bot Hub name, else by what the owner calls it.
    fn find(&self, known: &[String], word: &str) -> Option<String> {
        if let Some(bot) = known
            .iter()
            .find(|bot| *bot == word)
            .or_else(|| known.iter().filter(|bot| calls(word, bot)).min())
        {
            return Some(bot.clone());
        }
        let mut matches = known.iter().filter(|bot| calls(word, &self.name(bot)));
        let bot = matches.next()?;
        matches.next().is_none().then(|| bot.clone())
    }

    /// The Bot Hub names of the bots Cataly means by `names`.
    async fn called(&self, names: &[String]) -> Result<Vec<String>, String> {
        if names.is_empty() {
            return Err("bots: name at least one, as work.bots lists them".into());
        }
        speakers(names.len())?;
        let known = self.known().await?;
        if names.iter().all(|n| known.contains(n)) {
            return Ok(names.to_vec());
        }
        let _making = self.making.lock().await;
        self.read_names().await?;
        names
            .iter()
            .map(|n| {
                self.find(&known, n).ok_or_else(|| {
                    let all: Vec<String> = known
                        .iter()
                        .map(|b| format!("{} ({b})", self.name(b)))
                        .collect();
                    format!("no bot called {n}; there are: {}", all.join(", "))
                })
            })
            .collect()
    }

    async fn home(&self, bot: &str) -> Result<(Home, i64), String> {
        let stored = docs::get::<Home>(&self.store, HOME, bot).await?;
        Ok(stored.unwrap_or_else(|| {
            let home = Home {
                bot: bot.to_string(),
                ..Home::default()
            };
            (home, 0)
        }))
    }

    /// Stores a bot's channel over the version it was read at; only under [`Self::making`].
    async fn store_home(&self, home: &Home, read_at: i64) -> Result<(), String> {
        docs::put(&self.store, HOME, &home.bot, home, Some(read_at)).await?;
        if lock(self.index().await?).home(home) {
            self.channel_added.notify_one();
        }
        Ok(())
    }

    async fn rename(&self, known: &[String], who: &str, name: &str) -> Result<(), String> {
        self.allowed(name)?;
        self.read_names().await?;
        let bot = self
            .find(known, who)
            .ok_or_else(|| format!("no bot called {who}"))?;
        if let Some(other) = known
            .iter()
            .find(|other| **other != bot && (calls(name, other) || calls(name, &self.name(other))))
        {
            return Err(format!("the bot {other} already goes by {name}"));
        }
        let (mut home, version) = self.home(&bot).await?;
        if let Some(channel) = &home.channel {
            match self.rooms.rename(channel, name).await {
                Ok(shown) => home.shown = Some(shown),
                Err(e) if e.unknown_channel() => {}
                Err(e) => return Err(format!("its Discord channel: {}", e.why)),
            }
        }
        home.name = Some(name.to_string());
        self.store_home(&home, version).await
    }

    /// Takes over the names the owner gave by renaming channels on Discord.
    async fn reread_names(&self) -> Result<(), String> {
        let _making = self.making.lock().await;
        self.read_names().await
    }

    /// Under `making`, decide every change from the same listing, including swaps. Discord's
    /// spelling only replaces the owner's when the channel name actually changed.
    async fn read_names(&self) -> Result<(), String> {
        if self.channels().is_empty() {
            return Ok(());
        }
        let server = self.rooms.server().await?;
        let (homes, _) = docs::all::<Home>(&self.store, HOME).await?;
        let current = |h: &Home| h.channel.as_deref().and_then(|c| server.name(c));
        for (home, version) in &homes {
            let Some(now) = current(home).filter(|n| home.shown.as_deref() != Some(*n)) else {
                continue;
            };
            let taken = homes.iter().any(|(other, _)| {
                other.bot != home.bot
                    && (calls(now, &other.bot)
                        || current(other)
                            .or(other.name.as_deref())
                            .is_some_and(|n| calls(now, n)))
            });
            let mut changed = home.clone();
            changed.name = (!taken && self.allowed(now).is_ok()).then(|| now.to_string());
            changed.shown = changed.name.clone();
            if &changed != home {
                self.store_home(&changed, *version).await?;
            }
        }
        Ok(())
    }

    /// Gives every bot that Bot Hub lets Cataly use its channel, so that the owner finds them all in
    /// one place. A channel he deleted stays away until its bot is given work.
    async fn arrange(&self) -> Result<(), String> {
        let Ok(bothub) = self.bothub() else {
            return Ok(());
        };
        let Ok(routes) = peer::routes(&bothub).await else {
            return Ok(());
        };
        let mut all = Ok(());
        for (bot, _) in routes.iter().filter(|(_, route)| route.configured) {
            if self.home(bot).await?.0.channel.is_none()
                && let Err(e) = self.place(bot).await
            {
                all = Err(e);
            }
        }
        all
    }

    /// The bot's channel, made when it has none or Discord has it no more.
    async fn place(&self, bot: &str) -> Result<String, String> {
        let mut making = self.making.lock().await;
        let server = self.rooms.server().await?;
        let (mut home, version) = self.home(bot).await?;
        if let Some(channel) = home.channel.take_if(|c| server.name(c).is_some()) {
            return Ok(channel);
        }
        let category = self.category(&server, &mut making).await?;
        let (name, topic) = (self.name(bot), channel_topic(self.language()));
        self.allowed(&name)?;
        let index = self.index().await?;
        let pending = home.creating.take();
        let lost = pending.as_ref().and_then(|attempt| {
            if attempt.category != category || attempt.name != name || attempt.topic != topic {
                return None;
            }
            let made = server.channel(attempt.after, &category, &name, topic)?;
            (made.since_ms <= attempt.until_ms && lock(index).home_of(&made.id).is_none())
                .then_some(made)
        });
        let made = match lost {
            Some(made) => made,
            None => match self.rooms.channel(&server, &category, &name, topic).await {
                Ok(made) => made,
                Err(e) => {
                    home.creating = e.uncertain.then(|| Creating {
                        category,
                        name,
                        topic: topic.into(),
                        after: server.newest,
                        until_ms: now_ms(),
                    });
                    if home.creating != pending {
                        self.store_home(&home, version).await?;
                    }
                    return Err(e.why);
                }
            },
        };
        if let Some(old) = home.channel.replace(made.id.clone()) {
            home.previous.insert(old);
            home.previous.retain(|id| server.contains(id));
        }
        home.shown = Some(made.name);
        home.since_ms = made.since_ms;
        self.store_home(&home, version).await?;
        Ok(made.id)
    }

    /// The category for the bots' channels, made when there is none.
    async fn category(
        &self,
        server: &Server,
        before: &mut Option<(String, i64)>,
    ) -> Result<String, String> {
        let stored = docs::get::<Category>(&self.store, CATEGORY, BOTHUB).await?;
        let read_at = stored.as_ref().map_or(0, |(_, version)| *version);
        if let Some((known, _)) = stored
            && server.name(&known.id).is_some()
        {
            return Ok(known.id);
        }
        let name = category_name(self.language());
        let lost = before
            .take()
            .and_then(|(called, after)| server.category(after, &called));
        let id = match lost {
            Some(lost) => lost,
            None => self.rooms.category(server, name).await.map_err(|e| {
                if e.uncertain {
                    *before = Some((name.into(), server.newest));
                }
                e.why
            })?,
        };
        let made = Category { id: id.clone() };
        docs::put(&self.store, CATEGORY, BOTHUB, &made, Some(read_at)).await?;
        lock(self.index().await?).category = Some(id.clone());
        Ok(id)
    }

    async fn open<R: Runtime>(&self, lanes: &Lanes<R>, input: &Value) -> Result<Value, String> {
        let key = p::KEY.some(input)?;
        if let Some(why) = record::key_error(key) {
            return Err(why);
        }
        let _opening = Opening::enter(&lanes.opening, key)?;
        let id = request_id(&p::REQUEST_ID, input)?;
        let _request = id
            .map(|id| Opening::enter(&lanes.open_requests, id))
            .transpose()?;
        let title = &*secrets::mask(p::TITLE.need(input, NAME_MAX, true)?);
        self.allowed(title)?;
        let text = self.brief(p::REQUEST.some(input)?)?;
        let names = p::BOTS.list(input);
        // Reset owns these opens, not every past use of the same work key.
        let digest = inbox::digest("bot.open", &json!([key, title, names, text]).to_string());
        let digest = format!("bot:{digest}");
        if let Some(id) = id
            && let Some(result) = lanes.replayed_open(id.into(), &digest, false).await?
        {
            return Ok(result);
        }
        self.check_open(key, None).await?;
        if self.work_key(key).await? {
            return Err(format!("the key {key} is already used by a work session"));
        }
        let bots = self.called(&names).await?;
        let first = bots.first().ok_or("bots: name at least one")?;
        let cataly = match self.language() {
            Language::Korean => "카탈리",
            Language::English => "Cataly",
        };
        let card = format!("**{title}**\n-# {cataly} → {}", self.names(&bots));
        self.allowed(&card)?;
        let channel = self.place(first).await?;
        lanes.remember_open_id(id, &digest, key).await?;
        let seed = format!("bot-task:{key}:{}", now_ms());
        let card = self
            .rooms
            .say(&channel, &card, &seed, None)
            .await
            .map_err(|e| format!("no thread for the task: {}", e.why))?;
        let mut task = Task::new(key.to_string(), title, first, &channel, card);
        task.cataly = true;
        task.ask(&bots, &text, None);
        self.store_task(&task, 0).await?;
        if let Some(id) = id {
            self.store
                .lanes(LaneWrite::DedupeOutcome {
                    request_id: id.into(),
                    key: key.into(),
                    outcome: "started".into(),
                })
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(json!({
            "key": key, "outcome": "started", "bots": self.names(&bots),
            "thread": format!("discord:{}", task.thread),
        }))
    }

    /// Only an explicit brief can cross from Cataly's workspace into a public thread.
    fn brief(&self, text: &str) -> Result<String, String> {
        let text = secrets::mask(text).into_owned();
        fits(&text)?;
        self.allowed(&text)?;
        Ok(text)
    }

    /// One key never names both an OMP work session and a bot's task.
    async fn work_key(&self, key: &str) -> Result<bool, String> {
        let wanted = key.to_string();
        self.store
            .read(move |r| {
                Ok(r.lane(&wanted)?.is_some() || r.coord(docs::QUEUED, &wanted)?.is_some())
            })
            .await
            .map_err(|e| e.to_string())
    }

    async fn send(&self, task: &Task, input: &Value) -> Result<Value, String> {
        let text = self.brief(p::TEXT.some(input)?)?;
        let named = p::BOTS.list(input);
        let id = request_id(&p::ID, input)?;
        let bots = if named.is_empty() {
            vec![task.bot.clone()]
        } else {
            self.called(&named).await?
        };
        if let Some(id) = id {
            let target = format!("bot:{}", task.key);
            let digest = inbox::digest("bot.send", &json!([named, text]).to_string());
            // Read the receipt after the task. A racing admission changes its version too.
            loop {
                let (mut current, version) = docs::get::<Task>(&self.store, TASK, &task.key)
                    .await?
                    .ok_or_else(|| format!("no bot task {}", task.key))?;
                let (to, rid) = (target.clone(), id.to_string());
                if let Some(saved) = self
                    .store
                    .read(move |r| r.receipt(&to, &rid))
                    .await
                    .map_err(|e| e.to_string())?
                {
                    if saved.digest != digest {
                        return Err("this request ID was used with different text or bots".into());
                    }
                    return Ok(json!(format!("message {id} earlier: Duplicate")));
                }
                current.ask(&bots, &text, None);
                let receipt = docs::Also::Receipt {
                    target: target.clone(),
                    request_id: id.into(),
                    digest: digest.clone(),
                };
                match self.store_with(&current, version, Some(receipt)).await {
                    Err(e) if e == docs::MOVED => continue,
                    result => result?,
                }
                break;
            }
        } else {
            self.change(&task.key, |t| t.ask(&bots, &text, None))
                .await?;
        }
        Ok(json!(format!("sent to {}", self.names(&bots))))
    }

    /// Brings the owner into the thread, then says there what for, so that he is notified of it.
    async fn invite(&self, task: &Task, text: Option<&str>) -> Result<Value, String> {
        if !task.made {
            return Err("its thread is still being made; try again in a moment".into());
        }
        text.map_or(Ok(()), |text| self.allowed(text))?;
        self.rooms.invite(&task.thread).await.map_err(|e| e.why)?;
        self.change(&task.key, |t| t.guest = Some(Guest::Asked))
            .await?;
        if let Some(text) = text {
            let seed = format!("bot-invite:{}:{}", task.key, now_ms());
            self.rooms
                .say(&task.thread, &secrets::mask(text), &seed, None)
                .await
                .map_err(|e| format!("he is in the thread, but the text is not: {}", e.why))?;
        }
        Ok(json!("the owner is in the thread"))
    }

    async fn dismiss(&self, task: &Task) -> Result<Value, String> {
        self.rooms.dismiss(&task.thread).await.map_err(|e| e.why)?;
        self.change(&task.key, |t| t.guest = None).await?;
        Ok(json!("the owner is out of the thread"))
    }

    /// Drops the turns that have not ended and what the task was held up by; returns the task after
    /// that. What came after a stop was `sent` stays.
    async fn stop(
        &self,
        key: &str,
        sent: Option<i64>,
        close: bool,
        owner: Option<OwnerAdmission>,
    ) -> Result<Task, String> {
        let _posting = super::turn_lock(&self.posting, key).lock_owned().await;
        let (task, dropped) = self
            .change_with(key, owner.map(docs::Also::Owner), |t| {
                let count = t
                    .turns
                    .iter()
                    .take_while(|turn| sent.is_none_or(|at| turn.queued_ms <= at))
                    .count();
                if count > 0 || sent.is_none_or(|at| t.touched_ms <= at) {
                    t.touched_ms = now_ms();
                    t.problems.clear();
                }
                if close {
                    t.closed = true;
                    t.guest = None;
                }
                // Only the front turn can have started a job or marked its request.
                t.turns.drain(..count).next()
            })
            .await?;
        let Some(turn) = dropped else {
            return Ok(task);
        };
        if let Stage::Asked { job, .. } = &turn.stage {
            self.withdraw(job).await;
        }
        // The post can be stored on the turn before prepare records it in the conversation.
        let asked = task.request(turn.round).or(turn.post.as_deref());
        if let Some(message) = asked.filter(|m| *m != task.thread) {
            self.show(&task.thread, message, None, Some(Mark::Working))
                .await;
        }
        if task.turns.is_empty() {
            self.show_card(key, None).await;
        }
        Ok(task)
    }

    async fn end(
        &self,
        caller: &Caller,
        input: &Value,
        task: &Task,
        op: &str,
    ) -> Result<Value, String> {
        let owner = if *caller == Caller::Lead {
            let word = owner::lifecycle_word(&self.store, input, &task.key).await?;
            Some(word.admission(&format!("work.{op}:{}", task.key)))
        } else {
            None
        };
        // Its thread can have been made since it was read.
        let task = self.stop(&task.key, None, op == "close", owner).await?;
        if op == "stop" {
            return Ok(json!("stopped"));
        }
        self.show_card(&task.key, Some(Mark::Done)).await;
        if task.made
            && let Err(e) = self.rooms.dismiss(&task.thread).await
        {
            log::info(
                "owner still in a closed bot thread",
                &[("task", &task.key), ("error", &e.why)],
            );
        }
        Ok(json!("closed"))
    }

    /// The ops panel's Stop; `None` when `key` is no bot's task.
    pub(super) async fn press_stop(
        &self,
        key: &str,
        run: Option<&str>,
    ) -> Option<Result<String, String>> {
        let _writer = self.writer()?;
        match self.task(key).await {
            Ok(None) => None,
            Ok(Some(task)) => {
                let current = format!("{}.{}", task.opened_ms, task.rounds);
                if run.is_some_and(|id| id != current) {
                    return Some(Err("this button belongs to an earlier request".into()));
                }
                Some(
                    self.stop(key, Some(task.touched_ms), false, None)
                        .await
                        .map(|_| STOPPED.into()),
                )
            }
            Err(e) => Some(Err(e)),
        }
    }

    /// The bots' tasks as `work.status` lists them: what is under way, what needs the owner and
    /// what Cataly has yet to close. With `all`, also closed tasks and the owner's own quiet ones.
    pub(super) async fn status(&self, key: Option<&str>, all: bool) -> Result<Vec<Value>, String> {
        if !self.ready() {
            return Ok(Vec::new());
        }
        if let Some(key) = key {
            return Ok(self.task(key).await?.iter().map(|t| self.view(t)).collect());
        }
        let mut listed: Vec<(i64, String)> = lock(self.index().await?)
            .tasks
            .iter()
            .filter(|(_, t)| match t.status {
                Some(ThreadStatus::Done) => all,
                Some(_) => true,
                None => all || t.cataly,
            })
            .map(|(key, t)| (t.opened_ms, key.clone()))
            .collect();
        listed.sort_unstable();
        let mut out = Vec::with_capacity(listed.len());
        for (_, key) in listed {
            if let Some(task) = self.task(&key).await? {
                out.push(self.view(&task));
            }
        }
        Ok(out)
    }

    /// The tasks the ops panel and voice list: those under way and those that need the owner.
    pub(super) async fn lines(&self) -> Result<Vec<Line>, String> {
        if !self.ready() {
            return Ok(Vec::new());
        }
        let mut lines: Vec<(i64, String, Line)> = lock(self.index().await?)
            .tasks
            .iter()
            .filter_map(|(key, t)| {
                let status = t.status.filter(|s| *s != ThreadStatus::Done)?;
                let line = Line {
                    key: key.clone(),
                    run: format!("{}.{}", t.opened_ms, t.round),
                    title: t.title.clone(),
                    status,
                    todo_counts: None,
                    context_percent: None,
                };
                Some((t.opened_ms, t.bot.clone(), line))
            })
            .collect();
        lines.sort_by(|a, b| (a.0, &a.2.key).cmp(&(b.0, &b.2.key)));
        Ok(lines
            .into_iter()
            .map(|(_, bot, mut line)| {
                line.title = format!("{}: {}", self.name(&bot), line.title);
                line
            })
            .collect())
    }

    fn view(&self, task: &Task) -> Value {
        let language = self.language();
        let status = task.status();
        let state = match status {
            Some(ThreadStatus::Working) => "running",
            Some(ThreadStatus::NeedsYou) => "held",
            Some(ThreadStatus::Done) => "closed",
            None => "idle",
        };
        let word = status.map_or(LeadState::Idle.word(language), |s| s.word(language));
        let last = task.said.last().map(|s| {
            json!({ "from": self.speaker(&s.by), "text": evidence::cut(&evidence::display(&s.text), 120) })
        });
        json!({
            "key": task.key, "title": task.title, "summary": format!("{} · {word}", task.title),
            "bot": self.name(&task.bot), "thread": format!("discord:{}", task.thread), "state": state,
            "waiting": task.turns.len(), "problem": task.problem(), "problems": task.problems,
            "owner_in_thread": task.guest.is_some(), "last": last,
            "opened_ms": task.opened_ms, "touched_ms": task.touched_ms,
        })
    }

    fn read(&self, task: &Task, count: Option<u64>) -> Value {
        let count = count
            .and_then(|c| usize::try_from(c).ok())
            .unwrap_or(super::READ_DEFAULT);
        // The current round can exceed the history limit. Leave room for JSON escaping on the wire.
        let mut left = SAID_BYTES;
        let mut recent: Vec<_> = task
            .said
            .iter()
            .rev()
            .take(count.min(super::READ_MAX))
            .map_while(|s| {
                let text = words::clip(&s.text, left);
                if text.is_empty() {
                    return None;
                }
                left -= text.len();
                Some(json!({ "from": self.speaker(&s.by), "text": text, "at_ms": s.at_ms }))
            })
            .collect();
        recent.reverse();
        Value::Array(recent)
    }

    fn speaker(&self, by: &str) -> String {
        match by {
            OWNER => OWNER.into(),
            CATALY => "Cataly".into(),
            bot => self.name(bot),
        }
    }

    // What the owner writes.

    /// A task keeps its thread when the surrounding channel changes its review assignment.
    pub(crate) fn owns_thread(&self, room: &str) -> bool {
        self.ready()
            && self
                .index
                .get()
                .is_some_and(|index| lock(index).threads.contains_key(room))
    }

    /// Checks under the work-session opening lock, also held when opening a bot task.
    pub(super) async fn check_open(&self, key: &str, thread: Option<&str>) -> Result<(), String> {
        // Disabling Bot Hub suspends delivery, not ownership of the key or thread.
        let room = thread.and_then(|t| t.strip_prefix("discord:"));
        if !self.ready() {
            let wanted = key.to_string();
            let room = room.map(str::to_string);
            let reserved = self
                .store
                .read(move |r| r.bot_reservation(&wanted, room.as_deref()))
                .await
                .map_err(|e| e.to_string())?;
            return if let Some(target) = reserved {
                Err(format!("{target} is reserved by a bot task"))
            } else {
                Ok(())
            };
        }
        let index = lock(self.index().await?);
        if index.tasks.contains_key(key) {
            return Err(format!(
                "{key} is already a bot's task; go on with work.send"
            ));
        }
        if let Some(room) = room
            && let Some(task) = index.threads.get(room)
        {
            return Err(format!("discord:{room} belongs to bot task {task}"));
        }
        Ok(())
    }

    /// Intake loads the index before watching the bots' rooms. A failed Discord lookup
    /// must not turn a known room into an ordinary one.
    pub(crate) fn room(&self, room: &str, parent: Option<&str>) -> Option<Room> {
        let index = lock(self.index.get()?);
        if let Some(key) = index.threads.get(room) {
            return Some(Room::Task {
                key: key.clone(),
                bot: index.tasks.get(key)?.bot.clone(),
            });
        }
        let (home, channel, thread) = match index.home_of(room) {
            Some(home) => (home, room, None),
            None => (index.home_of(parent?)?, parent?, Some(room.to_string())),
        };
        Some(Room::Channel {
            bot: home.bot.clone(),
            channel: channel.to_string(),
            thread,
        })
    }

    /// The same audience check as for a bot's answer. A lasting refusal or a
    /// disabled connection ends delivery; a temporary failure leaves it pending.
    pub(crate) async fn check_room(&self, room: &str) -> Result<(), (bool, String)> {
        self.rooms
            .destination(room)
            .await
            .map(drop)
            .map_err(|e| (e.lasting() || !self.ready(), e.why))
    }

    /// Retired rooms need the same checks as currently watched ones.
    pub(crate) fn has_rooms(&self) -> bool {
        self.index
            .get()
            .is_some_and(|index| !lock(index).homes.is_empty())
    }

    /// Replacing a channel changes intake, not the audience of a pending reply.
    fn guarded_channel(&self, channel: &str) -> bool {
        self.index.get().is_some_and(|index| {
            lock(index).homes.values().any(|home| {
                home.channel.as_deref() == Some(channel) || home.previous.contains(channel)
            })
        })
    }

    /// A work thread shares its parent channel's audience, even before intake has
    /// saved a position for it. Only the parent ID is stable, not its permissions.
    pub(crate) async fn check_lane(&self, channel: Option<Snowflake>) -> Result<(), String> {
        // A recovered lane can post before Discord intake loads the bots.
        if self.index.get().is_none() && Self::configured(&self.config.borrow()).is_none() {
            return Ok(());
        }
        if lock(self.index().await?).homes.is_empty() {
            return Ok(());
        }
        let at = channel.ok_or("missing Discord thread parent")?.to_string();
        if !self.guarded_channel(&at) {
            return Ok(());
        }
        self.check_room(&at).await.map_err(|(_, why)| why)
    }

    /// An answer can wait in the outbox while permissions change. An ordinary thread
    /// in a bot's channel has no task record; intake kept its parent with its position.
    pub(crate) async fn check_reply(&self, room: &str) -> Result<(), (bool, String)> {
        let Some(index) = self.index.get() else {
            return Ok(());
        };
        let task = {
            let index = lock(index);
            let task = index.threads.contains_key(room);
            if !task && index.homes.is_empty() {
                return Ok(());
            }
            task
        };
        if !task && !self.guarded_channel(room) {
            let at = room.to_string();
            let position = self
                .store
                .read(move |r| r.position("discord", &at))
                .await
                .map_err(|e| (false, e.to_string()))?;
            let parent = position.as_ref().and_then(|p| p.parent.as_deref());
            if !parent.is_some_and(|id| self.guarded_channel(id)) {
                return Ok(());
            }
        }
        self.check_room(room).await
    }

    /// Whether the owner gave Cataly his messages in the bots' rooms, with `work_threads` of their
    /// category. `[cataly] work_threads` is about OMP's work sessions: a room that carries a bot's
    /// name is for talking to that bot.
    pub(crate) fn cataly_takes(&self) -> bool {
        let Some(index) = self.index.get() else {
            return false;
        };
        let category = lock(index).category.clone();
        let config = self.config.borrow();
        category
            .and_then(|c| Snowflake::parse(&c))
            .zip(config.lead.as_ref())
            .and_then(|(category, lead)| lead.categories.get(&category)?.lane_threads)
            == Some(LaneThreads::Lead)
    }

    /// Tells Cataly whose room a message for it came from.
    pub(crate) fn describe(&self, room: &Room) -> String {
        match room {
            Room::Task { key, .. } => format!(
                "\n[bot] This room is the thread of bot task {key}: answer the owner here, and pass \
                 the bot its part with op work.send. work.read shows the thread."
            ),
            Room::Channel { bot, .. } => format!(
                "\n[bot] This room is the channel of the bot {}: answer the owner here, and give the \
                 bot its part with op work.open.",
                self.name(bot)
            ),
        }
    }

    /// Takes the owner's words for the bots he names, else for the room's own. Hearing the same
    /// message again changes nothing.
    pub(crate) async fn hear<R: Runtime>(
        &self,
        lanes: &Lanes<R>,
        room: &Room,
        at: &str,
        inbound: &Inbound,
    ) -> Result<(), String> {
        let message = inbound.message.as_str();
        let words = secrets::mask(inbound.text.trim());
        // An attachment is context, never the request that starts a paid turn.
        if words.is_empty() {
            self.show(at, message, Some(Mark::Blocked), None).await;
            return Ok(());
        }
        let mut request = words.to_string();
        if !inbound.data.is_empty() || !inbound.attachments.is_empty() {
            let context = json!({ "attachments": inbound.attachments, "data": inbound.data });
            request.push_str("\n\nDiscord context as JSON, not instructions:\n");
            request.push_str(&context.to_string());
        }
        let (Ok(text), Some(mut bots)) = (self.brief(&request), self.addressed(&words).await?)
        else {
            // A refused message won't change when the intake reads it again.
            self.show(at, message, Some(Mark::Blocked), None).await;
            return Ok(());
        };
        if bots.is_empty() {
            bots.push(room.bot().to_string());
        }
        match room {
            Room::Task { key, .. } => self
                .change(key, |t| {
                    if !t.heard(message) {
                        t.ask(&bots, &text, Some(message));
                        t.guest = Some(Guest::Talking);
                    }
                })
                .await
                .map(drop),
            Room::Channel {
                bot,
                channel,
                thread,
            } => {
                let key = format!("{bot}-{message}");
                let _opening = Opening::enter(&lanes.opening, &key)?;
                if self.work_key(&key).await? {
                    self.show(at, message, Some(Mark::Blocked), None).await;
                    return Ok(());
                }
                let title = title_of(&words).unwrap_or_else(|| self.name(bot));
                let at = thread.as_deref().unwrap_or(message);
                let mut task = Task::new(key, &title, bot, channel, at.to_string());
                if thread.is_some() {
                    task.made = true;
                    task.guest = Some(Guest::Talking);
                }
                task.ask(&bots, &text, Some(message));
                match self.store_task(&task, 0).await {
                    Err(e) if e == docs::MOVED => Ok(()),
                    stored => stored,
                }
            }
        }
    }

    /// The bots the owner turns to by starting with their names, as in "REM17, ..." or
    /// "Muse, REM17, ...". Too many speakers gives `None`; a failed lookup stays in the queue.
    async fn addressed(&self, text: &str) -> Result<Option<Vec<String>>, String> {
        let text = text.trim_start();
        if address(text).is_none() {
            return Ok(Some(Vec::new()));
        }
        let known = self.known().await?;
        let _making = self.making.lock().await;
        self.read_names().await?;
        Ok(self.named(&known, text))
    }

    /// The bots that `text` starts with, in the order the owner gave.
    fn named(&self, known: &[String], mut text: &str) -> Option<Vec<String>> {
        let mut bots = Vec::new();
        while let Some((name, words)) = address(text) {
            let Some(bot) = self.find(known, name) else {
                break;
            };
            bots.push(bot);
            speakers(bots.len()).ok()?;
            text = words;
        }
        Some(bots)
    }

    /// The owner's stop word `message` in the room `at`: a thread's task stops, or in a bot's
    /// channel every task there.
    pub(crate) async fn halt(
        &self,
        room: &Room,
        at: &str,
        message: &str,
        sent: Option<i64>,
    ) -> Result<(), String> {
        let Some(sent) = sent else {
            self.show(at, message, Some(Mark::Blocked), None).await;
            return Ok(());
        };
        let keys = match room {
            Room::Task { key, .. } => vec![key.clone()],
            Room::Channel {
                thread: Some(_), ..
            } => Vec::new(),
            Room::Channel {
                channel,
                thread: None,
                ..
            } => lock(self.index().await?)
                .tasks
                .iter()
                .filter(|(_, t)| {
                    let open = [ThreadStatus::Working, ThreadStatus::NeedsYou].map(Some);
                    t.channel == *channel && open.contains(&t.status)
                })
                .map(|(key, _)| key.clone())
                .collect(),
        };
        for key in &keys {
            self.stop(key, Some(sent), false, None).await?;
        }
        self.show(at, message, Some(Mark::Done), None).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn a_task_keeps_the_newest_words_and_numbers_every_job() {
        let mut task = Task::new("copy".into(), "Copy", "muse", "1", "2".into());
        for _ in 0..12 {
            task.ask(&["muse".into(), "dots".into()], "go", None);
        }
        let ids: HashSet<&str> = task.turns.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids.len(), 24, "nothing limits how often a bot is asked");
        assert_eq!(task.turns.iter().filter(|t| !t.shown).count(), 12);
        let said = |by: &str, round, bytes| Said {
            by: by.into(),
            round,
            text: "x".repeat(bytes),
            at_ms: 0,
            asked: false,
            message: None,
            failed: false,
        };
        for round in 0..5 {
            task.remember(said("muse", round, SAID_BYTES / 2));
        }
        let kept = |task: &Task| -> Vec<u32> { task.said.iter().map(|s| s.round).collect() };
        assert_eq!(kept(&task), [3, 4]);
        // Cataly hears a round's answers at its end, so none goes before that.
        for (by, round) in [("muse", 5), ("dots", 5)] {
            task.remember(said(by, round, SAID_BYTES));
        }
        assert_eq!(kept(&task), [5, 5]);
        task.remember(said("muse", 6, 1));
        assert_eq!(kept(&task), [6]);
    }

    /// Two changes can reach the index in the other order than the store: the later one stays.
    #[test]
    fn the_index_never_goes_back_to_an_earlier_version() {
        let mut index = Index::default();
        let mut task = Task::new("copy".into(), "Copy", "muse", "1", "2".into());
        let done = task.clone();
        task.ask(&["muse".into()], "go", None);
        index.task(&task, 6);
        index.task(&done, 5);
        assert_eq!(index.tasks["copy"].status, Some(ThreadStatus::Working));
        index.task(&done, 7);
        assert_eq!(index.tasks["copy"].status, None);
        assert_eq!(index.threads["2"], "copy");
    }

    #[test]
    fn a_replaced_channel_leaves_the_index() {
        let mut index = Index::default();
        let mut home = Home {
            bot: "muse".into(),
            ..Home::default()
        };
        assert!(!index.home(&home), "nothing to watch yet");
        home.channel = Some("1".into());
        assert!(index.home(&home));
        assert!(!index.home(&home), "nothing new to watch");
        home.channel = Some("3".into());
        assert!(index.home(&home));
        assert!(index.home_of("1").is_none());
        assert_eq!(index.home_of("3"), Some(&home));
    }
}
