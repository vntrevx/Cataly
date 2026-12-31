//! Discord intake (DISC-IN-01, 02, 04-08, 11-13, 15, 16, 19-21, 23-25): the start-up checks of bot,
//! owner and application, the (bot, owner) binding, the watch scope of listed channels and followed
//! threads, the live Gateway feeding the durable arrival queue, catch-up reads over REST after every
//! READY or RESUMED, and the handling round that drains the queue through the shared pipeline, posts
//! answers, keeps questions in step with the lead's dialogs and drives the typing indicator.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use twilight_model::application::command::{CommandOptionType, CommandType};
use twilight_model::application::interaction::InteractionContextType;
use twilight_model::channel::ChannelType;
use twilight_model::gateway::Intents;
use twilight_model::gateway::payload::outgoing::UpdatePresence;
use twilight_model::oauth::ApplicationFlags;

use super::gateway::{self, Gateway, Handler};
use super::questions::Cards;
use super::tap::{DISPATCHES, Seen, Tap};
use super::threadless::Threadless;
use super::types::{self, BoardCommand, CommandInteraction, Gate, NativeCommand};
use super::{CALLBACK_BUDGET, DONE, Rest, RestError, SEEN, Snowflake, nonce};
use crate::config::{Config, DiscordSettings, Language};
use crate::host::lead::{Events, Lead};
use crate::host::{Runtime, SessionEvent, Snapshot, Workflow};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::jobs::ops::render::{self, PanelAction};
use crate::jobs::ops::status::LeadState;
use crate::log;
use crate::relay::http::{Base, status_class};
pub(crate) use crate::relay::intake::Shared;
use crate::relay::intake::{LeadTurn, Source, Stop, supervise};
use crate::relay::pipeline::{Arrival, Core, HandoffSource, Step};
use crate::relay::superkit::Command;
use crate::relay::text::{self, Checks, DISCORD_LIMIT};
use crate::relay::{Facts, Inbound, PartOutcome, Relay, usage_reset};
use crate::store::Store;
use crate::store::relay::{Arrived, QueueRow, RelayDone, RelayWrite};
use crate::sys::backoff::Backoff;
use crate::sys::{ErrorClass, now_ms};

mod adoption;

/// The relay's store key.
pub(crate) const NAME: &str = "discord";
/// Catch-up pages of 100 messages read at most per room (DISC-IN req. 32).
const PAGES_MAX: usize = 100;
/// Followed threads at most per listing (DISC-IN req. 8).
const THREADS_MAX: usize = 128;
/// Cached thread lookups (DISC-IN req. 10).
const LOOKUPS_MAX: usize = 256;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// The handling round runs at least this often while work is open.
const TICK: Duration = Duration::from_secs(3);
const IDLE_TICK: Duration = Duration::from_secs(30);
/// Typing lasts about 10 s on Discord; it is renewed while a turn runs.
const TYPING_EVERY: Duration = Duration::from_secs(8);
/// Typing shows for one turn at most as long as an owner message counts as owed (DISC-OUT req. 34).
const TYPING_MAX: Duration = Duration::from_mins(30);
/// Catch-up retry backoff (DISC-IN req. 34).
const CATCH_UP_BACKOFF: Backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(30));
/// A configured channel can disappear briefly while its category is being reorganised.
const WATCH_BACKOFF: Backoff = Backoff::new(Duration::from_secs(5), Duration::from_mins(5));
/// The REST client for a config.
pub(crate) type RestFor = Arc<dyn Fn(&Config) -> Result<Arc<Rest>, String> + Send + Sync>;

/// What intake needs from the hub.
pub(crate) struct Env<T: Runtime> {
    pub(crate) config: watch::Receiver<Arc<Config>>,
    pub(crate) store: Store,
    pub(crate) lead: Arc<Lead<T>>,
    pub(crate) lanes: Arc<crate::lanes::Lanes<T>>,
    pub(crate) events: Events,
    /// The REST client for the token the config names (shared with job posting).
    pub(crate) rest: RestFor,
    /// The job engine, including the current configuration for interaction authorization.
    pub(crate) jobs: crate::jobs::Jobs,
    pub(crate) spill_dir: std::path::PathBuf,
    /// Voice's tap on the Gateway connection.
    pub(crate) tap: Arc<Tap>,
}

/// The Discord side of the relay trait.
pub(crate) struct DiscordRelay {
    pub(crate) rest: Arc<Rest>,
    pub(crate) bot: Snowflake,
    /// The owner's accounts: `owner`, then `allow`.
    owners: Vec<Snowflake>,
    pub(crate) checks: Checks,
    /// `[discord] follow_threads`: only then may an answer go into a thread started from its request.
    pub(crate) follow_threads: bool,
    /// The requests the Gateway alone proves threadless: for those the lookup reads nothing.
    pub(crate) threadless: Arc<Threadless>,
    /// The owner's language for the note naming files left out of a post (DESIGN 12.2 A19).
    pub(crate) language: crate::config::Language,
}

fn id(text: &str) -> Result<Snowflake, String> {
    Snowflake::parse(text).ok_or_else(|| format!("'{text}' is not a Discord ID"))
}

impl Relay for DiscordRelay {
    const NAME: &'static str = NAME;
    const REPEATABLE: bool = true;
    const LIVE_ONCE: bool = true;

    fn parts(&self, answer: &str) -> Result<Vec<text::SplitPart>, String> {
        text::answer_parts(answer, &self.checks, DISCORD_LIMIT)
    }

    fn nonce(&self, room: &str, source: &str, index: usize) -> String {
        nonce(&format!("reply:{}:{room}:{source}", self.bot), index)
    }

    fn normalise(&self, row: &QueueRow) -> Result<Inbound, String> {
        let raw: Value = serde_json::from_str(&row.raw).map_err(|e| e.to_string())?;
        let parent = row.parent.as_deref().and_then(Snowflake::parse);
        types::normalise(&raw, parent, &self.owners)
    }

    /// The thread started from the request, looked up within 5 s (DISC-OUT req. 25).
    async fn answer_room(&self, room: &str, source: &str) -> Result<Option<String>, String> {
        if !self.follow_threads {
            return Ok(None);
        }
        let (Ok(channel), Ok(message)) = (id(room), id(source)) else {
            return Ok(None);
        };
        if self.threadless.none_started(message) {
            return Ok(None);
        }
        let lookup = self.rest.started_thread(channel, message);
        match tokio::time::timeout(LOOKUP_TIMEOUT, lookup).await {
            Ok(Ok(thread)) => Ok(thread.map(|t| t.to_string())),
            Ok(Err(why)) => Err(why),
            Err(_) => Err("no answer within 5 s".into()),
        }
    }

    /// A thread started from a message takes the message's ID; one made beside a thread's message,
    /// or as a forum post, does not (DISC-OUT req. 25, 53).
    fn started_from(&self, thread: &str, source: &str) -> bool {
        self.follow_threads && thread == source
    }

    /// The pointer back to the thread where the answer began (DISC-OUT req. 25).
    fn moved_note(&self, from: &str) -> Option<String> {
        Some(format!("-# continued from <#{from}>"))
    }

    async fn post(
        &self,
        room: &str,
        reply_to: Option<&str>,
        text: &str,
        nonce: &str,
    ) -> PartOutcome {
        let Ok(channel) = id(room) else {
            return PartOutcome::Rejected("bad room".into());
        };
        let reply_to = reply_to.and_then(Snowflake::parse);
        self.rest
            .reply_part(channel, reply_to, text, nonce, &[])
            .await
    }

    async fn post_files(
        &self,
        room: &str,
        text: &str,
        nonce: &str,
        paths: &[String],
    ) -> PartOutcome {
        let Ok(channel) = id(room) else {
            return PartOutcome::Rejected("bad room".into());
        };
        let (files, left_out) = crate::lanes::attach::load(paths, self.language);
        let uploads: Vec<super::Upload<'_>> = files.iter().map(super::Upload::of).collect();
        let text = format!("{text}{left_out}");
        self.rest
            .reply_part(channel, None, &text, nonce, &uploads)
            .await
    }

    async fn seen(&self, room: &str, message: &str) -> Result<(), String> {
        self.rest
            .react(id(room)?, id(message)?, SEEN)
            .await
            .map_err(|e| e.to_string())
    }

    /// Add ✅ before removing ⏳ so the request always has a mark.
    async fn done(&self, room: &str, message: &str) -> Result<(), String> {
        let (channel, message_id) = (id(room)?, id(message)?);
        self.rest
            .react(channel, message_id, DONE)
            .await
            .map_err(|e| e.to_string())?;
        // Debug builds only: the crash test of a stop between the two steps.
        #[cfg(debug_assertions)]
        crate::sys::fault::point("done_before_unseen");
        self.rest
            .unreact(channel, message_id, SEEN)
            .await
            .map_err(|e| format!("the seen mark was not removed: {e}"))?;
        Ok(())
    }

    async fn facts(&self, room: &str) -> Result<Facts, String> {
        let info = self
            .rest
            .channel(id(room)?)
            .await
            .map_err(|e| e.to_string())?;
        let kind = super::channel_kind(&info);
        Ok(Facts {
            name: str_field(&info, "name").map(str::to_string),
            topic: str_field(&info, "topic")
                .filter(|t| !t.trim().is_empty())
                .map(str::to_string),
            dm: matches!(kind, Some(ChannelType::Private | ChannelType::Group)),
        })
    }
}

/// A watched channel.
#[derive(Debug, Clone, Copy)]
struct Listed {
    kind: ChannelType,
    guild: Option<Snowflake>,
    /// Discord ancestry for routing, not a grant to watch this parent or its other threads.
    thread_parent: Option<Snowflake>,
    /// Lower bound for history under a parent added on this connection, including its threads.
    added_after: Option<i64>,
}

struct Missing {
    /// Keep the original reload boundary across failed probes and unrelated reloads.
    added_after: Option<i64>,
    retry_at: Instant,
    backoff: Backoff,
}

impl Missing {
    fn new(added_after: Option<i64>) -> Self {
        let mut backoff = WATCH_BACKOFF;
        Self {
            added_after,
            retry_at: Instant::now() + backoff.next_delay(),
            backoff,
        }
    }
}

impl Listed {
    fn from_info(info: &Value) -> Self {
        let kind = super::channel_kind(info).unwrap_or(ChannelType::GuildText);
        // For a non-thread, parent_id names a category.
        let thread_parent = if kind.is_thread() {
            str_field(info, "parent_id").and_then(Snowflake::parse)
        } else {
            None
        };
        Self {
            kind,
            guild: str_field(info, "guild_id").and_then(Snowflake::parse),
            thread_parent,
            added_after: None,
        }
    }

    /// Forum and media channels hold no messages of their own (DISC-IN req. 7).
    fn forum(self) -> bool {
        matches!(self.kind, ChannelType::GuildForum | ChannelType::GuildMedia)
    }
}

/// The watch scope (DISC-IN req. 5-10).
#[derive(Default)]
struct Scope {
    listed: HashMap<Snowflake, Listed>,
    /// Still configured, temporarily inaccessible. Deliberately removed rooms never retry.
    missing: HashMap<Snowflake, Missing>,
    /// Followed thread -> its listed parent.
    threads: HashMap<Snowflake, Snowflake>,
    /// Confirmed channel metadata only; the current watch is checked separately.
    lookups: VecDeque<(Snowflake, Option<Snowflake>)>,
    /// Owner messages waiting for proof of their thread's parent, not yet admitted.
    pending: adoption::Pending,
    /// The first active-thread listing of this run is done.
    listed_once: bool,
    /// Live IDs covered by a newly inserted baseline, never a saved cursor.
    first_snapshots: HashMap<Snowflake, FirstSnapshot>,
    /// Live passes must not overtake owner messages still undiscovered by REST.
    catching_up: HashMap<Snowflake, PendingRoom>,
    /// During scope recovery, following a thread is not proof that its history was read.
    completed_threads: Option<HashSet<Snowflake>>,
    revision: u64,
}

struct FirstSnapshot {
    /// The watch that supplied the baseline, even before discovery publishes the thread.
    watch: Snowflake,
    ids: RangeInclusive<i64>,
    /// Only live owners overlapping the fixed first read, never subsequent traffic.
    admitted: HashSet<Snowflake>,
}

impl Scope {
    fn snapshot(&mut self, room: Snowflake, watch: Snowflake, ids: RangeInclusive<i64>) {
        self.first_snapshots.insert(
            room,
            FirstSnapshot {
                watch,
                ids,
                admitted: HashSet::new(),
            },
        );
    }

    /// A forum starter is the entire exception, even when it wasn't the owner's.
    /// In a first listing, other originals can still arrive in either order.
    fn consume_snapshot(&mut self, room: Snowflake, message: Snowflake, gate: Gate) {
        if let Some(snapshot) = self.first_snapshots.get_mut(&room) {
            if snapshot.ids == (message.seq()..=message.seq()) {
                self.first_snapshots.remove(&room);
            } else if gate == Gate::Owner {
                snapshot.admitted.insert(message);
            }
        }
    }
}

/// A pending history read survives thread discovery and is renewed by a later overflow.
#[derive(Clone, Copy)]
struct PendingRoom {
    /// The watch that admitted a followed thread. A directly listed thread has its own watch.
    parent: Option<Snowflake>,
    revision: u64,
    /// Only a full queue defers live owners to REST. During overflow the queue can
    /// drain strictly below this ID; zero means no prefix has been merged yet.
    overflow_before: Option<i64>,
}

impl Scope {
    /// REST may see a message before its `MESSAGE_CREATE` reaches us. Keep the
    /// cursor for history; only the actual Gateway original can cross it.
    fn in_snapshot(&self, room: Snowflake, message: Snowflake, live: bool) -> bool {
        self.first_snapshots
            .get(&room)
            .is_some_and(|s| s.ids.contains(&message.seq()) && !s.admitted.contains(&message))
            && (live || self.pending.has_original(room, message))
    }

    fn next_probe(&self) -> Option<(Snowflake, Instant)> {
        self.missing
            .iter()
            .map(|(id, missing)| (*id, missing.retry_at))
            .min_by_key(|(_, at)| *at)
    }

    fn next_revision(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.revision
    }

    fn fence(&mut self, room: Snowflake, parent: Option<Snowflake>, overflow_before: Option<i64>) {
        let revision = self.next_revision();
        self.catching_up.insert(
            room,
            PendingRoom {
                parent,
                revision,
                overflow_before,
            },
        );
    }

    fn overflow(
        &mut self,
        room: Snowflake,
        parent: Option<Snowflake>,
        message: Snowflake,
        live: bool,
    ) {
        // Ascending history merged everything before this rejection. A live event
        // proves no such thing while a read is owed, even if it arrived later.
        let before = if live && self.catching_up.contains_key(&room) {
            0
        } else {
            message.seq()
        };
        self.fence(room, parent, Some(before));
    }

    /// A drain must not use a prefix merged after it took its queue snapshot:
    /// that snapshot may still lack an older owner from the same room.
    fn drain_before(&self, room: Snowflake, snapshot: u64) -> Option<i64> {
        let history = self.catching_up.get(&room).map(|read| {
            read.overflow_before
                .filter(|_| read.revision <= snapshot)
                .unwrap_or(0)
        });
        self.pending.drain_before(room, history, snapshot)
    }

    fn fence_scope(&mut self) {
        self.completed_threads.get_or_insert_default().clear();
        let revision = self.next_revision();
        // A direct watch takes precedence even if a Gateway event also discovered the thread.
        for (room, parent) in self.threads.iter().map(|(t, p)| (*t, Some(*p))).chain(
            self.listed
                .iter()
                .filter(|(_, l)| !l.forum())
                .map(|(c, _)| (*c, None)),
        ) {
            // A reconnect renews the read, but must not forget an earlier overflow.
            self.catching_up
                .entry(room)
                .and_modify(|pending| {
                    pending.parent = parent;
                    pending.revision = revision;
                })
                .or_insert(PendingRoom {
                    parent,
                    revision,
                    overflow_before: None,
                });
        }
    }

    /// Publish a Gateway or lookup discovery with its fence, before the next live pass.
    fn follow_thread(&mut self, thread: Snowflake, parent: Snowflake) -> bool {
        if self.completed_threads.is_some() && !self.listed.contains_key(&thread) {
            self.fence_thread(thread, parent);
        }
        self.threads.insert(thread, parent).is_none()
    }

    fn fence_thread(&mut self, thread: Snowflake, parent: Snowflake) {
        let read = match &self.completed_threads {
            Some(done) => done.contains(&thread),
            // A standalone overflow owes no new read in other known threads.
            None => self.threads.contains_key(&thread),
        };
        if !read && !self.catching_up.contains_key(&thread) {
            self.fence(thread, Some(parent), None);
        }
    }

    fn pending_rooms(&mut self) -> Vec<(Snowflake, PendingRoom)> {
        // A missing active-thread listing does not discard a pending read under a watched parent.
        // A room whose configured watch scope was removed no longer owes a read.
        self.catching_up.retain(|room, pending| {
            self.listed.get(room).is_some_and(|l| !l.forum())
                || pending.parent.is_some_and(|p| self.listed.contains_key(&p))
        });
        self.catching_up
            .iter()
            .map(|(room, pending)| (*room, *pending))
            .collect()
    }

    fn finish_read(&mut self, room: Snowflake, revision: u64) {
        if let Some(pending) = self.catching_up.get(&room)
            && pending.revision == revision
        {
            if pending.parent.is_some()
                && let Some(done) = &mut self.completed_threads
            {
                done.insert(room);
            }
            self.catching_up.remove(&room);
        }
    }

    /// Persist the real parent for both kinds of thread, without changing the watch boundary.
    fn thread_parent(&self, room: Snowflake, followed_by: Option<Snowflake>) -> Option<Snowflake> {
        followed_by.or_else(|| self.listed.get(&room)?.thread_parent)
    }

    /// Whether the channel is in scope, and its listed parent when it is a followed thread.
    fn room(&self, channel: Snowflake) -> InScope {
        if self.listed.get(&channel).is_some_and(|l| !l.forum()) {
            return InScope::Listed;
        }
        self.threads
            .get(&channel)
            .map_or(InScope::No, |p| InScope::Thread(*p))
    }
}

/// Where a channel stands in the watch scope.
enum InScope {
    Listed,
    Thread(Snowflake),
    No,
}

enum QueueScope {
    Listed,
    Waiting,
    Removed,
}

enum HistoryError {
    Rest(RestError),
    Store(String),
    InvalidOrder,
}

impl From<RestError> for HistoryError {
    fn from(error: RestError) -> Self {
        Self::Rest(error)
    }
}

/// Maps a REST failure at start to how intake stops.
fn rest_stop(what: &str, e: &RestError) -> Stop {
    if e.status == Some(401) {
        Stop::Fatal(format!("{what}: the bot token was refused (401)"))
    } else if e
        .status
        .is_some_and(|s| s != 429 && (400..500).contains(&s))
    {
        Stop::Fatal(format!("{what}: {e}"))
    } else {
        Stop::Retry(format!("{what}: {e}"))
    }
}

/// The supervised intake task: runs while the config enables intake; fatal conditions wait for the
/// owner instead of ending the task (DISC-IN req. 1-3, 20).
pub(crate) async fn run<T: Runtime>(
    shared: Arc<Shared>,
    env: Arc<Env<T>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let off = |c: &Config| {
        (!c.discord.intake()).then(|| "set [discord] owner and channels to start intake".into())
    };
    let (task, stop, rx) = (Arc::clone(&shared), shutdown.clone(), env.config.clone());
    supervise(
        NAME,
        shared,
        env.config.clone(),
        shutdown,
        Arc::clone(&env.events),
        off,
        move |config: Arc<Config>| {
            let (shared, env, stop, rx) = (
                Arc::clone(&task),
                Arc::clone(&env),
                stop.clone(),
                rx.clone(),
            );
            async move {
                shared.set(|h| {
                    h.owner = config.discord.owner.map(|o| o.to_string());
                    h.watched_channels = None;
                    h.last_round_ms = None;
                    h.connected_ms = None;
                    h.caught_up = false;
                });
                let started = Intake::start(&shared, &env, &config, &stop).await;
                // This connection can outlive many unrelated config reloads.
                drop(config);
                match started {
                    Ok(intake) => tokio::select! {
                        stop = Arc::clone(&intake).serve(stop, rx) => stop,
                        end = intake.resolve_threads() => match end {},
                    },
                    Err(stop) => stop,
                }
            }
        },
    )
    .await
}

enum CommandAction {
    Board(BoardCommand),
    Superkit(Command),
    UsageReset(usage_reset::Command),
    Resume(String, Arc<Snapshot>),
    Workflow(Workflow, String),
    Refuse(String),
}

/// One running intake.
pub(crate) struct Intake<T: Runtime> {
    /// The running `[discord]` settings; the watched channels and home change in place
    /// ([`Intake::rewatch`]), any other change restarts intake.
    settings: Mutex<DiscordSettings>,
    /// The owner's language for fixed card wording (DESIGN 12.2 A19).
    pub(super) language: crate::config::Language,
    pub(super) rest: Arc<Rest>,
    pub(super) bot: Snowflake,
    pub(super) owner: Snowflake,
    /// The owner's accounts: `owner`, then `allow`.
    pub(super) owners: Vec<Snowflake>,
    pub(super) application: Snowflake,
    /// Buttons work: the application has no interactions endpoint URL (DISC-OUT req. 68).
    pub(super) buttons: bool,
    pub(super) pipeline: Arc<Core<T>>,
    pub(super) store: Store,
    pub(super) lead: Arc<Lead<T>>,
    /// The lanes, for their eval approval cards.
    pub(super) lanes: Arc<crate::lanes::Lanes<T>>,
    pub(super) jobs: crate::jobs::Jobs,
    shared: Arc<Shared>,
    gateway_url: Base,
    intents: Intents,
    scope: Mutex<Scope>,
    /// What the Gateway showed of live requests and threads, shared with the relay's lookup.
    threadless: Arc<Threadless>,
    /// Serializes owner admission, pending lookup commits and clearing the catch-up flag.
    admission: tokio::sync::Mutex<()>,
    lookup_changed: Notify,
    pub(super) wake: Notify,
    started_ms: i64,
    /// When the current connection was established, for the catch-up latency.
    established: Mutex<Option<Instant>>,
    catch_up_backoff: Mutex<(Backoff, Option<Instant>)>,
    pub(super) cards: Cards,
    pub(super) events: Events,
    tap: Arc<Tap>,
    /// Whether this Gateway connection requested voice intents.
    voice: bool,
    /// An aborted Gateway must not report READY or a command after its final Down.
    tap_retired: Mutex<bool>,
}

/// Cancelling `Gateway::run` bypasses its normal link-down callback.
struct RetireTap<'a>(Option<(&'a Tap, &'a Mutex<bool>)>);

impl Drop for RetireTap<'_> {
    fn drop(&mut self) {
        if let Some((tap, retired)) = self.0 {
            let mut retired = retired.lock().unwrap_or_else(PoisonError::into_inner);
            *retired = true;
            (tap.seen)(Seen::Down);
        }
    }
}

impl<T: Runtime> Intake<T> {
    fn active_tap(&self) -> Option<&Tap> {
        self.voice.then_some(&self.tap)
    }

    fn tap_seen(&self, seen: Seen<'_>) {
        if let Some(tap) = self.active_tap() {
            let retired = self
                .tap_retired
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !*retired {
                (tap.seen)(seen);
            }
        }
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

impl<T: Runtime> Intake<T> {
    /// Start-up checks (DISC-IN req. 1-3, 5, 11; DISC-OUT req. 85) and the first-run baseline.
    async fn start(
        shared: &Arc<Shared>,
        env: &Arc<Env<T>>,
        config: &Config,
        stop: &watch::Receiver<bool>,
    ) -> Result<Arc<Self>, Stop> {
        let settings = &config.discord;
        let owners = settings.owners();
        let owner = settings
            .owner
            .ok_or_else(|| Stop::Fatal("no owner configured".into()))?;
        let rest = (env.rest)(config).map_err(Stop::Fatal)?;
        let (bot, application, buttons) = account(&rest, &owners).await?;
        let bound = env
            .store
            .relay(RelayWrite::Bind {
                relay: NAME.into(),
                account: bot.to_string(),
                owner: owner.to_string(),
            })
            .await
            .map_err(|e| Stop::Retry(e.to_string()))?;
        if let RelayDone::Bound(Some((account, was))) = bound {
            return Err(Stop::Fatal(format!(
                "intake state belongs to bot {account} and owner {was}; `cataly discord reset` starts afresh"
            )));
        }
        let gateway_url = gateway_url(&rest, settings).await?;
        let threadless = Arc::new(Threadless::default());
        let pipeline = Core::new(
            Arc::new(DiscordRelay {
                rest: Arc::clone(&rest),
                bot,
                owners: owners.clone(),
                checks: config.outgoing.clone(),
                follow_threads: settings.follow_threads,
                threadless: Arc::clone(&threadless),
                language: config.hub.language,
            }),
            crate::relay::pipeline::Parts {
                store: env.store.clone(),
                lead: Arc::clone(&env.lead),
                lanes: Arc::clone(&env.lanes),
                spill_dir: env.spill_dir.clone(),
                events: Arc::clone(&env.events),
                config: env.config.clone(),
                stop: stop.clone(),
            },
            shared,
        );
        shared.set(|h| {
            h.bot = Some(bot.to_string());
            h.buttons = buttons;
            h.reason = None;
        });
        let voice = Tap::wanted(config);
        let intake = Arc::new(Self {
            intents: gateway::intents(settings.follow_threads, voice),
            tap: Arc::clone(&env.tap),
            voice,
            tap_retired: Mutex::new(false),
            events: Arc::clone(&env.events),
            settings: Mutex::new(settings.clone()),
            language: config.hub.language,
            rest,
            bot,
            owner,
            owners,
            application,
            buttons,
            pipeline,
            store: env.store.clone(),
            lead: Arc::clone(&env.lead),
            lanes: Arc::clone(&env.lanes),
            jobs: env.jobs.clone(),
            shared: Arc::clone(shared),
            gateway_url,
            scope: Mutex::default(),
            threadless,
            admission: tokio::sync::Mutex::new(()),
            lookup_changed: Notify::new(),
            wake: Notify::new(),
            started_ms: now_ms(),
            established: Mutex::new(None),
            catch_up_backoff: Mutex::new((CATCH_UP_BACKOFF, None)),
            cards: Cards::default(),
        });
        intake.recover(&settings.channels).await?;
        if buttons {
            crate::sys::spawn_detached(register_commands(Arc::clone(&intake.rest), application));
        }
        Ok(intake)
    }

    async fn recover(self: &Arc<Self>, channels: &[Snowflake]) -> Result<(), Stop> {
        self.close_left_open().await;
        self.restore_lookups().await?;
        let known: HashSet<String> = self
            .store
            .read(|r| r.positions(NAME))
            .await
            .map_err(|e| Stop::Retry(e.to_string()))?
            .into_iter()
            .map(|p| p.room)
            .collect();
        for &channel in channels {
            self.watch(channel, None, known.contains(&channel.to_string()))
                .await?;
        }
        self.publish_scope();
        // Each queued room waits for its own history, even before READY (DISC-IN req. 28).
        if self.fence_queued(None).await? {
            self.flag(true).await;
        }
        Ok(())
    }

    /// Queued threads can be absent from the active listing. Check all available
    /// parents at startup, then only a returning parent before publishing its watch.
    async fn fence_queued(&self, returning: Option<Snowflake>) -> Result<bool, Stop> {
        let follow = self.settings().follow_threads;
        if returning.is_some() && !follow {
            return Ok(false);
        }
        let waiting = self
            .store
            .read(|r| r.queued_rooms(NAME))
            .await
            .map_err(|e| Stop::Retry(e.to_string()))?;
        if waiting.is_empty() || !follow {
            return Ok(!waiting.is_empty());
        }
        let mut scope = self.scope();
        let revision = scope.revision;
        for (room, parent) in waiting {
            let Some(parent) = parent.as_deref().and_then(Snowflake::parse) else {
                continue;
            };
            let watched = match returning {
                Some(channel) => channel == parent,
                None => scope.listed.contains_key(&parent),
            };
            if watched {
                let room = id(&room).map_err(Stop::Fatal)?;
                // A direct watch supplies its own fence, including after a failed probe.
                if scope.listed.contains_key(&room) || scope.missing.contains_key(&room) {
                    continue;
                }
                scope.catching_up.entry(room).or_insert(PendingRoom {
                    parent: Some(parent),
                    revision,
                    overflow_before: None,
                });
            }
        }
        Ok(true)
    }

    fn scope(&self) -> MutexGuard<'_, Scope> {
        self.scope.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Clearing the flag cannot race an admission that renews a room's fence.
    async fn flag(&self, on: bool) -> bool {
        let _admission = self.admission.lock().await;
        {
            let mut scope = self.scope();
            if on {
                scope.fence_scope();
            } else if scope.catching_up.is_empty() {
                scope.completed_threads = None;
            } else {
                return false;
            }
        }
        let write = RelayWrite::Flag {
            relay: NAME.into(),
            flag: "catch_up".into(),
            on,
        };
        if let Err(e) = self.store.relay(write).await {
            log::warn("catch-up flag not recorded", &[("error", &e)]);
            self.shared.set(|h| h.last_error = Some(e.to_string()));
            return false;
        }
        true
    }

    async fn write(&self, write: RelayWrite) -> Result<RelayDone, String> {
        self.store.relay(write).await.map_err(|e| e.to_string())
    }

    /// The newest message of a channel, 0 when it has none.
    async fn newest(&self, channel: Snowflake) -> Result<i64, RestError> {
        let page = self.rest.messages(channel, None, 1).await?;
        Ok(page
            .first()
            .and_then(types::ids)
            .map_or(0, |(id, _)| id.seq()))
    }

    /// Check metadata and (unless a cursor already exists at startup) history before admitting
    /// live messages. A category is a container, not a room; never infer access to its children.
    async fn inspect(
        &self,
        channel: Snowflake,
        known: bool,
    ) -> Result<Option<(Listed, Option<i64>)>, RestError> {
        let info = self.rest.channel(channel).await?;
        let listed = Listed::from_info(&info);
        let reason = if listed.kind == ChannelType::GuildCategory {
            Some("a Discord category cannot receive messages; watch its individual channels")
        } else if listed.forum() && !self.settings().follow_threads {
            Some("a forum or media channel needs follow_threads enabled to receive posts")
        } else {
            None
        };
        if let Some(reason) = reason {
            log::warn(
                "Discord channel not watched",
                &[("room", &channel), ("reason", &reason)],
            );
            self.alert_held(channel, reason);
            return Ok(None);
        }
        let newest = if known || listed.forum() {
            None
        } else {
            Some(self.newest(channel).await?)
        };
        Ok(Some((listed, newest)))
    }

    /// A failed probe is local to this room: never restart a working Gateway for it.
    async fn watch(
        &self,
        channel: Snowflake,
        added_after: Option<i64>,
        known: bool,
    ) -> Result<bool, Stop> {
        let retry = self.scope().missing.get(&channel).map(|m| m.added_after);
        let added_after = retry.unwrap_or(added_after);
        let check = self.inspect(channel, known);
        let result = if retry.is_some() {
            let Ok(result) = tokio::time::timeout(LOOKUP_TIMEOUT, check).await else {
                self.postpone(channel);
                return Ok(false);
            };
            result
        } else {
            check.await
        };
        let (mut listed, newest) = match result {
            Ok(Some(found)) => found,
            Ok(None) => {
                self.scope().missing.remove(&channel);
                return Ok(false);
            }
            Err(e) if matches!(e.status, Some(403 | 404)) => {
                self.unlist(channel, &e, added_after);
                return Ok(false);
            }
            Err(e) if retry.is_some() && e.status != Some(401) => {
                self.postpone(channel);
                return Ok(false);
            }
            Err(e) => return Err(rest_stop(&format!("reading channel {channel}"), &e)),
        };
        listed.added_after = added_after;
        if let Some(newest) = newest {
            // First start takes the newest message. A missing first cursor starts at the
            // original watch boundary, not at the later instant the probe succeeded.
            let boundary =
                added_after.or_else(|| retry.map(|_| Snowflake::at_ms(self.started_ms) - 1));
            let position = boundary.map_or(newest, |at| newest.min(at));
            let room = channel.to_string();
            self.write(RelayWrite::Baseline {
                relay: NAME.into(),
                room: room.clone(),
                position,
                parent: listed.thread_parent.map(|p| p.to_string()),
            })
            .await
            .map_err(Stop::Retry)?;
            // Baseline preserves a saved cursor. Only a deliberate re-add skips an unwatched gap.
            if added_after.is_some() {
                self.write(RelayWrite::Pass {
                    relay: NAME.into(),
                    room,
                    seq: position,
                })
                .await
                .map_err(Stop::Retry)?;
            }
        }
        if retry.is_some() {
            self.fence_queued(Some(channel)).await?;
        }
        let mut scope = self.scope();
        scope.missing.remove(&channel);
        scope.listed.insert(channel, listed);
        // A live pass arriving between publication and flag(true) must not skip an older request.
        if !listed.forum() && (retry.is_some() || added_after.is_some()) {
            scope.fence(channel, None, None);
        }
        scope.lookups.clear();
        Ok(true)
    }

    fn postpone(&self, channel: Snowflake) {
        if let Some(missing) = self.scope().missing.get_mut(&channel) {
            missing.retry_at = Instant::now() + missing.backoff.next_delay();
        }
    }

    fn publish_scope(&self) {
        let scope = self.scope();
        self.shared.set(|h| {
            h.watched_channels = Some(scope.listed.len());
            h.followed_threads = scope.threads.len();
            h.caught_up = false;
        });
    }

    pub(super) fn settings(&self) -> MutexGuard<'_, DiscordSettings> {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `new` differs from the running settings in the watched channels and home only.
    fn rooms_only(&self, new: &DiscordSettings) -> bool {
        let now = self.settings();
        if *now == *new {
            return true;
        }
        let mut same = new.clone();
        same.channels.clone_from(&now.channels);
        same.home = now.home;
        same == *now
    }

    /// Applies a new list of watched channels on the running connection (the ops
    /// panel's picker or `config reload`). An added channel is checked like a listed one at start
    /// and read from the moment the config was applied (or its newest message, if older), so a
    /// message sent while this runs is caught up; its threads are followed from the next listing,
    /// which the catch-up read starts. A removed channel leaves scope at once with its threads,
    /// so its queued messages are dropped. One the bot cannot read leaves scope alone.
    async fn rewatch(&self, new: &DiscordSettings, applied_ms: i64) -> Result<(), Stop> {
        let unchanged = {
            let now = self.settings();
            now.channels == new.channels && now.home == new.home
        };
        {
            let mut scope = self.scope();
            if unchanged && scope.listed.len() == new.channels.len() {
                return Ok(());
            }
            scope.listed.retain(|c, _| new.channels.contains(c));
            scope.missing.retain(|c, _| new.channels.contains(c));
            scope
                .threads
                .retain(|_, parent| new.channels.contains(parent));
            scope
                .first_snapshots
                .retain(|_, snapshot| new.channels.contains(&snapshot.watch));
            scope.lookups.clear();
        }
        let applied = Snowflake::at_ms(applied_ms) - 1;
        let mut added = 0;
        for &channel in &new.channels {
            if self.scope().listed.contains_key(&channel) {
                continue;
            }
            let since = (!self.settings().channels.contains(&channel)).then_some(applied);
            if self.watch(channel, since, false).await? {
                added += 1;
            }
        }
        {
            let mut settings = self.settings();
            settings.channels.clone_from(&new.channels);
            settings.home = new.home;
        }
        self.publish_scope();
        log::info(
            "Discord watched channels changed",
            &[("channels", &new.channels.len()), ("added", &added)],
        );
        self.flag(true).await;
        self.wake.notify_one();
        Ok(())
    }

    /// Check at most one missing channel per round, even with no scheduled jobs or reconnects.
    async fn retry_watch(&self) -> Result<(), Stop> {
        let next = self.scope().next_probe();
        let Some((channel, at)) = next else {
            return Ok(());
        };
        if at > Instant::now()
            || !self
                .jobs
                .ctx()
                .config
                .borrow()
                .discord
                .channels
                .contains(&channel)
        {
            return Ok(());
        }
        if self.watch(channel, None, false).await? {
            log::info("Discord channel back in scope", &[("room", &channel)]);
            self.publish_scope();
            self.flag(true).await;
        }
        Ok(())
    }

    /// Runs the connection and the handling round until something ends them.
    async fn serve(
        self: Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
        mut config: watch::Receiver<Arc<Config>>,
    ) -> Stop {
        let _cards = self.cards.running();
        let _notices = self.pipeline.start_notices();
        let mut presence = (self.settings().presence == crate::config::Presence::Auto)
            .then(|| Presence::new(self.lead.state(), config.borrow().hub.language));
        let gateway = Gateway {
            url: self.gateway_url.clone(),
            token: self.rest.token().to_string(),
            intents: self.intents,
            ops: self.active_tap().map(|t| Arc::clone(&t.ops)),
            presence: presence.as_ref().map(Presence::follow),
            presence_gap: gateway::PRESENCE_GAP,
        };
        self.shared.set(|h| h.state = "connecting".into());
        let _tap = RetireTap(self.active_tap().map(|tap| (tap, &self.tap_retired)));
        let mut connection = {
            let me = Arc::clone(&self);
            let stop = shutdown.clone();
            Source::spawn(async move {
                gateway
                    .run(&me, stop)
                    .await
                    .map_or(Stop::Shutdown, Stop::Fatal)
            })
        };
        let mut events = self.lead.follow();
        let mut turn = LeadTurn::Unknown;
        let mut typed = None;
        let end = loop {
            let retry = match self.round(turn).await {
                Ok(retry) => retry,
                Err(stop) => break stop,
            };
            self.typing(turn, &mut typed).await;
            let typing = self.typing_wait(turn, typed);
            let mut tick = if typing.is_some() || self.busy().await {
                TICK
            } else {
                IDLE_TICK
            };
            if let Some((_, at)) = self.scope().next_probe() {
                tick = tick.min(at.saturating_duration_since(Instant::now()));
            }
            if let Some(at) = retry {
                tick = tick.min(at.saturating_duration_since(Instant::now()));
            }
            self.shared.set(|h| h.last_round_ms = Some(now_ms()));
            // The next typing renewal is waited for itself, not found by the next tick. A renewal
            // still due after the round found no room to show in: the tick looks again.
            let tick = match typing {
                Some(wait) if !wait.is_zero() => wait.min(tick),
                _ => tick,
            };
            // The newest state is published at once; the Gateway paces what it shows.
            if let Some(p) = presence.as_mut() {
                let lang = config.borrow().hub.language;
                p.show(self.lead.state(), lang);
            }
            // The stop first: a wake-up ready beside it starts no new round.
            tokio::select! {
                biased;
                _ = shutdown.changed() => break Stop::Shutdown,
                end = connection.join() => return end,
                () = self.shared.kick.notified() => break Stop::Again,
                _ = config.changed() => {
                    let config = Arc::clone(&config.borrow_and_update());
                    if Tap::wanted(&config) != self.voice || !self.rooms_only(&config.discord) {
                        break Stop::Again;
                    }
                    if let Err(stop) = self.rewatch(&config.discord, config.applied_ms).await {
                        break stop;
                    }
                }
                () = self.wake.notified() => {}
                () = self.shared.answer_wake.notified() => {}
                () = self.lanes.approvals.notified() => {}
                () = self.lanes.answered.notified() => {}
                event = turn.next(&mut events, &self.lead, &self.wake) => {
                    if turn != LeadTurn::Running {
                        typed = None;
                    }
                    match event {
                        Some(SessionEvent::TurnStarted) => self.typing(turn, &mut typed).await,
                        Some(SessionEvent::DialogOpened { .. } | SessionEvent::DialogClosed { .. }) => {
                            self.wake.notify_one();
                        }
                        _ => {}
                    }
                }
                () = tokio::time::sleep(tick) => {}
            }
        };
        connection.cancel().await;
        end
    }

    /// A failed flag write must not strand a room or a listing retry after the last room drains.
    fn catch_up_pending(&self) -> bool {
        !self.scope().catching_up.is_empty()
            || self
                .catch_up_backoff
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .1
                .is_some()
    }

    /// Whether the queue, answers or catch-up need a fast round even when not typing.
    async fn busy(&self) -> bool {
        self.catch_up_pending()
            || self
                .store
                .read(|r| {
                    Ok(r.queue_waiting(NAME)?
                        || !r.answers_open(NAME)?.is_empty()
                        // A replay can leave the arrival queue before its final text
                        // or idle readback is visible. Keep polling those replies too.
                        || !r.work_answers_open(NAME, true)?.is_empty()
                        || !r.controls_posting(NAME)?.is_empty()
                        || r.flag(NAME, "catch_up")?)
                })
                .await
                .unwrap_or(true)
    }

    /// The handling round: catch-up when owed, the queue, answers and questions.
    async fn round(self: &Arc<Self>, turn: LeadTurn) -> Result<Option<Instant>, Stop> {
        self.retry_watch().await?;
        if self.catch_up_pending()
            || self
                .store
                .read(|r| r.flag(NAME, "catch_up"))
                .await
                .unwrap_or_else(|e| {
                    log::warn("Discord catch-up flag not read", &[("error", &e)]);
                    true
                })
        {
            self.catch_up().await?;
        }
        if let Err(e) = self.drain().await {
            log::warn("Discord queue not drained", &[("error", &e)]);
        }
        self.pipeline.lead_answers(&self.shared).await;
        let retry = self
            .pipeline
            .answers(turn == LeadTurn::Ended)
            .await
            .unwrap_or_else(|e| {
                log::warn("Discord answers not posted", &[("error", &e)]);
                Some(Instant::now() + TICK)
            });
        self.sync_cards().await;
        Ok(retry)
    }

    /// How long until typing shows again: `None` when no turn runs or the turn is past
    /// [`TYPING_MAX`].
    fn typing_wait(&self, turn: LeadTurn, typed: Option<Instant>) -> Option<Duration> {
        typing_wait(
            Instant::now(),
            turn == LeadTurn::Running,
            self.lead.turn_started(),
            typed,
        )
    }

    /// Renews the typing indicator while a lead turn runs (DESIGN 12.2 C4), for at most
    /// [`TYPING_MAX`] of one turn.
    async fn typing(self: &Arc<Self>, turn: LeadTurn, typed: &mut Option<Instant>) {
        if self.typing_wait(turn, *typed) != Some(Duration::ZERO) {
            return;
        }
        let Some((room, message)) = self.pipeline.typing_room().await else {
            return;
        };
        // A pending lookup wakes the handling round as soon as its destination is known.
        let Some(room) = self.typing_target(room, message) else {
            return;
        };
        *typed = Some(Instant::now());
        if let Some(channel) = Snowflake::parse(&room)
            && let Err(e) = self.rest.typing(channel).await
        {
            log::debug("typing not shown", &[("error", &e)]);
        }
    }

    /// Where typing shows for the request `message` in `room`: where its answer would go now
    /// (DISC-OUT req. 25). Only a followed thread with the request's ID (a thread started from a
    /// message takes its ID) needs the answer's own lookup, shared with posting and run off the
    /// handling round; `None` while it runs or after it failed (a later round looks again).
    fn typing_target(self: &Arc<Self>, room: String, message: String) -> Option<String> {
        let followed = Snowflake::parse(&message).is_some_and(|m| {
            self.scope()
                .threads
                .get(&m)
                .is_some_and(|p| Some(*p) == Snowflake::parse(&room))
        });
        if !followed {
            return Some(room);
        }
        if let Some(known) = self.pipeline.known_answer_room(&room, &message) {
            return Some(known);
        }
        let intake = Arc::clone(self);
        crate::sys::spawn_detached(async move {
            // A failure is logged and counted by the pipeline; only success wakes immediately.
            if intake.pipeline.answer_room(&room, &message).await.is_ok() {
                intake.wake.notify_one();
            }
        });
        None
    }

    /// Lists active threads and follows those under listed channels (DISC-IN req. 8).
    async fn refresh_threads(&self) -> Result<(), HistoryError> {
        if !self.settings().follow_threads {
            return Ok(());
        }
        let guilds: HashSet<Snowflake> = self
            .scope()
            .listed
            .values()
            .filter_map(|l| l.guild)
            .collect();
        let mut found: Vec<(Snowflake, Snowflake)> = Vec::new();
        for guild in guilds {
            let v = self.rest.active_threads(guild).await?;
            for t in v
                .get("threads")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let archived = t
                    .get("thread_metadata")
                    .and_then(|m| m.get("archived"))
                    .and_then(Value::as_bool)
                    == Some(true);
                if let (Some(id), Some(parent)) = (
                    str_field(t, "id").and_then(Snowflake::parse),
                    str_field(t, "parent_id").and_then(Snowflake::parse),
                ) && !archived
                    && self.scope().listed.contains_key(&parent)
                {
                    found.push((id, parent));
                }
            }
        }
        if found.len() > THREADS_MAX {
            log::warn(
                "too many active threads; following held this round",
                &[("threads", &found.len())],
            );
            self.shared.set(|h| {
                h.last_error = Some(format!(
                    "{} active threads exceed 128: only listed channels are read",
                    found.len()
                ));
            });
            self.scope().threads.clear();
            return Ok(());
        }
        let first = !self.scope().listed_once;
        let known: HashSet<String> = self
            .store
            .read(|r| r.positions(NAME))
            .await
            .map_err(|e| HistoryError::Store(e.to_string()))?
            .into_iter()
            .map(|p| p.room)
            .collect();
        let mut threads = HashMap::with_capacity(found.len());
        for (thread, parent) in found {
            let since = {
                let scope = self.scope();
                if scope.listed.contains_key(&thread) {
                    continue;
                }
                scope.listed.get(&parent).and_then(|p| p.added_after)
            };
            if !known.contains(&thread.to_string()) && !self.scope().pending.contains(thread) {
                let position = if let Some(after) = since {
                    thread.seq().max(after)
                } else if first {
                    match self.newest(thread).await {
                        Ok(newest) => newest,
                        // An archived or deleted sibling must not wedge every room's catch-up.
                        Err(e) if matches!(e.status, Some(403 | 404)) => continue,
                        Err(e) => return Err(e.into()),
                    }
                } else {
                    thread.seq().max(Snowflake::at_ms(self.started_ms))
                };
                self.baseline_thread(thread, parent, position, first && since.is_none())
                    .await?;
            }
            threads.insert(thread, parent);
        }
        self.replace_threads(threads);
        Ok(())
    }

    /// Serialize the final pending check and publication with live admission,
    /// without holding admission across the Discord read.
    async fn baseline_thread(
        &self,
        thread: Snowflake,
        parent: Snowflake,
        position: i64,
        snapshot: bool,
    ) -> Result<(), HistoryError> {
        let _admission = self.admission.lock().await;
        if self.scope().pending.contains(thread) {
            return Ok(());
        }
        let result = self
            .write(RelayWrite::Baseline {
                relay: NAME.into(),
                room: thread.to_string(),
                position,
                parent: Some(parent.to_string()),
            })
            .await
            .map_err(HistoryError::Store)?;
        // A live thread update may have installed a cursor during the read.
        if let RelayDone::NewBaseline(through) = result {
            let mut scope = self.scope();
            if snapshot && through > 0 {
                scope.snapshot(thread, parent, 1..=through);
            } else if through == thread.seq()
                && scope.listed.get(&parent).is_some_and(|p| {
                    p.forum() && p.added_after.is_some_and(|after| through > after)
                })
            {
                // A forum or media post shares its thread's ID. Never admit an
                // older message across the boundary of a newly added watch.
                scope.snapshot(thread, parent, through..=through);
            }
        }
        Ok(())
    }

    fn replace_threads(&self, threads: HashMap<Snowflake, Snowflake>) {
        let mut scope = self.scope();
        for (&thread, &parent) in &threads {
            scope.fence_thread(thread, parent);
        }
        scope.threads = threads;
        scope.listed_once = true;
        let count = scope.threads.len();
        drop(scope);
        self.shared.set(|h| h.followed_threads = count);
    }

    /// The catch-up read of every room in scope, one at a time (DISC-IN req. 23, 31-34, 62).
    async fn catch_up(self: &Arc<Self>) -> Result<(), Stop> {
        {
            let backoff = self
                .catch_up_backoff
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if backoff.1.is_some_and(|at| Instant::now() < at) {
                return Ok(());
            }
        }
        let result = async {
            let mut failed = match self.refresh_threads().await {
                Ok(()) => None,
                Err(HistoryError::Rest(e))
                    if e.status
                        .is_none_or(|s| status_class(s) == ErrorClass::Transient) =>
                {
                    Some(HistoryError::Rest(e))
                }
                Err(e) => return Err(e),
            };
            let rooms = self.scope().pending_rooms();
            for (room, pending) in rooms {
                match self.read_room(room, pending.parent, None).await {
                    Ok(true) => self.scope().finish_read(room, pending.revision),
                    Ok(false) => {} // Keep its fence and continue with the other rooms.
                    Err(HistoryError::Rest(e)) if matches!(e.status, Some(403 | 404)) => {
                        // An unreadable room leaves scope; it no longer owes a history read.
                        if pending.parent.is_some() {
                            self.scope().threads.remove(&room);
                        } else {
                            self.unlist(room, &e, None);
                        }
                        self.scope().catching_up.remove(&room);
                    }
                    Err(HistoryError::Rest(e)) if e.status == Some(401) => return Err(e.into()),
                    // Keep the failed room's cursor and fence. Other rooms can finish this pass.
                    Err(e) => failed = Some(e),
                }
            }
            if let Some(e) = failed {
                return Err(e);
            }
            Ok::<bool, HistoryError>(self.flag(false).await)
        }
        .await;
        match result {
            Ok(true) => {
                *self
                    .catch_up_backoff
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = (CATCH_UP_BACKOFF, None);
                if let Some(at) = self
                    .established
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                {
                    self.shared.catch_up_latency.record(at.elapsed());
                }
                self.shared.set(|h| h.caught_up = true);
            }
            Err(HistoryError::InvalidOrder) => {
                self.retry_catch_up("a history page was not strictly older than the previous one");
            }
            Err(HistoryError::Rest(e)) if e.status == Some(401) => {
                self.shared.set(|h| {
                    h.last_error = Some(format!("catch-up read: the token was refused ({e})"));
                });
                self.shared.kick.notify_one();
            }
            Ok(false) => self.retry_catch_up("catch-up remains owed"),
            Err(HistoryError::Rest(e)) => self.retry_catch_up(&e.to_string()),
            Err(HistoryError::Store(e)) => self.retry_catch_up(&e),
        }
        Ok(())
    }

    fn retry_catch_up(&self, error: &str) {
        let mut backoff = self
            .catch_up_backoff
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let wait = backoff.0.next_delay();
        backoff.1 = Some(Instant::now() + wait);
        drop(backoff);
        log::info(
            "catch-up read retried later",
            &[("error", &error), ("after_s", &wait.as_secs())],
        );
        self.shared.set(|h| {
            h.caught_up = false;
            h.last_error = Some(format!("catch-up read: {error}"));
        });
    }

    async fn history_baseline(
        &self,
        room: Snowflake,
        position: i64,
        parent: Option<Snowflake>,
    ) -> Result<(), HistoryError> {
        self.write(RelayWrite::Baseline {
            relay: NAME.into(),
            room: room.to_string(),
            position,
            parent: parent.map(|p| p.to_string()),
        })
        .await
        .map(drop)
        .map_err(HistoryError::Store)
    }

    /// A pending lookup owns the prefix strictly before its message. The ordinary
    /// catch-up read resumes after adoption, with the original already in the queue.
    async fn read_room(
        &self,
        room: Snowflake,
        parent: Option<Snowflake>,
        until: Option<Snowflake>,
    ) -> Result<bool, HistoryError> {
        let thread_parent = {
            let scope = self.scope();
            if scope.pending.first(room) != until {
                return Ok(false);
            }
            scope.thread_parent(room, parent)
        };
        let pos = self
            .store
            .read(move |r| r.position(NAME, &room.to_string()))
            .await
            .map_err(|e| HistoryError::Store(e.to_string()))?;
        let Some(pos) = pos else {
            // An unknown thread has no saved interval. The lookup establishes its
            // own baseline below the live message, never at the newest REST copy.
            if until.is_some() {
                return Ok(true);
            }
            let position = self.newest(room).await?;
            if self.scope().pending.contains(room) {
                return Ok(false);
            }
            self.history_baseline(room, position, thread_parent).await?;
            return Ok(true);
        };
        // Earlier versions saved directly listed threads without a parent. Fill only that
        // metadata before the queue drains, preserving the cursor and any hold.
        if pos.parent.is_none() && thread_parent.is_some() {
            self.history_baseline(room, pos.position, thread_parent)
                .await?;
        }
        if pos.held.is_some() {
            return Ok(until.is_none());
        }
        if until.is_some_and(|id| pos.position >= id.seq() - 1) {
            return Ok(true);
        }
        // A thread can have a saved cursor from before its parent was deliberately unwatched.
        // Persist that boundary too, so restarting does not read the intervening messages.
        let position = parent
            .and_then(|p| self.scope().listed.get(&p).and_then(|l| l.added_after))
            .map_or(pos.position, |after| pos.position.max(after));
        if position > pos.position {
            self.write(RelayWrite::Pass {
                relay: NAME.into(),
                room: pos.room.clone(),
                seq: position,
            })
            .await
            .map_err(HistoryError::Store)?;
        }
        let mut gathered: Vec<Value> = Vec::new();
        let mut before = until;
        let mut pages = 0;
        loop {
            let page = self.rest.messages(room, before, 100).await?;
            let len = page.len();
            let mut reached = false;
            let mut oldest: Option<Snowflake> = None;
            for m in page {
                let Some((id, _)) = types::ids(&m) else {
                    continue;
                };
                if before.is_some_and(|b| id >= b) || oldest.is_some_and(|o| id >= o) {
                    return Err(HistoryError::InvalidOrder);
                }
                oldest = Some(id);
                if id.seq() <= position {
                    reached = true;
                } else {
                    gathered.push(m);
                }
            }
            pages += 1;
            if reached || len < 100 {
                break;
            }
            if pages >= PAGES_MAX {
                let reason = "over 10 000 unread messages; the owner may rebaseline it".to_string();
                self.write(RelayWrite::Hold {
                    relay: NAME.into(),
                    room: room.to_string(),
                    reason: reason.clone(),
                })
                .await
                .map_err(HistoryError::Store)?;
                self.alert_held(room, &reason);
                return Ok(until.is_none());
            }
            before = oldest;
        }
        gathered.reverse();
        for m in gathered {
            if self.scope().pending.first(room) != until {
                return Ok(false);
            }
            if !self.take(&m, room, parent, None).await {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn alert_held(&self, room: Snowflake, reason: &str) {
        (self.events)(
            Emit::new(EventKind::RelayHeld, Severity::Warning, true, NAME)
                .with("relay", NAME)
                .with("room", room)
                .with("reason", reason),
        );
    }

    /// A watched channel the bot cannot read leaves scope alone, with its threads and one notice;
    /// the other channels go on. Keep its position and any queued requests until it returns.
    fn unlist(&self, channel: Snowflake, e: &RestError, added_after: Option<i64>) {
        {
            let mut scope = self.scope();
            if let Some(missing) = scope.missing.get_mut(&channel) {
                missing.retry_at = Instant::now() + missing.backoff.next_delay();
                return;
            }
            let previous = scope.listed.remove(&channel);
            scope.threads.retain(|_, parent| *parent != channel);
            let since = previous.and_then(|l| l.added_after).or(added_after);
            scope.missing.insert(channel, Missing::new(since));
        }
        self.publish_scope();
        self.tap_seen(Seen::Unlisted(channel));
        let need = e
            .missing_permission()
            .unwrap_or("View Channel and Read Message History");
        let reason = format!(
            "the bot cannot read channel {channel} ({e}): it needs {need} there; the other \
             channels are read as before"
        );
        log::warn(
            "Discord channel left intake",
            &[("room", &channel), ("reason", &reason)],
        );
        self.alert_held(channel, &reason);
    }

    fn message_gate(
        &self,
        raw: &Value,
        room: Snowflake,
        parent: Option<Snowflake>,
        live: bool,
    ) -> Gate {
        let gate = types::gate(raw, &self.owners);
        // Voice follows `owner` alone: its route binds one user.
        if gate == Gate::Owner
            && types::gate(raw, &[self.owner]) == Gate::Owner
            && let Some(mut command) = types::voice_command(raw, self.owner, live)
        {
            let retired = self
                .tap_retired
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let listed =
                command.action.is_some()
                    && !*retired
                    && parent.is_none()
                    && self.voice
                    && self.rooms_only(&self.jobs.ctx().config.borrow().discord)
                    && self.scope().listed.get(&room).is_some_and(|l| {
                        l.kind == ChannelType::GuildText && l.guild == command.guild
                    });
            if !listed {
                command.action = None;
            }
            if (self.tap.command)(command) {
                return Gate::Pass;
            }
        }
        gate
    }

    /// Queues an owner message or passes anything else (DISC-IN req. 12-14, 22, 24). `read_at` is a
    /// live message's frame read time, `None` for one found by a catch-up read. A queued message
    /// wakes the round from the pipeline ([`Core::arrive`](crate::relay::pipeline::Core::arrive)).
    /// False stops history on an owner message that could not be queued; later passes must not
    /// overtake it.
    async fn take(
        &self,
        raw: &Value,
        room: Snowflake,
        parent: Option<Snowflake>,
        read_at: Option<Instant>,
    ) -> bool {
        let Some((message, _)) = types::ids(raw) else {
            return true;
        };
        match self.message_gate(raw, room, parent, read_at.is_some()) {
            Gate::Pass => {
                if read_at.is_some() && self.scope().catching_up.contains_key(&room) {
                    return true;
                }
                let pass = RelayWrite::Pass {
                    relay: NAME.into(),
                    room: room.to_string(),
                    seq: message.seq(),
                };
                if read_at.is_some() {
                    // Live, and nothing waits on it: the position is queued in order behind the
                    // writes before it, and the Gateway's read loop does not wait for its commit.
                    if let Err(e) = self.store.relay_queued(pass).await {
                        log::warn("Discord pass not queued", &[("error", &e)]);
                    }
                } else if let Err(e) = self.write(pass).await {
                    log::warn("Discord position not saved", &[("error", &e)]);
                    return false;
                }
            }
            Gate::NoContent => {
                let reason = "an owner message arrived without text: enable Message Content Intent"
                    .to_string();
                if let Err(e) = self
                    .write(RelayWrite::Hold {
                        relay: NAME.into(),
                        room: room.to_string(),
                        reason: reason.clone(),
                    })
                    .await
                {
                    log::warn("Discord hold not saved", &[("error", &e)]);
                    return false;
                }
                self.alert_held(room, &reason);
            }
            Gate::Owner => {
                let admission = self.admission.lock().await;
                let (thread_parent, in_snapshot) = {
                    let mut scope = self.scope();
                    if read_at.is_some()
                        && let Some(before) =
                            scope.catching_up.get(&room).and_then(|p| p.overflow_before)
                    {
                        // Leave this owner to history, even after capacity returns. Renew the
                        // fence because an in-flight history snapshot may not include it yet.
                        scope.fence(room, parent, Some(before.min(message.seq())));
                        return false;
                    }
                    (
                        scope.thread_parent(room, parent),
                        scope.in_snapshot(room, message, read_at.is_some()),
                    )
                };
                let arrival = Arrival {
                    in_snapshot,
                    room: room.to_string(),
                    message: message.to_string(),
                    seq: message.seq(),
                    parent: thread_parent.map(|p| p.to_string()),
                    raw: raw.to_string(),
                };
                match self.pipeline.arrive(arrival, read_at, &self.wake).await {
                    Ok(Arrived::Full) => {
                        // Renew even an existing fence: an in-progress read cannot finish it.
                        self.scope()
                            .overflow(room, parent, message, read_at.is_some());
                        return false;
                    }
                    Err(e) => {
                        drop(admission);
                        log::warn("owner message not queued", &[("error", &e)]);
                        self.flag(true).await;
                        return false;
                    }
                    Ok(_) if in_snapshot => {
                        self.scope().consume_snapshot(room, message, Gate::Owner);
                    }
                    Ok(_) => {}
                }
            }
        }
        true
    }

    /// A live message (DISC-IN req. 22): scope, gate, then the durable queue, which the hand-off
    /// may overlap (decision 15, [`Core::arrive`](crate::relay::pipeline::Core::arrive)).
    async fn arrive(&self, raw: Value, read_at: Instant) {
        let Some((message, channel)) = types::ids(&raw) else {
            return;
        };
        // A non-owner starter can arrive before the active listing is published,
        // or while an earlier owner still fences this channel.
        if message == channel && types::gate(&raw, &self.owners) == Gate::Pass {
            let _admission = self.admission.lock().await;
            let mut scope = self.scope();
            if !scope.pending.has_original(channel, message) {
                scope.consume_snapshot(channel, message, Gate::Pass);
            }
        }
        let room = {
            let scope = self.scope();
            if scope.pending.contains(channel) {
                InScope::No
            } else {
                scope.room(channel)
            }
        };
        let parent = match room {
            InScope::Listed => None,
            InScope::Thread(parent) => Some(parent),
            InScope::No => {
                if self.settings().follow_threads && types::gate(&raw, &self.owners) == Gate::Owner
                {
                    self.defer_lookup(channel, message, &raw).await;
                }
                return;
            }
        };
        // Its own MESSAGE_CREATE: any thread started from it is shown from here on.
        if parent.is_none() && types::gate(&raw, &self.owners) == Gate::Owner {
            self.threadless.request(message);
        }
        self.take(&raw, channel, parent, Some(read_at)).await;
        self.shared.set(|h| h.last_event_ms = Some(now_ms()));
    }

    /// Thread changes (DISC-IN req. 9): a new thread under a listed parent is followed from its
    /// start; an archived or deleted one is no longer followed (its queue still drains).
    async fn thread_changed(&self, kind: &str, data: &Value) {
        if !self.settings().follow_threads {
            return;
        }
        let Some(thread) = str_field(data, "id").and_then(Snowflake::parse) else {
            return;
        };
        let parent = str_field(data, "parent_id").and_then(Snowflake::parse);
        let archived = data
            .get("thread_metadata")
            .and_then(|m| m.get("archived"))
            .and_then(Value::as_bool)
            == Some(true);
        if kind == "THREAD_DELETE" || archived {
            let _admission = self.admission.lock().await;
            let mut scope = self.scope();
            scope.threads.remove(&thread);
            scope.first_snapshots.remove(&thread);
            return;
        }
        let Some(parent) = parent else {
            return;
        };
        let fresh = {
            let mut scope = self.scope();
            if !scope.listed.contains_key(&parent) {
                return;
            }
            let fresh = scope.follow_thread(thread, parent);
            if scope.pending.discovered(thread) {
                self.lookup_changed.notify_one();
                return;
            }
            fresh
        };
        if !fresh {
            return;
        }
        match self
            .write(RelayWrite::Baseline {
                relay: NAME.into(),
                room: thread.to_string(),
                position: thread.seq().max(Snowflake::at_ms(self.started_ms)),
                parent: Some(parent.to_string()),
            })
            .await
        {
            // THREAD_CREATE also announces existing threads the bot can now see.
            Ok(RelayDone::NewBaseline(id))
                if id == thread.seq()
                    && kind == "THREAD_CREATE"
                    && data["newly_created"] == true =>
            {
                let mut scope = self.scope();
                if scope
                    .listed
                    .get(&parent)
                    .is_some_and(|p| p.forum() && p.added_after.is_none_or(|after| id > after))
                {
                    scope.snapshot(thread, parent, id..=id);
                }
            }
            Ok(_) => {}
            Err(e) => {
                log::warn("Discord thread baseline not saved", &[("error", &e)]);
                self.shared.set(|h| h.last_error = Some(e));
                self.flag(true).await;
                self.wake.notify_one();
            }
        }
    }

    /// Hands queued messages on, lowest first per room (DISC-IN req. 26-27, 40, 43, 49).
    async fn drain(self: &Arc<Self>) -> Result<(), String> {
        let snapshot = self.scope().revision;
        let me = Arc::clone(self);
        self.pipeline
            .drain(move |row| {
                let me = Arc::clone(&me);
                async move {
                    match me.queue_scope(&row, snapshot) {
                        QueueScope::Listed => me.handle(&row).await,
                        QueueScope::Waiting => Ok(Step::Deferred),
                        QueueScope::Removed => {
                            log::info("queued message left scope; dropped", &[("room", &row.room)]);
                            me.pipeline.finish(&row.room, &row.message, None).await?;
                            Ok(Step::Done)
                        }
                    }
                }
            })
            .await
    }

    /// Whether the row's channel, or a thread's parent, is listed on this connection and watched by
    /// the config in force. A channel the owner dropped is out once that config is applied, when
    /// the picker reports the change, not only once [`Self::rewatch`] has followed it.
    fn queue_scope(&self, row: &QueueRow, snapshot: u64) -> QueueScope {
        let config = self.jobs.ctx().config.borrow();
        let scope = self.scope();
        let Some(room) = Snowflake::parse(&row.room) else {
            return QueueScope::Removed;
        };
        let Some(watch) = queue_watch(
            &config.discord.channels,
            config.discord.follow_threads,
            room,
            row.parent.as_deref(),
        ) else {
            return QueueScope::Removed;
        };
        if !scope.listed.contains_key(&watch)
            || scope
                .drain_before(room, snapshot)
                .is_some_and(|before| row.seq >= before)
        {
            return QueueScope::Waiting;
        }
        QueueScope::Listed
    }

    pub(super) fn watches_command_room(&self, channel: Snowflake, thread_only: bool) -> bool {
        let room = {
            let scope = self.scope();
            match scope.room(channel) {
                InScope::Listed
                    if !thread_only
                        || scope
                            .listed
                            .get(&channel)
                            .is_some_and(|listed| listed.kind.is_thread()) =>
                {
                    Some(channel)
                }
                InScope::Thread(parent) => Some(parent),
                _ => None,
            }
        };
        room.is_some_and(|channel| {
            self.jobs
                .ctx()
                .config
                .borrow()
                .discord
                .channels
                .contains(&channel)
        })
    }

    /// The room is watched now, and the owner's accounts are still those this intake started with.
    pub(super) fn command_allowed(&self, channel: Snowflake) -> bool {
        self.watches_command_room(channel, false)
            && self.rooms_only(&self.jobs.ctx().config.borrow().discord)
    }

    fn command_refused(&self) -> String {
        match self.language {
            Language::Korean => "여기서는 이 명령을 사용할 수 없습니다.".into(),
            Language::English => "This command is not available here.".into(),
        }
    }

    async fn command_action(
        &self,
        command: NativeCommand,
        channel: Snowflake,
        owner: bool,
        sent_ms: i64,
    ) -> CommandAction {
        match command {
            NativeCommand::Board(_) | NativeCommand::Workflow(..)
                if !owner || !self.command_allowed(channel) =>
            {
                CommandAction::Refuse(self.command_refused())
            }
            NativeCommand::Board(Some(command)) => CommandAction::Board(command),
            NativeCommand::Board(None) => CommandAction::Refuse(match self.language {
                Language::Korean => {
                    "사용법: /board work, usage, workers, alerts, refresh, channels, models 또는 assignments".into()
                }
                Language::English => {
                    "Usage: /board work, usage, workers, alerts, refresh, channels, models or assignments".into()
                }
            }),
            NativeCommand::Superkit(command) => CommandAction::Superkit(if !owner {
                Command::OwnerOnly
            } else if !self.watches_command_room(channel, false) {
                Command::OutsideWatch
            } else {
                command
            }),
            NativeCommand::UsageReset(command) if owner && self.command_allowed(channel) => {
                CommandAction::UsageReset(command)
            }
            NativeCommand::UsageReset(_) => CommandAction::Refuse(self.command_refused()),
            NativeCommand::WorkResume if !owner => {
                CommandAction::Refuse("Only the owner can resume a work goal.".into())
            }
            NativeCommand::WorkResume if !self.watches_command_room(channel, true) => {
                CommandAction::Refuse("Run /work-resume in the watched Discord work thread.".into())
            }
            NativeCommand::WorkResume if !crate::relay::stop::fresh(Some(sent_ms), now_ms()) => {
                CommandAction::Refuse("That /work-resume command is no longer fresh.".into())
            }
            NativeCommand::WorkResume => {
                match self
                    .lanes
                    .paused_thread_target(&channel.to_string(), sent_ms)
                    .await
                {
                    Ok((key, selected)) => CommandAction::Resume(key, selected),
                    Err(why) => CommandAction::Refuse(why),
                }
            }
            NativeCommand::Workflow(workflow, _)
                if !crate::relay::stop::fresh(Some(sent_ms), now_ms()) =>
            {
                let name = workflow.name();
                CommandAction::Refuse(match self.language {
                    Language::Korean => {
                        format!("요청이 너무 오래되어 /{name}을 시작하지 않았습니다.")
                    }
                    Language::English => {
                        format!("/{name} was not started: that command is no longer fresh.")
                    }
                })
            }
            NativeCommand::Workflow(workflow, Some(task)) => {
                CommandAction::Workflow(workflow, task)
            }
            NativeCommand::Workflow(workflow, None) => {
                let name = workflow.name();
                CommandAction::Refuse(match self.language {
                    Language::Korean => {
                        format!("사용법: /{name} task:<할 일> (1~{}자)", types::TASK_MAX)
                    }
                    Language::English => format!(
                        "Usage: /{name} task:<what to do> (1 to {} characters)",
                        types::TASK_MAX
                    ),
                })
            }
        }
    }

    /// The message a `/board` command shows: the card the panel's button opens.
    async fn board_reply(
        &self,
        command: BoardCommand,
        channel: Snowflake,
        guild: Option<Snowflake>,
    ) -> Value {
        let (lang, enabled, home) = {
            let config = self.jobs.ctx().config.borrow();
            (
                config.hub.language,
                config.ops.destination.is_some(),
                config.discord.guild,
            )
        };
        let mut answer = if enabled {
            let panel = |action| self.jobs.ops_press(action, channel);
            match command {
                BoardCommand::Work => return self.work_page(0, lang).await,
                BoardCommand::Models => return self.models_page(guild, lang),
                BoardCommand::Assignments => return self.assignments_page(guild, lang).await,
                BoardCommand::Usage => panel(PanelAction::Usage).await,
                BoardCommand::Workers => panel(PanelAction::Workers).await,
                BoardCommand::Alerts(on) => self.jobs.set_alerts(on).await,
                BoardCommand::Refresh => self.jobs.refresh_panel().await,
                BoardCommand::Channels if home.is_none() || guild != home => {
                    render::private(crate::jobs::ops::panel::watch_refusal(lang))
                }
                BoardCommand::Channels => panel(PanelAction::Watch).await,
            }
        } else {
            // The buttons on these cards work only with a panel.
            render::private(match lang {
                Language::Korean => "상황판이 꺼져 있어요. `[ops] destination`을 설정해 주세요.",
                Language::English => "The ops panel is off. Set `[ops] destination` to use it.",
            })
        };
        answer.get_mut("data").map_or_default(Value::take)
    }

    async fn resume_reply(
        &self,
        channel: Snowflake,
        key: &str,
        selected: &Arc<Snapshot>,
    ) -> String {
        // The watch list may have changed while Discord acknowledged.
        if !self.watches_command_room(channel, true) {
            return "The Discord work thread is no longer watched.".into();
        }
        match self
            .lanes
            .resume_paused_thread(&channel.to_string(), key, selected)
            .await
        {
            Ok(()) => "The Tern goal resumed.".into(),
            Err(why) => format!("The Tern goal was not confirmed resumed: {why}"),
        }
    }

    async fn workflow_reply(
        &self,
        channel: Snowflake,
        id: Snowflake,
        workflow: Workflow,
        task: &str,
    ) -> String {
        let thread = self.watches_command_room(channel, true);
        let (Ok(result) | Err(result)) = self
            .lanes
            .discord_workflow(channel, id, thread, workflow, task)
            .await;
        let mut reply = format!("/{} · {result}", workflow.name());
        if let Some((end, _)) = reply.char_indices().nth(1900) {
            reply.truncate(end);
        }
        reply
    }

    async fn command_interaction(&self, interaction: CommandInteraction, read_at: Instant) {
        if !self.buttons || interaction.application != self.application {
            return;
        }
        let channel = interaction.channel;
        let owner =
            interaction.user.is_some_and(|u| self.owners.contains(&u)) && !interaction.user_is_bot;
        let sent_ms = interaction.id.sent_ms();
        let deadline = tokio::time::Instant::from_std(read_at) + CALLBACK_BUDGET;
        let action = self
            .command_action(interaction.command, channel, owner, sent_ms)
            .await;
        let deferred = matches!(
            action,
            CommandAction::Board(_)
                | CommandAction::Superkit(Command::Set(_))
                | CommandAction::UsageReset(_)
                | CommandAction::Resume(..)
                | CommandAction::Workflow(..)
        );
        let outcome = async {
            if deferred {
                // Mutate only after Discord takes the interaction. Discord rejects a second
                // callback for that interaction, even across reconnects or hub restarts.
                self.rest
                    .callback_until(
                        interaction.id,
                        &interaction.token,
                        super::private_response(None),
                        deadline,
                    )
                    .await?;
            }
            let reply = match action {
                CommandAction::Board(command) if self.command_allowed(channel) => {
                    let message = self.board_reply(command, channel, interaction.guild).await;
                    return self
                        .rest
                        .edit_original(self.application, &interaction.token, message)
                        .await;
                }
                CommandAction::Superkit(command) => {
                    self.pipeline
                        .superkit_reply(
                            command,
                            &channel.to_string(),
                            &interaction.id.to_string(),
                            sent_ms,
                        )
                        .await
                }
                // The owner or watch list may have changed while Discord acknowledged.
                CommandAction::UsageReset(command) if self.command_allowed(channel) => {
                    self.pipeline
                        .usage_reset_reply(
                            command,
                            &channel.to_string(),
                            &interaction.id.to_string(),
                            Some(sent_ms),
                            owner,
                        )
                        .await
                }
                CommandAction::Workflow(workflow, task) if self.command_allowed(channel) => {
                    self.workflow_reply(channel, interaction.id, workflow, &task)
                        .await
                }
                CommandAction::Board(_)
                | CommandAction::UsageReset(_)
                | CommandAction::Workflow(..) => self.command_refused(),
                CommandAction::Resume(key, selected) => {
                    self.resume_reply(channel, &key, &selected).await
                }
                CommandAction::Refuse(why) => why,
            };
            if deferred {
                self.rest
                    .edit_original(
                        self.application,
                        &interaction.token,
                        json!({"content": crate::sys::secrets::mask(&reply)}),
                    )
                    .await
            } else {
                self.rest
                    .callback_until(
                        interaction.id,
                        &interaction.token,
                        super::private_response(Some(
                            crate::sys::secrets::mask(&reply).into_owned(),
                        )),
                        deadline,
                    )
                    .await
            }
        }
        .await;
        if let Err(e) = outcome {
            log::warn("Discord command response failed", &[("error", &e)]);
        }
    }

    async fn handle(self: &Arc<Self>, row: &QueueRow) -> Result<Step, String> {
        let (inbound, read_at) = match self.pipeline.prepare_inbound(row).await? {
            std::ops::ControlFlow::Break(step) => return Ok(step),
            std::ops::ControlFlow::Continue(ready) => ready,
        };
        // An answer to an open question goes there first (DISC-IN req. 40; DISC-OUT req. 71).
        if self.answer_by_text(row, &inbound).await {
            self.pipeline.taken(row).await?;
            return Ok(Step::Done);
        }
        // Only a reply not taken by a card can still be a Superkit command.
        if inbound.reply_to.is_some()
            && let Some(step) = self.pipeline.superkit(row, &inbound).await?
        {
            return Ok(step);
        }
        // A configured work session can claim any snowflake. Only Discord's watch
        // scope can attest that it really names a thread, including a listed one.
        let source =
            if Snowflake::parse(&row.room).is_some_and(|c| self.watches_command_room(c, true)) {
                HandoffSource::Thread
            } else {
                HandoffSource::Room
            };
        let step = self
            .pipeline
            .hand_off(row, &inbound, read_at, source)
            .await?;
        if let Step::OwnerInterval { previous_ms, at_ms } = step
            && at_ms.saturating_sub(previous_ms) >= crate::jobs::duration_ms(self.settings().away)
        {
            self.digest(previous_ms);
        }
        Ok(step)
    }
}

/// A queued parent is metadata, not authority to fall back from an unavailable direct watch
/// or to keep a removed thread when following is disabled.
fn queue_watch(
    channels: &[Snowflake],
    follow_threads: bool,
    room: Snowflake,
    parent: Option<&str>,
) -> Option<Snowflake> {
    if channels.contains(&room) {
        return Some(room);
    }
    parent
        .filter(|_| follow_threads)
        .and_then(Snowflake::parse)
        .filter(|p| channels.contains(p))
}

fn workflow_command(workflow: Workflow, description: &str) -> (&'static str, Value) {
    let name = workflow.name();
    let command = json!({
        "type": CommandType::ChatInput,
        "name": name,
        "description": description,
        "contexts": [InteractionContextType::Guild],
        "options": [{
            "type": CommandOptionType::String,
            "name": "task",
            "description": "What the workflow should work on",
            "required": true,
            "min_length": 1,
            "max_length": types::TASK_MAX
        }]
    });
    (name, command)
}

/// `/board`: a subcommand for each ops panel view or action it offers.
fn board_command() -> (&'static str, Value) {
    let name = "board";
    let view = |name: &str, description: &str| {
        json!({
            "type": CommandOptionType::SubCommand,
            "name": name,
            "description": description
        })
    };
    let command = json!({
        "type": CommandType::ChatInput,
        "name": name,
        "description": "Use the ops panel from this channel",
        "contexts": [InteractionContextType::Guild],
        "options": [
            view("work", "List work sessions, with Stop buttons"),
            view("usage", "Show every usage limit"),
            view("workers", "Choose a worker to see its details"),
            {
                "type": CommandOptionType::SubCommand,
                "name": "alerts",
                "description": "Turn alerts on, or off for a while",
                "options": [{
                    "type": CommandOptionType::String,
                    "name": "state",
                    "description": "On, or off for the configured mute time",
                    "required": true,
                    "choices": [{"name": "on", "value": "on"}, {"name": "off", "value": "off"}]
                }]
            },
            view("refresh", "Refresh the ops panel"),
            view("channels", "Choose the channels Cataly watches"),
            view("models", "Change the model of a running session"),
            view("assignments", "Choose the model that handles a category")
        ]
    });
    (name, command)
}

/// Registration must not hold up ordinary Gateway intake.
async fn register_commands(rest: Arc<Rest>, application: Snowflake) {
    let superkit = "superkit";
    let work_resume = "work-resume";
    let usage_reset = "usage-reset";
    for (name, command) in [
        (
            superkit,
            json!({
                "type": CommandType::ChatInput,
                "name": superkit,
                "description": "Check or change Superkit for new Cataly-hosted sessions",
                "contexts": [InteractionContextType::Guild, InteractionContextType::BotDm],
                "options": [{
                    "type": CommandOptionType::String,
                    "name": "setting",
                    "description": "Check the Superkit setting or turn it on or off",
                    "choices": [{"name": "on", "value": "on"}, {"name": "off", "value": "off"}, {"name": "status", "value": "status"}]
                }]
            }),
        ),
        (
            work_resume,
            json!({
                "type": CommandType::ChatInput,
                "name": work_resume,
                "description": "Resume the paused Tern goal in this work thread",
                "contexts": [InteractionContextType::Guild]
            }),
        ),
        (
            usage_reset,
            json!({
                "type": CommandType::ChatInput,
                "name": usage_reset,
                "description": "List saved usage resets or use one for a specific account",
                "contexts": [InteractionContextType::Guild, InteractionContextType::BotDm],
                "options": [
                    {
                        "type": CommandOptionType::String,
                        "name": "account",
                        "description": "Reset from /usage-reset (provider/numeric-id or provider/numeric-id:reset-id)",
                        "required": false
                    },
                    {
                        "type": CommandOptionType::Integer,
                        "name": "count",
                        "description": "Number of saved resets to use for this account",
                        "required": false,
                        "choices": [{"name": "Use 1 saved reset", "value": 1}]
                    }
                ]
            }),
        ),
    ]
    .into_iter()
    .chain([board_command()])
    .chain(types::WORKFLOWS.map(|(workflow, description)| workflow_command(workflow, description)))
    {
        match tokio::time::timeout(
            Duration::from_secs(5),
            rest.register_command(application, command),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::warn(
                "Discord command not registered",
                &[("command", &name), ("error", &e)],
            ),
            Err(_) => log::warn(
                "Discord command registration timed out",
                &[("command", &name)],
            ),
        }
    }
}

async fn gateway_url(rest: &Rest, settings: &DiscordSettings) -> Result<Base, Stop> {
    if settings.api_base.is_none() {
        return Base::socket("wss://gateway.discord.gg").map_err(Stop::Fatal);
    }
    let url = rest
        .gateway_url()
        .await
        .map_err(|e| rest_stop("reading the Gateway URL", &e))?;
    Base::socket(&url).map_err(Stop::Fatal)
}

/// The bot account and application checks (DISC-IN req. 1-2; DISC-OUT req. 68): the bot ID, the
/// application ID, and whether buttons arrive over the Gateway.
async fn account(rest: &Rest, owners: &[Snowflake]) -> Result<(Snowflake, Snowflake, bool), Stop> {
    let me = rest
        .me()
        .await
        .map_err(|e| rest_stop("reading the bot account", &e))?;
    let bot = str_field(&me, "id")
        .and_then(Snowflake::parse)
        .ok_or_else(|| Stop::Retry("Discord named no bot ID".into()))?;
    if me.get("bot").and_then(Value::as_bool) != Some(true) {
        return Err(Stop::Fatal("the token is not a bot account".into()));
    }
    if owners.contains(&bot) {
        return Err(Stop::Fatal("the configured owner is the bot itself".into()));
    }
    let app = rest
        .application()
        .await
        .map_err(|e| rest_stop("reading the application", &e))?;
    let flags = app.get("flags").and_then(Value::as_u64).unwrap_or(0);
    if !ApplicationFlags::from_bits_retain(flags).intersects(
        ApplicationFlags::GATEWAY_MESSAGE_CONTENT
            | ApplicationFlags::GATEWAY_MESSAGE_CONTENT_LIMITED,
    ) {
        return Err(Stop::Fatal(
            "enable Message Content Intent for the bot in the Discord Developer Portal".into(),
        ));
    }
    let application = str_field(&app, "id")
        .and_then(Snowflake::parse)
        .unwrap_or(bot);
    let buttons = str_field(&app, "interactions_endpoint_url").is_none_or(str::is_empty);
    Ok((bot, application, buttons))
}

impl<T: Runtime> Handler for Arc<Intake<T>> {
    async fn established(&self, resumed: bool) {
        self.threadless.established(resumed);
        // A new connection is a chance to recover dropped watches before reading history.
        if resumed || self.shared.health().connected_ms.is_some() {
            for missing in self.scope().missing.values_mut() {
                missing.retry_at = Instant::now();
            }
        }
        *self
            .established
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
        self.flag(true).await;
        *self
            .catch_up_backoff
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = (CATCH_UP_BACKOFF, None);
        self.shared.set(|h| {
            h.state = "connected".into();
            h.connected_ms = Some(now_ms());
            h.caught_up = false;
            h.reason = None;
        });
        log::info("Discord Gateway ready", &[("resumed", &resumed)]);
        self.tap_seen(Seen::Up {
            bot: self.bot.0.get(),
            resumed,
        });
        self.wake.notify_one();
    }

    async fn dispatch(&self, kind: &str, data: Value, read_at: Instant) {
        self.threadless.dispatch(kind, &data);
        match kind {
            "MESSAGE_CREATE" => self.arrive(data, read_at).await,
            "THREAD_CREATE" | "THREAD_UPDATE" | "THREAD_DELETE" => {
                self.thread_changed(kind, &data).await;
            }
            "INTERACTION_CREATE" => {
                if let Some(press) = types::Press::parse(&data, read_at) {
                    let me = Arc::clone(self);
                    crate::sys::spawn_detached(async move { me.press(press).await });
                } else if let Some(interaction) = CommandInteraction::parse(&data) {
                    let me = Arc::clone(self);
                    crate::sys::spawn_detached(async move {
                        me.command_interaction(interaction, read_at).await;
                    });
                }
            }
            kind if DISPATCHES.contains(&kind) => {
                self.tap_seen(Seen::Dispatch(kind, &data));
            }
            // Edits and deletions are never delivered (DISC-IN req. 15).
            _ => {}
        }
    }

    fn link(&self, down: Option<&str>) {
        if down.is_some() {
            self.threadless.down();
            self.tap_seen(Seen::Down);
        }
        self.shared.set(|h| match down {
            Some(why) => {
                if h.state == "connected" {
                    h.state = "connecting".into();
                }
                h.caught_up = false;
                h.last_error = Some(why.to_string());
            }
            None => h.state = "connected".into(),
        });
    }

    fn pulse(&self, answered: bool) {
        self.threadless.pulse(answered);
    }
}

/// How long from `now` until typing shows again: zero when it is due, `None` when no turn runs or
/// the turn (started at `started`) reaches [`TYPING_MAX`] before the next renewal. A renewal comes
/// [`TYPING_EVERY`] after the last typing (`typed`); with none, at once.
fn typing_wait(
    now: Instant,
    running: bool,
    started: Option<Instant>,
    typed: Option<Instant>,
) -> Option<Duration> {
    let next = typed.map_or(now, |t| (t + TYPING_EVERY).max(now));
    let capped = started.is_some_and(|s| next.saturating_duration_since(s) >= TYPING_MAX);
    (running && !capped).then(|| next.saturating_duration_since(now))
}

/// The automatic presence (`[discord] presence = "auto"`): Cataly's newest state, published for
/// the Gateway, which paces what it shows ([`gateway::PRESENCE_GAP`]). It is compared by state,
/// so a round that finds the same state builds and publishes nothing.
struct Presence {
    shown: watch::Sender<UpdatePresence>,
    state: (LeadState, Language),
}

impl Presence {
    fn new(state: LeadState, lang: Language) -> Self {
        Self {
            shown: watch::channel(gateway::presence_of(state, lang)).0,
            state: (state, lang),
        }
    }

    /// What the Gateway shows, following each change.
    fn follow(&self) -> watch::Receiver<UpdatePresence> {
        self.shown.subscribe()
    }

    /// Publishes `state` when it differs from the last one.
    fn show(&mut self, state: LeadState, lang: Language) {
        if self.state != (state, lang) {
            self.shown.send_replace(gateway::presence_of(state, lang));
            self.state = (state, lang);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_threads_keep_their_parent_without_inheriting_a_watch() {
        let room = id("700000000000000007").unwrap();
        let parent = id("600000000000000001").unwrap();
        let info =
            |kind: u8| Listed::from_info(&json!({"type": kind, "parent_id": parent.to_string()}));
        let mut scope = Scope::default();
        for kind in [10, 11, 12] {
            scope.listed.insert(room, info(kind));
            assert_eq!(scope.thread_parent(room, None), Some(parent));
            assert!(matches!(scope.room(room), InScope::Listed));
            assert!(matches!(scope.room(parent), InScope::No));
        }
        for kind in [0, 5, 15, 16] {
            assert_eq!(info(kind).thread_parent, None, "a category is not a parent");
        }

        // Following and listing can overlap during a reload. The thread keeps its own
        // catch-up boundary, not the one from a newly added parent channel.
        scope.follow_thread(room, parent);
        scope.fence_scope();
        assert_eq!(scope.catching_up.get(&room).unwrap().parent, None);
        let saved = parent.to_string();
        let watch =
            |channels: &[Snowflake], follow| queue_watch(channels, follow, room, Some(&saved));
        assert_eq!(watch(&[parent, room], true), Some(room));
        assert_eq!(watch(&[room], false), Some(room));
        assert_eq!(watch(&[parent], false), None);
        assert_eq!(watch(&[parent], true), Some(parent));
    }

    /// The automatic presence publishes each new state, and nothing for the same state again.
    #[test]
    fn the_presence_publishes_only_a_new_state() {
        let ko = Language::Korean;
        let mut presence = Presence::new(LeadState::Idle, ko);
        let mut seen = presence.follow();
        presence.show(LeadState::Idle, ko);
        assert!(!seen.has_changed().unwrap(), "the same state sends nothing");
        presence.show(LeadState::Working, ko);
        let now = json!(seen.borrow_and_update().d);
        assert_eq!(now["status"], "online");
        assert_eq!(now["activities"][0]["state"], "Cataly: 작업 중");
        presence.show(LeadState::Held, ko);
        let now = json!(seen.borrow_and_update().d);
        assert_eq!(now["status"], "dnd");
        assert_eq!(now["activities"][0]["state"], "Cataly: 보류");
        presence.show(LeadState::Held, Language::English);
        assert_eq!(
            json!(seen.borrow_and_update().d)["activities"][0]["state"],
            "Cataly: held"
        );
        let of = |s| json!(gateway::presence_of(s, ko).d);
        assert_eq!(of(LeadState::Asleep)["status"], "idle");
        assert_eq!(of(LeadState::Off)["activities"], serde_json::json!([]));
    }

    /// Typing is renewed exactly every 8 s while a turn runs, and stops once that turn has run for
    /// 30 minutes or when no turn runs.
    #[test]
    fn typing_is_renewed_during_a_turn_for_at_most_thirty_minutes() {
        let start = Instant::now();
        let secs = Duration::from_secs;
        let at = |m: u64, s: u64| start + Duration::from_mins(m) + secs(s);
        let started = Some(start);
        assert_eq!(
            typing_wait(start, true, started, None),
            Some(Duration::ZERO)
        );
        // The wait runs to the renewal itself, not to the next 3 s round.
        assert_eq!(
            typing_wait(at(0, 5), true, started, Some(start)),
            Some(secs(3))
        );
        assert_eq!(
            typing_wait(at(0, 8), true, started, Some(start)),
            Some(Duration::ZERO)
        );
        assert_eq!(
            typing_wait(at(0, 11), true, started, Some(start)),
            Some(Duration::ZERO)
        );
        assert_eq!(
            typing_wait(at(29, 51), true, started, Some(at(29, 43))),
            Some(Duration::ZERO)
        );
        // A renewal that would fall at 30 minutes or later is not waited for.
        assert_eq!(
            typing_wait(at(29, 53), true, started, Some(at(29, 52))),
            None
        );
        assert_eq!(typing_wait(at(30, 0), true, started, None), None);
        assert_eq!(typing_wait(start, false, started, None), None);
    }
}
