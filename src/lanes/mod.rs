//! Lanes (DESIGN 1, 2.2; LANE, EVR, WS oversight and COORD addresses of milestone 3a): one actor per
//! lane key that serialises lifecycle actions, the lane record in the store, the start sequence with
//! the model check and an OMP goal, reports with evidence, done checks, lead-to-lane messages through
//! the lane's inbox, thread routing and posting, and oversight.
//!
//! Who may do what is decided here by the caller the hub assigned (DESIGN 9.1): the owner and the
//! lead run lifecycle operations; a lane, through its bridge connection, only reports, records steps,
//! claims completion and registers worktrees for itself (LANE req. 1, 53; OPC-57).

mod alerts;
pub(crate) mod attach;
pub(crate) mod board;
pub(crate) mod bots;
pub(crate) mod checks;
mod cleanup;
mod counts;
mod desk;
pub(crate) mod docs;
pub(crate) mod evidence;
mod git;
mod life;
mod model;
pub(crate) mod oversight;
mod preservation;
mod proof;
pub(crate) use proof::{ProofCard, ProofReceipt, ProofRender, ProofStatus};
mod queue;
pub(crate) mod record;
mod recovery;
mod remote;
pub(crate) use remote::{MemorySource, checkout_root as memory_checkout_root};
mod reopen;
mod replies;
mod starts;
mod startup;
mod status;
mod supervisor;
mod thread_start;
mod workflow;
mod workspace;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, Notify, OnceCell, OwnedMutexGuard, RwLock, watch};

use crate::config::{Config, Language};
use crate::host::continuation::Continuation;
use crate::host::inbox::{HUB_SENDER, Mailbox, Message, Note, Receipt, ReceiptState};
use crate::host::lead::{Events, Factory};
use crate::host::{Control, DialogOpening, Runtime, Status, Workflow, inbox};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::omp::Omp;
use crate::params as p;
use crate::relay::discord::Snowflake;
use crate::store::lanes::{LaneDone, LaneRow, LaneWrite, Revision};
use crate::store::lead::OwnerAdmission;
use crate::store::{Store, StoreError};
use crate::sys::latency::Latency;
use crate::sys::now_ms;
use record::{OpenInput, Record, State};
use thread_start::ThreadStart;

/// An action waits this long for its turn on a lane (LANE req. 31, EVR req. 60).
const TURN_WAIT: Duration = Duration::from_secs(30);
/// Transcript entries a read returns by default and at most (LANE req. 33).
const READ_DEFAULT: usize = 20;
const READ_MAX: usize = 40;
/// Report text in the lead's wake line (EVR req. 17).
const WAKE_TEXT: usize = 500;
/// The kickoff line the lead gives a new thread, in characters.
const KICKOFF_MAX: usize = 1000;

enum SendMode {
    Ordinary,
    Steer,
    Workflow(Workflow),
}

pub(crate) type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The outcome of one thread post (MSG-05).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Posted {
    Confirmed,
    Rejected(String),
    Uncertain(String),
}

/// Where a lane stands as its thread and the ops panel show it, made from the stored lane state
/// alone (DESIGN 12.2 C17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThreadStatus {
    Working,
    NeedsYou,
    Done,
}

impl ThreadStatus {
    pub(crate) const ALL: [Self; 3] = [Self::Working, Self::NeedsYou, Self::Done];

    pub(crate) fn of(state: State) -> Self {
        match state {
            State::Running | State::Rejected | State::Starting => Self::Working,
            State::Held | State::Claimed | State::Closing => Self::NeedsYou,
            State::Closed => Self::Done,
        }
    }

    /// The status in the owner's language: a forum tag's name and the panel's word.
    pub(crate) fn word(self, lang: Language) -> &'static str {
        match (self, lang) {
            (Self::Working, Language::Korean) => "진행",
            (Self::Working, Language::English) => "In progress",
            (Self::NeedsYou, Language::Korean) => "확인 필요",
            (Self::NeedsYou, Language::English) => "Needs you",
            (Self::Done, Language::Korean) => "끝남",
            (Self::Done, Language::English) => "Done",
        }
    }

    /// The status a forum tag of this name stands for, in either language.
    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| {
            [Language::Korean, Language::English]
                .into_iter()
                .any(|l| s.word(l) == name)
        })
    }
}

/// A channel known to have no category follows the global policy. A failed lookup
/// with no prior answer cannot establish that it is safe to publish proof details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Category {
    Known(Option<Snowflake>),
    Unresolved,
}

impl Category {
    fn id(self) -> Option<Snowflake> {
        match self {
            Self::Known(id) => id,
            Self::Unresolved => None,
        }
    }
}

/// Resolve the category outside the store; consult the live policy at cutover.
#[derive(Clone, Debug)]
pub(crate) struct ReplyThreads {
    config: watch::Receiver<Arc<Config>>,
    category: Option<Snowflake>,
}

impl ReplyThreads {
    pub(crate) fn permits(&self, claimed: bool) -> bool {
        let cfg = self.config.borrow();
        cfg.discord.follow_threads && (!claimed || cfg.lead_takes_lane_threads(self.category))
    }
}

/// What lanes need from the relay for their threads (DISC-OUT-11 to 13, EVR-14).
pub(crate) trait Threads: Send + Sync {
    /// Posts `text` once (the seed makes the nonce) into a thread, with `files` attached to its
    /// last part.
    fn post<'a>(
        &'a self,
        thread: &'a str,
        text: &'a str,
        seed: &'a str,
        files: &'a [attach::File],
    ) -> BoxFut<'a, Posted>;
    /// Shows the lane's status on its thread, read fresh: a forum post's tag; a thread elsewhere
    /// keeps its title. A thread is never archived.
    fn status<'a>(
        &'a self,
        thread: &'a str,
        status: ThreadStatus,
    ) -> BoxFut<'a, Result<(), String>>;
    /// An acknowledged native command has no source message. With a message, check its source (DISC-IN-22): a
    /// post in the work-session forum with the working status, else a thread on the message.
    /// `alone`: the message already has another work session's thread (Discord gives a message
    /// one), so this one starts beside it. Return as soon as Discord acknowledges the thread;
    /// the lane journals it before doing any separate writes. `Err((uncertain, why))`.
    fn create<'a>(
        &'a self,
        room: &'a str,
        message: Option<&'a str>,
        title: &'a str,
        alone: bool,
    ) -> BoxFut<'a, Result<NewThread, (bool, String)>>;
    /// The Discord category of the channel a thread sits in (of the channel itself when `room` is
    /// no thread), for `[cataly.categories]`.
    fn category<'a>(&'a self, room: &'a str) -> BoxFut<'a, Category>;
    /// The current routing observation, if this transport has one. Status never fetches it.
    fn cached_category(&self, _room: Snowflake) -> Option<Category> {
        None
    }
    /// Replaces the receipt mark on the owner's message `message` in `thread` with the failed
    /// mark: the work session took it in and its turn ended on an error, without an answer.
    fn failed<'a>(&'a self, thread: &'a str, message: &'a str) -> BoxFut<'a, Result<(), String>>;
}

pub(crate) struct NewThread {
    pub(crate) id: String,
    /// A source link not included in the create request.
    pub(crate) opener: Option<String>,
    /// An optional membership write, tied to the owner proven at creation.
    pub(crate) add_owner: Option<BoxFut<'static, ()>>,
}

/// The thread a work session made from a message ([`Lanes::made_thread`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MadeThread {
    /// None made, or its creation is not confirmed (left pending in doubt).
    None,
    /// An open still makes it, or has a kickoff still to post in it: the confirmed thread, if
    /// it is made yet.
    Opening(Option<String>),
    /// The confirmed thread's ID, with nothing of its open still to come.
    Made(String),
}

/// What lanes need from the hub.
pub(crate) struct Env<R: Runtime> {
    pub(crate) config: watch::Receiver<Arc<Config>>,
    pub(crate) omp: Arc<Omp>,
    pub(crate) store: Store,
    pub(crate) state_dir: PathBuf,
    pub(crate) events: Events,
    pub(crate) event_stream: crate::jobs::Stream,
    pub(crate) make: Factory<R>,
    pub(crate) bridge_link: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    /// Whether the lead's session is live (it counts toward the session cap).
    pub(crate) lead_live: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Has the lead deliver a notice stored in its inbox.
    pub(crate) lead_nudge: Arc<dyn Fn() + Send + Sync>,
    pub(crate) threads: Arc<dyn Threads>,
}

/// The refusal when the lead approves a lane's eval approval: only the owner's answer runs eval.
const EVAL_OWNERS: &str = "Not answered: an eval approval is the owner's own. He answers it with \
the buttons on its card in the work session's thread (remote approvals on) or with `cataly work answer` \
at the machine. You may deny it; otherwise tell him it waits.";

/// How this hub startup reports recovery. A version change already has an owner notice.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestartNotice {
    Quiet,
    Restart,
    VersionChange,
}

/// Who calls (DESIGN 9.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Caller {
    Owner,
    Lead,
}

/// Whether `caller` may give `answer` to the lane's pending `dialog`: an eval approval is the
/// owner's own, so the lead may deny one (or cancel it) but never approve it.
fn may_answer(caller: &Caller, dialog: &crate::host::Dialog, answer: &Value) -> bool {
    *caller == Caller::Owner
        || !dialog.asks_eval()
        || answer["value"].as_str().is_none_or(|v| v == "Deny")
}

/// The binding behind a Discord card. The child view changes at every start, the opening
/// at every dialog request, even when the work key, session and OMP dialog ID all repeat.
#[derive(Debug, Clone)]
pub(crate) struct LaneDialog {
    pub(crate) key: String,
    pub(crate) thread: Option<Snowflake>,
    opening: DialogOpening,
}

impl LaneDialog {
    pub(crate) fn card_key(&self) -> String {
        format!(
            "lane:{}:{}:{}",
            self.key,
            self.thread.map_or(0, Snowflake::seq),
            self.opening
        )
    }
}

/// A start carries its admission through preparation and every supervised attempt.
struct Admission<'a> {
    exe: PathBuf,
    _slot: Option<starts::Slot<'a>>,
}

/// Only a missing local prerequisite can defer an existing session's startup.
enum Refusal {
    LocalRuntime(String),
    Denied(String),
}

impl From<Refusal> for String {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::LocalRuntime(why) | Refusal::Denied(why) => why,
        }
    }
}

/// The lanes of this hub.
pub(crate) struct Lanes<R: Runtime> {
    env: Env<R>,
    live: Mutex<HashMap<String, Arc<R::Session>>>,
    turns: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    inboxes: Inboxes,
    opening: Mutex<Vec<String>>,
    /// Serializes a category change through config publication against orphan cleanup.
    pub(crate) desk_change: AsyncMutex<()>,
    open_requests: Mutex<Vec<String>>,
    /// The messages running opens make threads from (`thread_from`), each with whether a kickoff
    /// comes: marked for the whole open, before anything is journaled ([`Self::made_thread`]).
    threading: Mutex<Vec<(String, String, bool)>>,
    /// One first Discord thread creation per source message; independent of the lane's start.
    thread_starts: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    /// At most one proof task per lane; slow commands must not delay another lane's supervision.
    proving: Mutex<std::collections::HashSet<String>>,
    /// What the model barrier last found for a headless lane that keeps working (O11), by key.
    model_found: Mutex<HashMap<String, String>>,
    /// Rebuilt from durable receipts on the first Discord connection. Settled lanes leave the set.
    proof_queue: AsyncMutex<Option<std::collections::BTreeSet<String>>>,
    /// Closes on threads are serialised so two last lanes cannot both skip the hook (LANE req. 42).
    closing: AsyncMutex<()>,
    /// Path reservations (open, reopen, registration) share this lock; a worktree removal takes
    /// it alone, so no path is reserved while a removal checks and removes it, and reservations
    /// never wait on each other. When both locks are needed, acquire the lane's turn first.
    worktree_use: RwLock<()>,
    overlay: OnceCell<()>,
    spend: Mutex<HashMap<String, crate::omp::transcript::SpendTree>>,
    /// Each lane's latest report post in flight: the next one waits for it, so reports reach the
    /// thread in their order while the tool answers at once.
    posts: Mutex<HashMap<String, tokio::sync::watch::Receiver<bool>>>,
    /// Wakes the lane pass early (a state change, a claim, a turn end, a message to a lane).
    pub(crate) nudge: Notify,
    /// Wakes the Discord relay for dialog cards and submission proofs.
    pub(crate) approvals: Notify,
    /// Wakes the Discord relay after turn readback to check outstanding hand-offs.
    pub(crate) answered: Notify,
    /// Spawn to kickoff confirmed (plan milestone 3a measure).
    pub(crate) start_latency: Latency,
    /// The lanes live once start-up recovery finished, by name (DESIGN decision 9); unset before.
    pub(crate) resumed: OnceLock<Vec<String>>,
    /// Set at hub stop: no lane is reattached or started by itself any more.
    starts: starts::Starts,
    /// The owner's bots, which run their work outside OMP; set once by the hub.
    bots: OnceLock<Arc<bots::Bots>>,
}

fn s<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// An accepted lane's selector and whether the bridge can reuse this exact readback.
#[derive(Debug)]
pub(crate) struct LanePin {
    pub(crate) key: String,
    pub(crate) selector: String,
    pub(crate) local: bool,
}

enum PinMatch<'a> {
    Pinned,
    Fallback,
    Other(crate::host::model::ModelState<'a>),
}

impl Record {
    /// Only inbox batches have this suffix. An uncertain direct steer has its own receipt.
    fn doubted_delivery(&self) -> Option<&str> {
        let (_, id) = self.doubt.as_deref()?.rsplit_once("; delivery ")?;
        Some(id)
    }

    /// A submitted proof awaits review, not a new instruction to work.
    fn accepts_work(&self) -> bool {
        matches!(self.state, State::Running | State::Rejected)
            && self.intent.is_none()
            && self.pending_reopen.is_none()
            && self.desk_draft != Some(true)
    }

    pub(crate) fn can_continue(&self) -> bool {
        self.accepts_work() && self.worker.is_none() && self.model_request.is_none()
    }

    fn check_pin<'a>(
        &self,
        facts: &'a Value,
        resolved: Option<&'a crate::host::model::Resolution>,
    ) -> PinMatch<'a> {
        let launch = resolved.and_then(|r| r.launch_mode);
        let mut live = crate::host::model::ModelState::from_bridge(facts, launch);
        if facts.get("thinking_journal").is_none() && facts.get("configured_thinking").is_none() {
            // Older bridges can rely on RPC readback to prove a fresh headless auto launch.
            live.configured = resolved
                .and_then(|r| r.configured.as_deref())
                .filter(|level| *level == "auto");
        }
        let (matches, thinking) = resolved.map_or_else(
            || live.legacy_pin(&self.model, self.thinking.as_deref()),
            |r| (r.matches_model(live), r.requested.as_deref()),
        );
        if thinking.is_none_or(|level| live.reported_effort(level) == Some(level)) {
            if matches {
                return PinMatch::Pinned;
            }
            if self.desk_draft.is_none()
                && s(facts, "fallback").is_some_and(|selector| live.matches_fallback(selector))
            {
                return PinMatch::Fallback;
            }
        }
        PinMatch::Other(live)
    }
}

/// `opened:length`, the revision a caller saw (LANE req. 30, 33).
pub(crate) fn revision_text(r: Revision) -> String {
    format!("{}:{}", r.0, r.1)
}

impl<R: Runtime> Lanes<R> {
    pub(crate) fn new(env: Env<R>) -> Arc<Self> {
        Arc::new(Self {
            env,
            live: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            inboxes: Inboxes::default(),
            opening: Mutex::new(Vec::new()),
            desk_change: AsyncMutex::new(()),
            open_requests: Mutex::new(Vec::new()),
            threading: Mutex::default(),
            thread_starts: Mutex::default(),
            proving: Mutex::default(),
            model_found: Mutex::default(),
            proof_queue: AsyncMutex::default(),
            closing: AsyncMutex::new(()),
            worktree_use: RwLock::new(()),
            overlay: OnceCell::new(),
            spend: Mutex::new(HashMap::new()),
            posts: Mutex::new(HashMap::new()),
            nudge: Notify::new(),
            approvals: Notify::new(),
            answered: Notify::new(),
            start_latency: Latency::default(),
            resumed: OnceLock::new(),
            starts: starts::Starts::default(),
            bots: OnceLock::new(),
        })
    }

    pub(crate) fn set_bots(&self, bots: Arc<bots::Bots>) {
        let _ = self.bots.set(bots);
    }

    pub(crate) fn bots(&self) -> Option<&Arc<bots::Bots>> {
        self.bots.get()
    }

    fn cfg(&self) -> Arc<Config> {
        Arc::clone(&self.env.config.borrow())
    }

    fn live_map(&self) -> MutexGuard<'_, HashMap<String, Arc<R::Session>>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets a lane's session: its live entry and its spend reader.
    fn drop_session(&self, key: &str) {
        self.live_map().remove(key);
        self.spend
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        self.found_model(key, None);
    }

    fn session(&self, key: &str) -> Option<Arc<R::Session>> {
        self.live_map().get(key).filter(|s| s.alive()).cloned()
    }

    /// Only headless work sessions mirror their own questions here. Of their permissions, only
    /// eval has a remote approval path. A question never borrows the lead's room.
    pub(crate) async fn card_dialogs(&self) -> Vec<(LaneDialog, crate::host::Dialog)> {
        use crate::host::dialogs::DialogKind;

        let pending: Vec<_> = self
            .live_map()
            .iter()
            .filter(|(_, session)| session.alive())
            .filter_map(|(key, session)| {
                let snap = session.snapshot();
                (snap.runtime == "headless" && !snap.dialogs.is_empty())
                    .then(|| (key.clone(), snap))
            })
            .collect();
        let mut cards = Vec::new();
        for (key, snap) in pending {
            let Ok((rec, _)) = self.load(&key).await else {
                continue;
            };
            let Some(session_id) = &snap.session_id else {
                continue;
            };
            if !rec.open()
                || rec.intent.is_some()
                || rec.session_id.as_ref() != Some(session_id)
                || rec.handle.as_ref() != Some(&snap.handle)
            {
                continue;
            }
            let thread = rec.discord_thread().and_then(Snowflake::parse);
            for dialog in &snap.dialogs {
                if !dialog.asks_eval() && (dialog.kind == DialogKind::Approval || thread.is_none())
                {
                    continue;
                }
                let target = LaneDialog {
                    key: key.clone(),
                    thread,
                    opening: DialogOpening::new(snap.view, session_id, dialog),
                };
                cards.push((target, dialog.clone()));
            }
        }
        cards
    }

    /// The dialog the owner saw, never a replacement that happens to have the same ID.
    pub(crate) fn pending_dialog<V>(
        &self,
        card: &LaneDialog,
        read: impl FnOnce(&crate::host::Dialog) -> V,
    ) -> Option<V> {
        card.opening
            .pending(&self.session(&card.key)?.snapshot())
            .map(read)
    }

    /// A lane's dialog opened or closed: oversight and the cards look again.
    pub(super) fn dialogs_changed(&self) {
        self.nudge.notify_one();
        self.approvals.notify_one();
    }

    /// Live lanes that may not be stopped now, with the reason.
    pub(crate) fn busy(&self) -> Vec<(String, crate::host::Busy)> {
        self.live_map()
            .iter()
            .filter(|(_, s)| s.alive())
            .filter_map(|(key, s)| s.snapshot().busy().map(|why| (key.clone(), why)))
            .collect()
    }

    fn mailbox(&self, key: &str) -> Mailbox {
        Mailbox {
            target: key.to_string(),
            store: self.env.store.clone(),
        }
    }

    /// A replay follows the first recipient, even if the lane closed or came back
    /// after a lead fallback. Inbox identities are local to each recipient.
    /// Return true when handled, including late output from an ended run's watch.
    pub(crate) async fn job_notice(
        &self,
        key: &str,
        run: &str,
        message: &mut Message,
    ) -> Result<bool, String> {
        let event = message
            .identity
            .clone()
            .ok_or("missing job event identity")?;
        let id = inbox::job_identity(run, &event);
        let lane = key.to_string();
        let (on_lane, on_lead, id) = self
            .env
            .store
            .read(move |r| {
                Ok((
                    r.identity_known(&lane, &id)?,
                    r.identity_known(inbox::LEAD, &event)?,
                    id,
                ))
            })
            .await
            .map_err(|e| e.to_string())?;
        if on_lane || on_lead {
            return Ok(on_lane);
        }

        // Let a flush or model switch finish between adjacent events. The
        // single router must not queue behind a whole lifecycle operation.
        let gate = self.inboxes.gate(key);
        let access = tokio::time::timeout(Duration::from_secs(1), async {
            let turn = self.wait_turn(key).await;
            (turn, gate.writer.lock().await)
        })
        .await;
        // A command can finish during or after close. Its output stays in the
        // log; unlike PR feedback it isn't work for the lead or a replacement.
        let watch = message.sender == inbox::WATCH_SENDER;
        let Some((rec, _)) = self.open_row(key).await? else {
            return Ok(watch);
        };
        if rec.run_id != run || matches!(rec.state, State::Closing | State::Closed) {
            return Ok(watch);
        }
        if access.is_err() || !rec.accepts_work() || rec.lost.is_some() {
            return Ok(false);
        }
        let Some(session) = self.session(key) else {
            return Ok(false);
        };
        let snap = session.snapshot();
        if rec.handle.as_ref() != Some(&snap.handle)
            || rec.session_id != snap.session_id
            || rec.session_file != snap.session_file
            || snap.reason.is_some()
            || snap.quota_blocked.is_some()
            || crate::host::goal_block(snap.goal.as_ref()).is_some()
        {
            return Ok(false);
        }

        // The lane's watch owns the OMP write, behind any pending model change.
        let original = message.identity.replace(id);
        let admitted = self.mailbox(key).admit(message).await;
        message.identity = original;
        admitted?;
        if message.urgent {
            gate.admitted.notify_one();
        }
        Ok(true)
    }

    /// Keep the run check and admission together, just like work.send. During
    /// recovery the exact run's watcher flushes the durable row after binding.
    pub(crate) async fn continuation(
        &self,
        key: &str,
        send: Option<(&Continuation, &str)>,
    ) -> Result<Option<Continuation>, String> {
        let turn = self.turn(key).await?;
        let session = self.live_map().get(key).cloned();
        if self
            .starts
            .stopping
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("the hub is stopping".into());
        }
        let Some((rec, _)) = self.open_row(key).await? else {
            return Ok(None);
        };
        if let Some(live) = &session {
            let snap = live.snapshot();
            if rec.handle.as_ref() != Some(&snap.handle)
                || rec.lost.is_some()
                || snap.reason.is_some()
                || snap.session_id != rec.session_id
                || snap.session_file != rec.session_file
            {
                return Ok(None);
            }
            // The watcher records the exit and any scheduled retry under this turn.
            if snap.stop.is_some() || !live.alive() {
                return Err(format!("work session {key} exit is still being recorded"));
            }
        } else {
            let scheduled = self.starts.scheduled(key, &rec.run_id);
            if !rec.can_continue()
                || (!scheduled && self.resumed.get().is_some())
                || rec
                    .session_file
                    .as_deref()
                    .is_none_or(|file| !Path::new(file).is_file())
            {
                return Ok(None);
            }
            let target = format!("lane:{key}");
            let episode = self
                .env
                .store
                .read(move |r| r.startup_episode(&target))
                .await
                .map_err(|e| e.to_string())?;
            if episode.is_some_and(|e| matches!(e.state.as_str(), "held" | "cancelled")) {
                return Ok(None);
            }
        }
        let Some(binding) = Continuation::work(rec) else {
            return Ok(None);
        };
        if let Some((expected, id)) = send {
            if !expected.matches(&binding) {
                return Ok(None);
            }
            let (receipt, _, notes) = self
                .inboxes
                .deliver(
                    &self.mailbox(key),
                    &expected.message(id)?,
                    session.as_deref(),
                )
                .await?;
            drop(turn);
            self.noted(key, notes, false).await;
            self.nudge.notify_one();
            if !Continuation::admitted(&receipt) {
                return Ok(None);
            }
        }
        Ok(Some(binding))
    }

    fn emit(&self, emit: Emit) {
        (self.env.events)(emit);
    }

    async fn wait_turn(&self, key: &str) -> OwnedMutexGuard<()> {
        turn_lock(&self.turns, key).lock_owned().await
    }

    /// The lane's turn: actions on one lane run one at a time (LANE req. 31).
    async fn turn(&self, key: &str) -> Result<OwnedMutexGuard<()>, String> {
        tokio::time::timeout(TURN_WAIT, self.wait_turn(key))
            .await
            .map_err(|_| format!("busy: another action on work session {key} holds it"))
    }

    /// Entries of the per-lane maps (turn locks, spend readers) kept, for the hub's `stats`.
    pub(crate) fn kept(&self) -> (usize, usize) {
        let turns = self
            .turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        let spend = self
            .spend
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        (turns, spend)
    }

    async fn row(&self, key: &str) -> Result<Option<LaneRow>, String> {
        let k = key.to_string();
        self.env
            .store
            .read(move |r| r.lane(&k))
            .await
            .map_err(|e| e.to_string())
    }

    async fn load(&self, key: &str) -> Result<(Record, Revision), String> {
        self.open_row(key)
            .await?
            .ok_or_else(|| format!("no work session {key}"))
    }

    /// Writes the record; a `note` is a state change with a history entry (LANE req. 30).
    async fn save(
        &self,
        rec: &Record,
        expect: Option<Revision>,
        note: Option<String>,
    ) -> Result<Revision, String> {
        self.save_record(rec, expect, note, None).await
    }

    async fn save_record(
        &self,
        rec: &Record,
        expect: Option<Revision>,
        note: Option<String>,
        owner: Option<OwnerAdmission>,
    ) -> Result<Revision, String> {
        let save = Self::record_save(rec, expect, note, owner)?;
        self.commit_record(rec, save).await
    }

    fn record_save(
        rec: &Record,
        expect: Option<Revision>,
        note: Option<String>,
        owner: Option<OwnerAdmission>,
    ) -> Result<LaneWrite, String> {
        Ok(LaneWrite::Save {
            key: rec.key.clone(),
            state: rec.state.name().into(),
            outcome: rec.outcome.clone(),
            thread: rec.thread.clone(),
            opened_ms: rec.opened_ms,
            closed_ms: rec.closed_ms,
            record: serde_json::to_string(rec).map_err(|e| e.to_string())?,
            expect,
            note,
            owner,
        })
    }

    async fn commit_record(&self, rec: &Record, write: LaneWrite) -> Result<Revision, String> {
        match self
            .env
            .store
            .lanes(write)
            .await
            .map_err(|e| e.to_string())?
        {
            LaneDone::Saved(r) => {
                if !rec.submissions.is_empty() {
                    self.track_proof(rec).await;
                }
                Ok(r)
            }
            LaneDone::Refused(why) => Err(why),
            other => Err(format!("unexpected store answer {other:?}")),
        }
    }

    /// Writes bookkeeping only (no revision change); a lane that moved on is left alone.
    async fn keep(&self, key: &str, f: impl FnOnce(&mut Record)) {
        self.keep_if(key, |r| {
            f(r);
            true
        })
        .await;
    }

    /// [`Lanes::keep`] for a change `f` may find already made: it returns whether it changed the
    /// record, and nothing is written when it did not.
    async fn keep_if(&self, key: &str, f: impl FnOnce(&mut Record) -> bool) {
        let Ok(_turn) = self.turn(key).await else {
            return;
        };
        self.keep_locked_if(key, f).await;
    }

    /// [`Lanes::keep`] for a caller that holds the lane's turn.
    async fn keep_locked(&self, key: &str, f: impl FnOnce(&mut Record)) {
        self.keep_locked_if(key, |r| {
            f(r);
            true
        })
        .await;
    }

    async fn keep_locked_if(&self, key: &str, f: impl FnOnce(&mut Record) -> bool) {
        if let Ok((mut rec, rev)) = self.load(key).await {
            if !f(&mut rec) {
                return;
            }
            if let Err(e) = self.save(&rec, Some(rev), None).await {
                log::warn(
                    "lane bookkeeping not saved",
                    &[("lane", &key), ("error", &e)],
                );
            }
        }
    }

    /// Flushes the lane's inbox and acts on what it found ([`Lanes::noted`]); a goal the lane
    /// paused itself is resumed first when the owner's or the lead's message waits
    /// ([`Lanes::resume_for_answer`]). `locked`: the caller holds the lane's turn.
    async fn flush_inbox(&self, key: &str, session: &R::Session, locked: bool) {
        self.resume_for_answer(key, session, false, locked).await;
        let notes = self
            .inboxes
            .flush(&self.mailbox(key), Some(session))
            .await
            .unwrap_or_default();
        self.noted(key, notes, locked).await;
    }

    async fn delivery_state(
        &self,
        key: &str,
        delivery: &str,
    ) -> Result<Option<String>, StoreError> {
        let (target, id) = (key.to_string(), delivery.to_string());
        self.env
            .store
            .read(move |r| r.delivery_state(&target, &id))
            .await
    }

    /// A batch to lane `key` a relay found in doubt, handled as when the lane's inbox finds it (a
    /// stop, or a caller that dropped what its flush found, may have left that undone): the fence,
    /// then the lead told, unless the fence already names the batch.
    pub(crate) async fn relay_doubt(
        &self,
        key: &str,
        delivery: String,
        rows: Vec<crate::store::host::InboxRow>,
        reason: String,
    ) {
        let note = Note::InDoubt {
            delivery,
            rows,
            reason,
            notify: true,
        };
        self.noted(key, vec![note], false).await;
    }

    /// Keep an uncertain outcome visible without fencing later messages.
    /// `locked` means the caller holds this work session's turn.
    async fn noted(&self, key: &str, notes: Vec<Note>, locked: bool) {
        for note in notes {
            if let Note::Failed {
                delivery,
                workflow: Some(workflow),
                reason,
                ..
            } = &note
            {
                self.tell_workflow_failure(key, *workflow, delivery, reason)
                    .await;
                continue;
            }
            let Note::InDoubt {
                delivery,
                rows,
                reason,
                ..
            } = note
            else {
                continue;
            };
            let mut fresh = false;
            let fence = |r: &mut Record| {
                fresh = r.doubted_delivery() != Some(delivery.as_str());
                if r.doubt.is_some() {
                    return false;
                }
                r.doubt = Some(format!("{reason}; delivery {delivery}"));
                true
            };
            if locked {
                self.keep_locked_if(key, fence).await;
            } else {
                let Ok(_turn) = self.turn(key).await else {
                    continue;
                };
                // A relay or flush can be waiting behind recovery with an old receipt.
                // A write without a stored record, however, is still uncertain.
                if let Ok(Some(state)) = self.delivery_state(key, &delivery).await
                    && state != "in_doubt"
                {
                    continue;
                }
                self.keep_locked_if(key, fence).await;
            }
            if !fresh {
                continue;
            }
            log::warn(
                "lane delivery in doubt",
                &[("lane", &key), ("delivery", &delivery), ("reason", &reason)],
            );
            // Owner messages a relay handed on: the lead's notice names each, after the fence. The
            // relay stores the same notice under the same identity before it lets them go, so it is
            // made once.
            if !rows.is_empty() && rows.iter().all(crate::host::inbox::relayed) {
                self.doubt_event(key, rows.len(), &reason);
                let notice = Message {
                    sender: HUB_SENDER.into(),
                    text: crate::host::inbox::lane_in_doubt_notice(key, &rows, &reason),
                    urgent: true,
                    owner: false,
                    identity: Some(crate::host::inbox::in_doubt_identity(&delivery)),
                    request_id: None,
                };
                let lead = Mailbox {
                    target: crate::host::inbox::LEAD.into(),
                    store: self.env.store.clone(),
                };
                match lead.admit(&notice).await {
                    Ok(_) => (self.env.lead_nudge)(),
                    Err(e) => log::warn("in-doubt notice not stored", &[("error", &e)]),
                }
                continue;
            }
            self.alert_doubt(key, rows.len(), &reason).await;
        }
    }

    async fn tell_workflow_failure(
        &self,
        key: &str,
        workflow: Workflow,
        delivery: &str,
        reason: &str,
    ) {
        let id = delivery.to_owned();
        match self.env.store.read(move |r| r.owner_delivery(&id)).await {
            Ok(true) => {
                self.alert(key, "workflow failed", workflow.name(), true)
                    .await;
                return;
            }
            Ok(false) => {}
            Err(error) => log::warn("workflow sender unavailable", &[("error", &error)]),
        }
        let lead = Mailbox {
            target: inbox::LEAD.into(),
            store: self.env.store.clone(),
        };
        let notice = Message {
            sender: HUB_SENDER.into(),
            text: crate::host::headless::literal_work(&format!(
                "[workflow delivery failed] Work session {key}: managed {} did not run \
                 (delivery {delivery}): {reason}. The brief was not sent as ordinary work.",
                workflow.name(),
            )),
            urgent: true,
            owner: false,
            identity: Some(format!("workflow-failed:{delivery}")),
            request_id: None,
        };
        match lead.admit(&notice).await {
            Ok(_) => (self.env.lead_nudge)(),
            Err(error) => log::warn("workflow failure notice not stored", &[("error", &error)]),
        }
    }

    /// Records a newly uncertain delivery after its fence has been stored.
    fn doubt_event(&self, key: &str, count: usize, reason: &str) {
        self.emit(
            Emit::new(EventKind::DeliveryInDoubt, Severity::Warning, true, key)
                .with("target", key)
                .with("count", count)
                .with("reason", reason),
        );
    }

    /// Reports a newly uncertain delivery after its fence has been stored, and raises a lane alert.
    async fn alert_doubt(&self, key: &str, count: usize, reason: &str) {
        self.doubt_event(key, count, reason);
        self.alert(
            key,
            "delivery in doubt",
            &format!(
                "a message may or may not have reached the session ({reason}); \
                 the uncertain outcome is retained and later messages may continue"
            ),
            true,
        )
        .await;
    }

    /// Parallel local and worker starts share one pair of profiles. Publish both before
    /// admitting a reader; a failed write leaves initialization open for the next start.
    async fn overlay(&self, config: &Config) -> Result<(), String> {
        use crate::omp::tools::Role;
        self.overlay
            .get_or_try_init(|| async {
                for role in [Role::Lane, Role::LookOnly] {
                    crate::omp::launch::write_overlay(
                        &self.env.state_dir,
                        config.omp.retry.as_ref(),
                        role,
                        config.lanes.eval,
                        config.sessions.memory_backend,
                        None,
                    )
                    .map_err(|e| e.to_string())?;
                }
                Ok(())
            })
            .await
            .copied()
    }

    fn local_runtime(&self, config: &Config) -> Result<PathBuf, String> {
        let exe = self.env.omp.session_path(&config.omp.path)?;
        (self.env.bridge_link)()?;
        Ok(exe)
    }

    /// Admission for every open, reopen and restart (LANE req. 18; C14): the session cap is the one
    /// limit. A lane on a worker is admitted by that worker's rules (docs/design/workers.md 2.6).
    async fn admission(
        &self,
        config: &Config,
        key: Option<&str>,
        model: Option<&str>,
        worker: Option<&str>,
        owner: bool,
    ) -> Result<Admission<'_>, Refusal> {
        let agy = model
            .or(config.lanes.model.as_deref())
            .is_some_and(crate::host::agy::is_model);
        if let Some(worker) = worker {
            if agy {
                return Err(Refusal::Denied(
                    "Antigravity runs on the local host, not an SSH worker".into(),
                ));
            }
            return self
                .remote_admission(config, key, worker, owner)
                .await
                .map_err(Refusal::Denied);
        }
        let exe = if agy {
            crate::host::agy::program()
        } else {
            self.local_runtime(config)
        }
        .map_err(Refusal::LocalRuntime)?;
        // A configured lead keeps its slot even while asleep; waking never waits on lanes.
        let lead = config.lead.is_some() || (self.env.lead_live)();
        let cap = config.sessions.cap;
        let slot = self
            .reserve_slot(key, crate::worker::Place::Local, |lanes| {
                if !owner && lanes + usize::from(lead) >= usize::try_from(cap).unwrap_or(usize::MAX)
                {
                    return Err(format!("the session cap of {cap} is reached"));
                }
                Ok(())
            })
            .map_err(Refusal::LocalRuntime)?;
        if !agy {
            self.overlay(config).await.map_err(Refusal::Denied)?;
        }
        Ok(Admission { exe, _slot: slot })
    }

    /// Runs one operation for the owner or the lead; the answer is JSON for the CLI and the tools.
    pub(crate) async fn call(
        self: &Arc<Self>,
        caller: Caller,
        input: &Value,
    ) -> Result<Value, String> {
        let op = p::OP.text(input).unwrap_or_default();
        let key = || p::KEY.some(input);
        let text = |t: String| Ok(json!(t));
        if let Some(bots) = self.bots()
            && let Some(_writer) = bots.writer()
            && let Some(answer) = Box::pin(bots.call(self, &caller, op, input)).await
        {
            return answer;
        }
        if op == "bots" || p::BOTS.raw(input).is_some() {
            return Err(
                "Bot Hub needs [cataly.bothub], a peer key and a connected Discord intake".into(),
            );
        }
        match op {
            "open" => Box::pin(self.open(&caller, input)).await,
            "status" => self.status(p::KEY.text(input), p::ALL.flag(input)).await,
            "history" | "reports" => self.ledger(op, key()?).await,
            "stop" => {
                let key = key()?;
                let reason = p::REASON.text(input).unwrap_or("owner requested stop");
                if caller == Caller::Owner {
                    return text(self.stop(key, None, reason).await?);
                }
                let word = self
                    .lifecycle_word(&caller, input, key)
                    .await?
                    .ok_or("stopping work requires the owner's message")?;
                text(self.stop_run(key, None, reason, Some(&word)).await?)
            }
            "submit" => text(self.submit(key()?, None, p::EVIDENCE.text(input)).await?),
            "close" => {
                let key = key()?;
                let word = self.lifecycle_word(&caller, input, key).await?;
                let note = p::NOTE.text(input).unwrap_or("closed by Cataly");
                text(self.close(key, note, word).await?)
            }
            "reopen" => {
                let key = key()?;
                let word = self.lifecycle_word(&caller, input, key).await?;
                text(self.reopen(key, p::NOTE.text(input), word).await?)
            }
            "clean" => {
                let word = self
                    .owner_word(input)
                    .await?
                    .ok_or("cleaning a kept worktree requires the owner's message")?;
                text(self.clean(key()?, &word).await?)
            }
            "send" => text(
                self.send(
                    key()?,
                    p::TEXT.some(input)?,
                    p::REVISION.text(input),
                    p::ID.text(input),
                    Self::send_mode(&caller, input)?,
                    caller == Caller::Owner,
                )
                .await?,
            ),
            "read" => self.read(key()?, p::COUNT.uint(input)),
            "subagents" => self.subagents(key()?).await,
            "interrupt" => {
                let key = key()?;
                let _turn = self.turn(key).await?;
                let (_, _, session) = self.control_session(key, p::REVISION.text(input)).await?;
                if caller == Caller::Lead {
                    let store = &self.env.store;
                    let word = crate::hub::owner::lifecycle_word(store, input, key).await?;
                    crate::hub::owner::once(store, &word, &format!("work.interrupt:{key}")).await?;
                }
                text(session.interrupt(None).await?)
            }
            "model" | "models" | "model.on_failure" | "model.cancel" => {
                self.model_control(
                    key()?,
                    input,
                    p::REVISION.text(input),
                    model::Source::Control(caller),
                )
                .await
            }
            "answer" => self
                .answer(
                    key()?,
                    p::DIALOG.some(input)?,
                    p::ANSWER.raw(input).unwrap_or(&Value::Null),
                    &caller,
                    None,
                )
                .await
                .map(|()| json!("answered")),
            "drift" => self.drift().await,
            "spend" => self.spend_view(p::KEY.text(input)).await,
            other => self.coord_op(other, input).await,
        }
    }

    /// The coordination operations of milestone 3b for the lead and the owner.
    async fn coord_op(self: &Arc<Self>, op: &str, input: &Value) -> Result<Value, String> {
        let key = || p::KEY.some(input);
        let text = |t: String| Ok(json!(t));
        match op {
            "queued" => self.queued(input).await,
            "start" => Box::pin(self.start_queued(key()?)).await,
            "cancel" => text(self.cancel_queued(key()?).await?),
            "admission" => Ok(
                match self
                    .admission(
                        &self.cfg(),
                        None,
                        p::MODEL.text(input),
                        p::WORKER.text(input),
                        false,
                    )
                    .await
                {
                    Ok(_) => json!({ "admit": true, "detail": "a start may go ahead now" }),
                    Err(e) => json!({ "admit": false, "detail": String::from(e) }),
                },
            ),
            other => Err(format!(
                "unknown work-session op '{other}'; ops: open, status, history, reports, stop, \
                 submit, close, reopen, send, read, subagents, interrupt, models, model, answer, \
                 drift, spend, queued, start, cancel, admission"
            )),
        }
    }

    /// A lane's history or its last reports, as stored.
    async fn ledger(&self, op: &str, key: &str) -> Result<Value, String> {
        let k = key.to_string();
        let store = &self.env.store;
        let rows = if op == "history" {
            store
                .read(move |r| r.lane_history(&k))
                .await
                .map(|h| json!(h))
        } else {
            store
                .read(move |r| r.reports(&k, None, 50))
                .await
                .map(|h| json!(h))
        };
        rows.map_err(|e| e.to_string())
    }

    /// The lane tool (EVR-01, EVR-20, LANE req. 53, 61): only for the current run's own session.
    pub(crate) async fn lane_call(
        self: &Arc<Self>,
        handle: &str,
        session: &str,
        input: &Value,
    ) -> Result<Value, String> {
        let op = p::OP.text(input).unwrap_or_default();
        let key = self
            .key_of(handle)
            .await
            .ok_or(crate::store::lanes::MOVED_ON)?;
        let (rec, _) = self.load(&key).await?;
        let current = rec.open()
            && rec.handle.as_deref() == Some(handle)
            && rec.session_id.as_deref() == Some(session)
            && rec.intent.is_none();
        let run = current.then(|| rec.run_id.clone());
        match op {
            "model" | "models" | "model.on_failure" | "model.cancel" => {
                if !current || p::KEY.text(input).is_some_and(|other| other != key) {
                    return Err(crate::store::lanes::MOVED_ON.into());
                }
                self.model_control(&key, input, None, model::Source::Thread { handle, session })
                    .await
            }
            "report" => {
                if !current {
                    return Err(crate::store::lanes::MOVED_ON.into());
                }
                if p::NEEDS.raw(input).and_then(Value::as_str) == Some("lead") {
                    p::deprecated("needs: lead", "needs: cataly");
                }
                self.report(&rec, input).await.map(Value::String)
            }
            "submit" => {
                if !current {
                    return Err(crate::store::lanes::MOVED_ON.into());
                }
                self.submit(&key, Some(&rec.run_id), p::EVIDENCE.text(input))
                    .await
                    .map(Value::String)
            }
            "worktree" => {
                if !current {
                    return Err(crate::store::lanes::MOVED_ON.into());
                }
                let path = p::PATH.some(input)?;
                drop(rec);
                let _turn = self.turn(&key).await?;
                let (mut rec, rev) = self.load(&key).await?;
                if !rec.open()
                    || rec.intent.is_some()
                    || run.as_deref() != Some(rec.run_id.as_str())
                    || rec.handle.as_deref() != Some(handle)
                    || rec.session_id.as_deref() != Some(session)
                {
                    return Err(crate::store::lanes::MOVED_ON.into());
                }
                if rec.empty_workspace.is_some() {
                    return Err("an empty workspace lane cannot register a worktree".into());
                }
                let _worktree_use = self.worktree_use.read().await;
                let real = std::fs::canonicalize(path).map_err(|e| format!("{path}: {e}"))?;
                let real = real.display().to_string();
                let receipt = format!("worktree {real} registered for work session {key}");
                if !rec.worktrees.contains(&real) {
                    rec.worktrees.push(real);
                    self.save(&rec, Some(rev), None).await?;
                }
                Ok(json!(receipt))
            }
            other => Err(format!(
                "unknown op '{other}'; ops: report, submit, worktree, models, model, model.on_failure, model.cancel"
            )),
        }
    }

    /// The lane whose current run holds this session handle. The store returns only the lanes
    /// whose record names it; each is parsed and matched.
    pub(crate) async fn key_of(&self, handle: &str) -> Option<String> {
        let wanted = handle.to_owned();
        let records = self
            .env
            .store
            .read(move |r| r.records_with_handle(&wanted))
            .await
            .ok()?;
        records.into_iter().find_map(|record| {
            let rec: Record = serde_json::from_str(&record).ok()?;
            (rec.handle.as_deref() == Some(handle)).then_some(rec.key)
        })
    }

    /// Persist the continuing conversation before the bridge acknowledges its switch (EXT req. 8).
    pub(crate) async fn continue_session(
        &self,
        handle: &str,
        session: &str,
        file: &str,
    ) -> Result<(), String> {
        let key = self
            .key_of(handle)
            .await
            .ok_or("no work session holds this session")?;
        let _turn = self.turn(&key).await?;
        let (mut rec, rev) = self.load(&key).await?;
        if !rec.open() || rec.handle.as_deref() != Some(handle) {
            return Err("no open work session holds this session".into());
        }
        let file = if let Some(worker) = &rec.worker {
            let link = crate::worker::link::registry()
                .and_then(|workers| workers.live(worker))
                .ok_or("worker disconnected during session switch")?;
            if !link.path_is_absolute(file) {
                return Err("the worker transcript path is not absolute".into());
            }
            crate::worker::remote_path(worker, file)
        } else {
            crate::sys::fs::canonical_file(std::path::Path::new(file))
                .map_err(|error| error.to_string())?
                .into_os_string()
                .into_string()
                .map_err(|_| "session transcript path is not UTF-8")?
        };
        let cancelled = rec.session_id.as_deref() != Some(session) && rec.clear_model_choices();
        rec.session_id = Some(session.into());
        rec.session_file = Some(file);
        self.save(&rec, Some(rev), None).await?;
        if cancelled {
            *self.inboxes.gate(&key).writer.lock().await = false;
        }
        Ok(())
    }

    /// The handle of the open lane whose session this is (a worker's parent, EXT req. 9).
    pub(crate) async fn handle_of_session(&self, session: &str) -> Option<String> {
        if session.is_empty() {
            return None;
        }
        let wanted = session.to_owned();
        let records = self
            .env
            .store
            .read(move |r| r.open_records_with_session(&wanted))
            .await
            .ok()?;
        records.into_iter().find_map(|record| {
            let rec: Record = serde_json::from_str(&record).ok()?;
            (rec.session_id.as_deref() == Some(session))
                .then_some(rec.handle)
                .flatten()
        })
    }

    async fn pin_record(&self, handle: &str) -> Option<Record> {
        let key = self.key_of(handle).await?;
        let (rec, _) = self.load(&key).await.ok()?;
        (rec.open() && rec.handle.as_deref() == Some(handle)).then_some(rec)
    }

    /// A verified headless selection can be reused. Category work has a stricter
    /// `check_pin` (no fallback), not a different definition of an unchanged session.
    /// The first hello precedes binding; the host still checks before admitting input.
    fn local_pin(&self, rec: &Record, facts: &Value) -> bool {
        if rec.runtime != crate::config::session::RuntimeKind::Headless
            || rec.model_request.is_some()
            || rec
                .session_id
                .as_deref()
                .is_some_and(|id| s(facts, "session") != Some(id))
        {
            return false;
        }
        let Some(session) = self.session(&rec.key) else {
            return rec.state == State::Starting;
        };
        let snap = session.snapshot();
        snap.runtime == "headless"
            && Some(&snap.handle) == rec.handle.as_ref()
            && snap.quota_blocked.is_none()
            && session.model_recovery().is_none()
    }

    /// The model barrier's judgement for a lane's main agent (EXT req. 38-39). The bridge reports
    /// the model OMP runs, its thinking level and the fallback OMP announced; the pin or that
    /// fallback (decision 7) passes, except that managed category sessions require their pin.
    /// Anything else holds a terminal or managed lane's turn; an ordinary headless lane keeps
    /// working, and the finding is told once and shown in its status
    /// (O11). The pin is what OMP resolved the lane's selector to (`resolved`, HOST req. 27);
    /// before the bridge proved one, the record's model and thinking as written.
    /// On success only `true` permits reusing this observation without asking again.
    pub(crate) async fn model_check(
        self: &Arc<Self>,
        handle: &str,
        facts: &Value,
        resolved: Option<crate::host::model::Resolution>,
    ) -> Result<bool, String> {
        let Some(rec) = self.pin_record(handle).await else {
            return Err("this session belongs to no open lane".into());
        };
        let check = rec.check_pin(facts, resolved.as_ref());
        let PinMatch::Other(live) = check else {
            self.found_model(&rec.key, None);
            return Ok(matches!(check, PinMatch::Pinned) && self.local_pin(&rec, facts));
        };
        let now = live.routed_model();
        let pin = rec
            .thinking
            .as_ref()
            .map_or_else(|| rec.model.clone(), |t| format!("{}:{t}", rec.model));
        let on = now.as_deref().unwrap_or("an unknown model");
        let detail = format!(
            "pinned {pin}; OMP is on {on} at thinking {}",
            live.configured.or(live.effective).unwrap_or_default()
        );
        let session = self.session(&rec.key);
        if rec.desk_draft.is_none()
            && session
                .as_ref()
                .is_some_and(|s| s.snapshot().runtime == "headless")
        {
            let before = self.found_model(&rec.key, Some(&detail));
            // The start told its own finding; a turn tells only a change from it.
            let told_at_start = before.is_none() && session.and_then(|s| s.model_check()).is_some();
            if before.as_deref() != Some(detail.as_str()) && !told_at_start {
                // Discord can outlast the bridge's decision deadline. Record and deduplicate
                // the finding here, but never make permission to continue wait for its post.
                let lanes = Arc::clone(self);
                crate::sys::spawn_detached(async move {
                    lanes.alert(&rec.key, "model check", &detail, false).await;
                });
            }
            return Ok(false);
        }
        self.alert(&rec.key, "model hold", &detail, true).await;
        Err(format!(
            "Cataly held this turn: {detail}. Cataly was told; never switch models yourself."
        ))
    }

    /// Records the model barrier's finding for a headless lane, or clears it; returns the one
    /// before.
    fn found_model(&self, key: &str, detail: Option<&str>) -> Option<String> {
        let mut found = self
            .model_found
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match detail {
            Some(detail) => found.insert(key.to_owned(), detail.to_owned()),
            None => found.remove(key),
        }
    }

    /// What the model check found for a lane that keeps working: at binding, or since then at
    /// the barrier (O11).
    pub(super) fn model_finding(&self, key: &str) -> Option<String> {
        let barrier = self
            .model_found
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned();
        barrier.or_else(|| self.session(key).and_then(|s| s.model_check()))
    }

    /// The open work session's key and model pin for this bridge handle.
    pub(crate) async fn hello(
        &self,
        handle: &str,
        facts: &Value,
        resolved: Option<crate::host::model::Resolution>,
    ) -> Option<LanePin> {
        let rec = self.pin_record(handle).await?;
        let local = matches!(rec.check_pin(facts, resolved.as_ref()), PinMatch::Pinned)
            && self.local_pin(&rec, facts)
            && self.model_finding(&rec.key).is_none();
        let selector = match rec.thinking {
            Some(t) => format!("{}:{t}", rec.model),
            None => rec.model,
        };
        Some(LanePin {
            key: rec.key,
            selector,
            local,
        })
    }

    /// The worker the lane holding this session handle runs on; `None` for a lane here or none.
    pub(crate) async fn worker_of(&self, handle: &str) -> Option<String> {
        let key = self.key_of(handle).await?;
        self.load(&key).await.ok()?.0.worker
    }

    /// Lifecycle operations can use an owner message delivered to this key.
    async fn lifecycle_word(
        &self,
        caller: &Caller,
        input: &Value,
        key: &str,
    ) -> Result<Option<crate::hub::owner::Word>, String> {
        if *caller == Caller::Lead && p::MESSAGE.raw(input).is_some() {
            crate::hub::owner::lifecycle_word(&self.env.store, input, key)
                .await
                .map(Some)
        } else {
            self.owner_word(input).await
        }
    }

    /// Optional authenticated owner authority, shared with the lead's owner-only operations.
    async fn owner_word(&self, input: &Value) -> Result<Option<crate::hub::owner::Word>, String> {
        if p::MESSAGE.raw(input).is_none() {
            return Ok(None);
        }
        crate::hub::owner::word(&self.env.store, input)
            .await
            .map(Some)
    }

    /// A direct request needs no citation. Otherwise copy the verified message into the request.
    async fn owner_words(
        &self,
        input: &Value,
        thread_from: Option<&str>,
        note: Option<&str>,
        stored: &mut Value,
    ) -> Result<Option<&'static str>, String> {
        let written = [p::REQUEST, p::REQUEST_FILE]
            .iter()
            .any(|param| param.raw(stored).is_some());
        if written {
            if note.is_some() {
                return Err("note goes with origin: the owner's words start the session".into());
            }
            return Ok(None);
        }
        let source = p::ORIGIN
            .text(input)
            .or(thread_from)
            .ok_or("give request, origin or thread_from to start a work session")?;
        let (tag, mut text) = crate::hub::owner::request(&self.env.store, source).await?;
        let warning = note.and_then(|note| record::append_note(&mut text, note));
        if let Some(m) = stored.as_object_mut() {
            m.insert(p::REQUEST.name().to_string(), json!(text));
            m.insert(p::ORIGIN.name().to_string(), json!(tag));
        }
        Ok(warning)
    }

    /// Every argument check of an open against `config`, without side effects. Independent faults
    /// are reported together, joined with "; and " in the order found; a fault the remaining
    /// checks depend on stops there.
    async fn open_checks(
        &self,
        caller: &Caller,
        input: &Value,
        thread_from: Option<&str>,
        config: &Config,
    ) -> Result<OpenChecked, String> {
        let mut errors = Vec::new();
        let stop = |mut errors: Vec<String>, e: String| {
            errors.push(e);
            errors.join("; and ")
        };
        let kickoff = p::KICKOFF.text(input).and_then(|text| {
            match Self::kickoff_line(text, thread_from.is_some()) {
                Ok(line) => Some(line),
                Err(e) => {
                    errors.push(e);
                    None
                }
            }
        });
        let note = p::NOTE.text(input).map(Self::note_line);
        // Keep the open inputs separate from routing and authorization fields.
        let mut stored = input.clone();
        p::THREAD_FROM.clear(&mut stored);
        p::KICKOFF.clear(&mut stored);
        p::MESSAGE.clear(&mut stored);
        p::NOTE.clear(&mut stored);
        if matches!(
            p::IMMEDIATE.raw(&stored),
            Some(Value::Bool(false) | Value::Null)
        ) {
            p::IMMEDIATE.clear(&mut stored);
        }
        for (param, old) in [
            (p::REQUEST, record::LEGACY_REQUEST),
            (p::REQUEST_FILE, record::LEGACY_REQUEST_FILE),
        ] {
            match param.rename_alias(&mut stored, old) {
                Ok(true) => p::deprecated(old, param.name()),
                Ok(false) => {}
                Err(e) => return Err(stop(errors, e)),
            }
        }
        let note_warning = match self
            .owner_words(input, thread_from, note.as_deref(), &mut stored)
            .await
        {
            Ok(warning) => warning,
            Err(e) => return Err(stop(errors, e)),
        };
        let mut open = match p::parse::<OpenInput>(&stored) {
            Ok(open) => open,
            Err(e) => return Err(stop(errors, format!("work.open: {e}"))),
        };
        if let Err(e) = record::check_workspace_fields(&open, &stored) {
            errors.push(e);
        }
        let owner_tag = if open.workspace.is_some() {
            Self::empty_open_routing(input).unwrap_or_else(|e| {
                errors.push(e);
                None
            })
        } else {
            None
        };
        let valid = record::validate(&open, &config.lanes).map_err(|e| errors.push(e));
        // Keep the verified origin on the lane and in queued work, but preserve request
        // digests from before thread_from alone populated the record's origin.
        if p::ORIGIN.raw(input).is_none() {
            open.origin = None;
        }
        match valid {
            Ok(mut valid) if errors.is_empty() => {
                Self::lead_workflow(caller, input)?;
                if valid.workflow.is_some() && valid.look_only {
                    return Err(
                        "managed workflows are unavailable in look-only work sessions".into(),
                    );
                }
                valid.note_digest = note_warning
                    .and(note)
                    .map(|line| crate::config::sha256_hex(line.as_bytes()));
                Ok(OpenChecked {
                    stored,
                    open,
                    valid,
                    kickoff,
                    note_warning,
                    owner_tag,
                })
            }
            _ => Err(errors.join("; and ")),
        }
    }

    /// Validation, dedupe, then the start (LANE req. 1-16).
    async fn open(self: &Arc<Self>, caller: &Caller, input: &Value) -> Result<Value, String> {
        let thread_from = p::THREAD_FROM.text(input).map(str::to_string);
        let _threading = thread_from
            .as_deref()
            .zip(p::KEY.text(input))
            .map(|(source, key)| {
                Threading::enter(
                    &self.threading,
                    source,
                    key,
                    p::KICKOFF.text(input).is_some(),
                )
            });
        let config = self.cfg();
        // On one line: the schema test follows `self.<function>(.., input, ..)` by its text.
        let checked = self.open_checks(caller, input, thread_from.as_deref(), &config);
        let checked = checked.await?;
        let warning = checked.note_warning;
        let opening = self.open_checked(input, thread_from, &config, checked);
        let mut result = opening.await?;
        if let Some(warning) = warning
            && let Some(fields) = result.as_object_mut()
            && let Some(outcome) = fields.get("outcome").and_then(Value::as_str)
            && (matches!(outcome, "started" | "queued")
                || outcome.starts_with("queued: ")
                || outcome.starts_with("unconfirmed: "))
        {
            fields.insert("warning".into(), json!(warning));
        }
        Ok(result)
    }

    async fn open_checked(
        self: &Arc<Self>,
        input: &Value,
        thread_from: Option<String>,
        config: &Config,
        checked: OpenChecked,
    ) -> Result<Value, String> {
        let OpenChecked {
            stored,
            open,
            mut valid,
            kickoff,
            owner_tag,
            ..
        } = checked;
        let empty = open.workspace.is_some();
        if !empty {
            valid.owner_word = self.owner_word(input).await?;
        }
        remote::placement(config, &valid)?;
        let digest = record::open_digest(
            &open,
            &valid,
            thread_from.as_deref(),
            kickoff.as_deref(),
            owner_tag.as_deref(),
        );
        let _opening = Opening::enter(&self.opening, &valid.key)?;
        if let Some(bots) = self.bots().filter(|b| b.ready()) {
            bots.check_open(&valid.key, valid.thread.as_deref()).await?;
        }
        let _request = open
            .request_id
            .as_deref()
            .map(|id| Opening::enter(&self.open_requests, id))
            .transpose()?;
        if let Some(rid) = &open.request_id
            && let Some(result) = self.replayed_open(rid.clone(), &digest, empty).await?
        {
            return Ok(result);
        }
        self.check_workflow(&valid, config).await?;
        if let Some((q, _)) =
            docs::get::<queue::Queued>(&self.env.store, docs::QUEUED, &valid.key).await?
            && q.reserves()
        {
            if empty
                && open.request_id.is_some()
                && q.request_id == open.request_id
                && q.workspace_digest.as_deref() == Some(&digest)
            {
                return Ok(json!({ "key": q.key, "outcome": "queued", "repeat": true }));
            }
            return Err(format!(
                "the key {} is reserved by a queued launch; start it with work.start",
                valid.key
            ));
        }
        if empty && owner_tag.is_some() && self.row(&valid.key).await?.is_none() {
            valid.owner_word = self.owner_word(input).await?;
        }
        if let Some(queued) = self
            .wait_for_worker(
                &open,
                &valid,
                &stored,
                &digest,
                thread_from.as_deref(),
                kickoff.as_deref(),
            )
            .await?
        {
            return Ok(queued);
        }
        let result = self
            .open_one(
                valid,
                open.request_id.clone(),
                digest,
                thread_from.as_deref().map(ThreadStart::Message),
                kickoff,
            )
            .await;
        let (outcome, note) = result?;
        Ok(match note {
            Some(note) => json!({ "key": open.key, "outcome": outcome, "worker": note }),
            None => json!({ "key": open.key, "outcome": outcome }),
        })
    }

    fn empty_open_routing(input: &Value) -> Result<Option<String>, String> {
        if let Some(source) = p::THREAD_FROM.raw(input) {
            Self::thread_source(
                source
                    .as_str()
                    .ok_or("thread_from must be discord:<room>/<message>")?,
            )?;
        }
        if p::KICKOFF.raw(input).is_some() && p::KICKOFF.text(input).is_none() {
            return Err("kickoff must be a string".into());
        }
        if p::MESSAGE.raw(input).is_none() {
            return Ok(None);
        }
        let (relay, room, message) = crate::hub::owner::citation(input)?;
        Ok(Some(format!("{relay}:{room}/{message}")))
    }

    async fn replayed_open(
        &self,
        id: String,
        digest: &str,
        empty: bool,
    ) -> Result<Option<Value>, String> {
        let earlier = self
            .env
            .store
            .read(move |r| r.open_dedupe(&id))
            .await
            .map_err(|e| e.to_string())?;
        let Some((saved, key, outcome)) = earlier else {
            return Ok(None);
        };
        if saved != digest {
            return Err("this request ID was used for an open with other inputs".into());
        }
        if let Some(outcome) = outcome {
            return Ok(Some(
                json!({ "key": key, "outcome": outcome, "repeat": true }),
            ));
        }
        if !empty
            || self
                .open_row(&key)
                .await?
                .is_some_and(|(rec, _)| !rec.retryable_empty_open())
        {
            return Err(
                "an earlier open with this request ID is unconfirmed; inspect first".into(),
            );
        }
        Ok(None)
    }

    fn build(v: &record::Validated, config: &Config, run_id: String) -> Record {
        let runtime = if v.worker.is_some() {
            crate::config::session::RuntimeKind::Headless
        } else {
            config.sessions.runtime
        };
        let now = now_ms();
        Record {
            key: v.key.clone(),
            title: v.title.clone(),
            brief: v.brief.clone(),
            checks: v.checks.clone(),
            thread: v.thread.clone(),
            cwd: v.checkout.as_ref().map_or_else(
                || "(allocated on the worker)".into(),
                |checkout| {
                    checkout.worktree.as_ref().map_or_else(
                        || checkout.cwd.display().to_string(),
                        |worktree| worktree.path.clone(),
                    )
                },
            ),
            model: v.model.clone(),
            thinking: None,
            origin: v.origin.clone(),
            look_only: v.look_only,
            workflow: v.workflow,
            worktrees: Vec::new(),
            state: State::Starting,
            prev: None,
            outcome: None,
            opened_ms: now,
            closed_ms: None,
            run_id,
            handle: None,
            session_id: None,
            session_file: None,
            earlier_ids: Vec::new(),
            pid: None,
            start_note: None,
            startup_cleanup: Some(crate::host::startup::Cleanup::Unknown),
            pending_reopen: None,
            model_request: None,
            held_by: None,
            hold_reason: None,
            claim: None,
            submissions: Vec::new(),
            objection: Vec::new(),
            intent: None,
            receipt: Vec::new(),
            lost: None,
            doubt: None,
            watch: record::Watch::default(),
            spend: None,
            runtime,
            worker: v.worker.clone(),
            empty_workspace: None,
            memory_origin: None,
            empty_owner_admitted: false,
            empty_kickoff_pending: false,
            desk_draft: None,
        }
    }

    async fn open_row(&self, key: &str) -> Result<Option<(Record, Revision)>, String> {
        self.row(key)
            .await?
            .map(|row| {
                let mut rec: Record = serde_json::from_str(&row.record)
                    .map_err(|e| format!("work session {key} record damaged: {e}"))?;
                // Older Windows workers returned verbatim checkout names from stat. A bridge
                // switch could also leave just the worker's native filename in the record.
                if let Some(worker) = &rec.worker {
                    for path in std::iter::once(&mut rec.cwd).chain(&mut rec.worktrees) {
                        if path.starts_with(r"\\?\")
                            && crate::sys::fs::windows_drive_path(path).is_some()
                        {
                            path.drain(..4);
                        }
                    }
                    if let Some(file) = &mut rec.session_file
                        && crate::sys::fs::windows_drive_path(file).is_some()
                    {
                        *file = crate::worker::remote_path(worker, file);
                    }
                }
                Ok((rec, (row.opened_ms, row.revision)))
            })
            .transpose()
    }

    async fn prepare_open(
        &self,
        config: &Config,
        valid: &record::Validated,
        request_id: Option<&str>,
        digest: &str,
        thread_from: Option<ThreadStart<'_>>,
        has_kickoff: bool,
    ) -> Result<(Record, Revision, Admission<'_>, Option<String>), String> {
        let prior = self.open_row(&valid.key).await?;
        let reserved = self.workspace_reservation(valid, digest).await?;
        let empty = valid.checkout.is_none();
        if let Some((rec, _)) = &prior
            && !(rec.retryable_empty_open()
                && reserved
                    .as_ref()
                    .is_some_and(|(r, _)| rec.empty_workspace.as_ref() == Some(&r.token))
                && self.session(&rec.key).is_none())
        {
            return Err(format!(
                "the key {} is already used by a work session",
                valid.key
            ));
        }
        if empty && prior.is_none() {
            self.preflight_empty_owner(valid).await?;
        }
        let admission = self
            .admission(
                config,
                Some(&valid.key),
                Some(&valid.model),
                valid.worker.as_deref(),
                valid.owner_word.is_some()
                    || prior
                        .as_ref()
                        .is_some_and(|(rec, _)| rec.empty_owner_admitted),
            )
            .await?;
        let worker_link = if empty {
            let worker = valid
                .worker
                .as_deref()
                .ok_or("empty workspace needs a named worker")?;
            Some(self.empty_worker(worker).await?)
        } else {
            None
        };
        if empty {
            self.remember_open_id(request_id, digest, &valid.key)
                .await?;
        }
        if let Some((mut rec, rev)) = prior {
            if self.previous_exit(&rec).await? != Some(crate::host::startup::Cleanup::NotSpawned) {
                return Err("no proof that the original OMP never spawned; inspect first".into());
            }
            self.verify_empty_workspace(&rec).await?;
            rec.state = State::Starting;
            rec.prev = None;
            rec.held_by = None;
            rec.hold_reason = None;
            rec.lost = None;
            rec.start_note = None;
            rec.startup_cleanup = Some(crate::host::startup::Cleanup::NotSpawned);
            rec.run_id = crate::host::random_hex(8);
            let rev = self
                .save(&rec, Some(rev), Some("retrying the original open".into()))
                .await?;
            let note = rec.worker.as_deref().map(workspace::empty_workspace_note);
            return Ok((rec, rev, admission, note));
        }
        let mut rec = Self::build(valid, config, crate::host::random_hex(8));
        rec.empty_kickoff_pending = empty && has_kickoff;
        if !empty && let Some(word) = &valid.owner_word {
            // Refuse known bad inputs before spending the override on a thread or checkout.
            // The path is checked again at Git time, after any thread creation.
            if let Some(ThreadStart::Message(source)) = thread_from {
                Self::thread_source(source)?;
            }
            if valid.worker.is_none()
                && let Some(checkout) = &valid.checkout
                && let Some(w) = &checkout.worktree
            {
                git::check_worktree(&checkout.cwd, &w.path, &w.branch, &w.base)?;
            }
            crate::hub::owner::once(&self.env.store, word, &format!("lane.open:{}", valid.key))
                .await?;
        }
        let reserved = self.reserve_workspace(valid, digest, reserved).await?;
        if let Some(source) = thread_from {
            rec.thread = Some(self.start_thread(&rec.key, &rec.title, source).await?);
        }
        // Record first, then spawn (LANE req. 15c).
        let (rev, note) = self
            .allocate_workspace(&mut rec, valid, reserved, worker_link.as_deref())
            .await?;
        Ok((rec, rev, admission, note))
    }

    async fn preflight_empty_owner(&self, valid: &record::Validated) -> Result<(), String> {
        if let Some(word) = &valid.owner_word {
            crate::hub::owner::preflight(
                &self.env.store,
                word,
                &format!("lane.open:{}", valid.key),
            )
            .await?;
        }
        Ok(())
    }

    async fn remember_open_id(
        &self,
        request_id: Option<&str>,
        digest: &str,
        key: &str,
    ) -> Result<(), String> {
        let Some(request_id) = request_id else {
            return Ok(());
        };
        match self
            .env
            .store
            .lanes(LaneWrite::Dedupe {
                request_id: request_id.into(),
                digest: digest.into(),
                key: key.into(),
            })
            .await
            .map_err(|e| e.to_string())?
        {
            LaneDone::Refused(why) => Err(why),
            _ => Ok(()),
        }
    }

    /// Opens one lane; the outcome and, for a lane on a worker, the line saying where it runs.
    async fn open_one(
        self: &Arc<Self>,
        valid: record::Validated,
        request_id: Option<String>,
        digest: String,
        thread_from: Option<ThreadStart<'_>>,
        kickoff: Option<String>,
    ) -> Result<(String, Option<String>), String> {
        let empty = valid.checkout.is_none();
        let turn = if empty {
            Some(self.turn(&valid.key).await?)
        } else {
            None
        };
        let config = self.cfg();
        let (rec, rev, admission, note) = self
            .prepare_open(
                &config,
                &valid,
                request_id.as_deref(),
                &digest,
                thread_from,
                kickoff.is_some(),
            )
            .await?;
        if !empty {
            let _ = self
                .remember_open_id(request_id.as_deref(), &digest, &rec.key)
                .await;
        }
        let (key, thread) = (rec.key.clone(), rec.thread.clone());
        let outcome = self
            .start(
                rec,
                rev,
                admission,
                &config,
                startup::Ownership::FreshAttempt,
                &mut replies::Reply::default(),
            )
            .await;
        if let Some(rid) = request_id
            && !outcome.starts_with("unconfirmed")
            && !(empty
                && outcome.starts_with("failed")
                && self
                    .open_row(&key)
                    .await?
                    .is_some_and(|(rec, _)| rec.retryable_empty_open()))
        {
            let _ = self
                .env
                .store
                .lanes(LaneWrite::DedupeOutcome {
                    request_id: rid,
                    key: key.clone(),
                    outcome: outcome.clone(),
                })
                .await;
        }
        if outcome.starts_with("failed") {
            return Err(outcome);
        }
        if let (Some(text), Some(thread)) = (kickoff, thread) {
            let text = match (&note, empty) {
                (Some(n), false) => format!("{text}\n{n}"),
                _ => text,
            };
            self.post_kickoff(&key, &thread, &text, turn.as_ref())
                .await?;
        }
        Ok((outcome, note))
    }

    /// Cataly's note on an opening: one line, so the owner's words stay the request.
    fn note_line(text: &str) -> String {
        let mut line = String::with_capacity(text.len());
        for part in text
            .split([
                '\r', '\n', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
            ])
            .map(str::trim)
            .filter(|part| !part.is_empty())
        {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(part);
        }
        line
    }

    /// The lead's kickoff line for a new thread: one line, only with `thread_from`.
    fn kickoff_line(text: &str, new_thread: bool) -> Result<String, String> {
        if !new_thread {
            return Err("kickoff goes with thread_from".into());
        }
        if text.is_empty() || text.contains('\n') || text.chars().count() > KICKOFF_MAX {
            return Err(format!(
                "kickoff must be one line of 1 to {KICKOFF_MAX} characters"
            ));
        }
        Ok(text.to_string())
    }

    /// Posts the kickoff line once into the lane's new thread; a failure is an alert.
    async fn post_kickoff(
        &self,
        key: &str,
        thread: &str,
        text: &str,
        turn: Option<&OwnedMutexGuard<()>>,
    ) -> Result<(), String> {
        let Some(id) = thread.strip_prefix("discord:") else {
            return Ok(());
        };
        let body = evidence::thread_text(text);
        let seed = format!("lane-kickoff:{key}");
        match self.env.threads.post(id, &body, &seed, &[]).await {
            Posted::Confirmed => {
                if turn.is_some() {
                    let save = async {
                        let (mut rec, rev) = self.load(key).await?;
                        rec.empty_kickoff_pending = false;
                        self.save(&rec, Some(rev), None).await
                    };
                    save.await.map_err(|e| {
                        format!("Discord confirmed kickoff; recording it failed: {e}")
                    })?;
                }
            }
            Posted::Rejected(why) | Posted::Uncertain(why) => {
                self.alert_home(key, "kickoff not posted", &why, false)
                    .await;
            }
        }
        Ok(())
    }

    /// The kickoff may have reached the agent: keep record and process, mark it for inspection.
    async fn unconfirmed(&self, rec: &mut Record, rev: Revision, why: &str) -> String {
        rec.state = State::Held;
        rec.held_by = Some("hub".into());
        rec.hold_reason = Some(why.to_string());
        rec.start_note = Some("unconfirmed".into());
        let _ = self
            .save(rec, Some(rev), Some(format!("start unconfirmed: {why}")))
            .await;
        self.alert(&rec.key, "start unconfirmed", why, true).await;
        format!("unconfirmed: {why}")
    }

    /// Sets the lane's goal (HOST-19) and checks it reads back set in the same session. OMP refusing
    /// the goal is a warning, and the lane runs without one (plan §7); `Err` only when the session
    /// changed during the start.
    async fn set_goal(&self, rec: &Record, session: &Arc<R::Session>) -> Result<(), String> {
        // AGY owns the native task. Its kickoff already includes the objective; it has
        // no separate OMP goal to create or verify.
        if rec.local_agy() {
            return Ok(());
        }
        let goal = session.goal("create", Some(&record::objective(rec))).await;
        if !(session.alive()
            && session.snapshot().session_id.as_deref() == rec.session_id.as_deref())
        {
            return Err("the session changed during the start".into());
        }
        let refused = match goal {
            Ok(g)
                if matches!(
                    g.status,
                    crate::host::dialogs::GoalStatus::Active
                        | crate::host::dialogs::GoalStatus::Complete
                ) =>
            {
                return Ok(());
            }
            Ok(g) => format!("goal reads back {:?}", g.status),
            Err(e) => format!("goal not set: {e}"),
        };
        self.alert(
            &rec.key,
            "goal not set",
            &format!("{refused}; the work session runs without a goal"),
            false,
        )
        .await;
        Ok(())
    }

    /// Stores a message in the lane's inbox and waits until its entry is in the session file, it is
    /// in doubt or failed, or the deadline passes.
    async fn deliver_wait(
        &self,
        key: &str,
        session: &Arc<R::Session>,
        text: &str,
        identity: &str,
        deadline: Instant,
        workflow: Option<Workflow>,
    ) -> Result<ReceiptState, String> {
        let mailbox = self.mailbox(key);
        let message = Message {
            sender: workflow.map_or_else(|| HUB_SENDER.into(), inbox::workflow_sender),
            text: text.to_string(),
            urgent: true,
            owner: false,
            identity: Some(identity.to_string()),
            request_id: Some(identity.to_string()),
        };
        let (receipt, id, _) = self
            .inboxes
            .deliver(&mailbox, &message, Some(&**session))
            .await?;
        let Some(id) = id else {
            return Ok(receipt.state);
        };
        loop {
            let state = mailbox.receipt(None, id).await.state;
            if !matches!(state, ReceiptState::Waiting | ReceiptState::Sent)
                || Instant::now() >= deadline
            {
                return Ok(state);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = self.inboxes.flush(&mailbox, Some(&**session)).await;
        }
    }

    /// Lead-to-lane message (EVR req. 59-63, LANE req. 33).
    async fn send(
        &self,
        key: &str,
        text: &str,
        revision: Option<&str>,
        id: Option<&str>,
        mode: SendMode,
        owner: bool,
    ) -> Result<String, String> {
        let turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        if !rec.open() || rec.intent.is_some() {
            return Err("the work session is closed or closing".into());
        }
        if rec.state == State::Held {
            return Err("the work session is held; stop and reopen it to continue".into());
        }
        if revision.is_some_and(|r| r != revision_text(rev)) {
            return Err(crate::store::lanes::MOVED_ON.into());
        }
        // Looking up an earlier request writes nothing to OMP, even if its process has exited.
        let mailbox = self.mailbox(key);
        let sender = match mode {
            SendMode::Workflow(workflow) => inbox::workflow_sender(workflow),
            _ => "lead".into(),
        };
        if let Some(id) = id
            && let Some(found) = {
                let (t, i) = (key.to_string(), id.to_string());
                self.env
                    .store
                    .read(move |r| r.receipt(&t, &i))
                    .await
                    .map_err(|e| e.to_string())?
            }
        {
            // A steer that missed its turn has an ordinary inbox receipt.
            let digest = if matches!(mode, SendMode::Steer) && found.inbox_id.is_none() {
                inbox::digest("steer", text)
            } else {
                inbox::prompt_digest(&sender, text)
            };
            if found.digest != digest {
                return Err(
                    "this request ID was used before with different text or workflow".into(),
                );
            }
            let state = match found.inbox_id {
                Some(row) => mailbox.receipt(Some(id.to_string()), row).await.state,
                None => ReceiptState::Duplicate,
            };
            return Ok(format!("message {id} earlier: {state:?}"));
        }
        let session = self
            .session(key)
            .ok_or("the work session is not confirmed live")?;
        self.desk_input(&mut rec, rev).await?;
        if matches!(mode, SendMode::Steer)
            && let Some(reply) = self.steer(&rec, session.as_ref(), text, id).await?
        {
            return Ok(reply);
        }
        if let SendMode::Workflow(workflow) = mode {
            self.workflow_enabled(workflow, rec.worker.is_none(), &self.cfg())
                .await?;
            if rec.look_only || !session.workflows().await.contains(&workflow) {
                return Err(format!("this lane does not advertise {}", workflow.name()));
            }
        }
        let message = Message {
            sender,
            text: text.to_string(),
            urgent: true,
            owner,
            identity: None,
            request_id: id.map(str::to_string),
        };
        let (receipt, _, notes) = self
            .inboxes
            .deliver(&mailbox, &message, Some(&*session))
            .await?;
        drop(turn);
        self.noted(key, notes, false).await;
        let state = match receipt.inbox_id {
            Some(row) => mailbox.receipt(None, row).await.state,
            None => receipt.state,
        };
        self.nudge.notify_one();
        Ok(format!("{state:?}").to_lowercase())
    }

    fn lead_workflow(caller: &Caller, input: &Value) -> Result<Option<Workflow>, String> {
        let Some(value) = p::WORKFLOW.raw(input) else {
            return Ok(None);
        };
        if *caller != Caller::Lead {
            return Err("only the lead may select a managed workflow".into());
        }
        value
            .as_str()
            .and_then(Workflow::parse)
            .map(Some)
            .ok_or_else(|| "workflow must name one managed Superkit workflow".into())
    }

    fn send_mode(caller: &Caller, input: &Value) -> Result<SendMode, String> {
        match (Self::lead_workflow(caller, input)?, p::STEER.flag(input)) {
            (Some(_), true) => Err("workflow cannot be combined with steer".into()),
            (Some(workflow), false) => Ok(SendMode::Workflow(workflow)),
            (None, true) => Ok(SendMode::Steer),
            (None, false) => Ok(SendMode::Ordinary),
        }
    }

    /// Steers once with a durable receipt. The caller holds the lane's turn (LANE req. 33).
    /// Only a turn that ended before dispatch lets the caller use the ordinary inbox instead.
    async fn steer(
        &self,
        rec: &Record,
        session: &R::Session,
        text: &str,
        id: Option<&str>,
    ) -> Result<Option<String>, String> {
        use crate::host::DeliverOutcome;
        use crate::store::host::HostWrite;

        let key = rec.key.as_str();
        let mut snap = session.snapshot();
        // Never admit from cached idle. Headless checks a working turn in deliver_now;
        // Tern delivers from its snapshot, so it needs the readback here either way.
        let fresh = snap.status == Status::Idle || snap.runtime == "tern";
        if fresh {
            session.refresh().await?;
            snap = session.snapshot();
        }
        if !matches!(snap.status, Status::Idle | Status::Working)
            || !snap.fresh
            || !snap.takes_input()
            || snap.session_id != rec.session_id
        {
            return Err(
                "steering needs a running turn; send the message again without steer, using the same request ID if supplied".into(),
            );
        }
        if snap.status == Status::Idle {
            return Ok(None);
        }
        let delivery = id.map_or_else(|| crate::host::random_hex(16), str::to_string);
        let fence = format!("steering {delivery}: outcome not yet confirmed");
        // The receipt and fence commit together, including when the caller gave no ID.
        self.env
            .store
            .host(HostWrite::SteerReceipt {
                target: key.to_string(),
                request_id: delivery.clone(),
                digest: crate::host::inbox::digest("steer", text),
                session: snap.handle.clone(),
                fence: fence.clone(),
            })
            .await
            .map_err(|e| e.to_string())?;
        #[cfg(debug_assertions)]
        crate::sys::fault::point("steer_reserved");
        let out = session
            .deliver(crate::host::Delivery {
                expected_session: rec.session_id.clone().unwrap_or_default(),
                text: text.to_string(),
                timing: crate::host::Timing::Working,
                steer: true,
                fresh,
            })
            .await;
        #[cfg(debug_assertions)]
        crate::sys::fault::point("steer_written");
        match &out {
            DeliverOutcome::InDoubt(reason) => self.alert_doubt(key, 1, reason).await,
            definite => {
                self.env
                    .store
                    .host(HostWrite::SettleSteer {
                        target: key.to_string(),
                        request_id: delivery,
                        session: snap.handle.clone(),
                        fence,
                        refused: !matches!(definite, DeliverOutcome::Delivered { .. }),
                    })
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(steer_reply(&out))
    }

    /// The last transcript entries of the lane's session (LANE req. 33).
    fn read(&self, key: &str, count: Option<u64>) -> Result<Value, String> {
        let session = self.session(key).ok_or("the work session is not live")?;
        let n = usize::try_from(count.unwrap_or(READ_DEFAULT as u64))
            .unwrap_or(READ_DEFAULT)
            .min(READ_MAX);
        let snap = session.snapshot();
        let recent: Vec<_> = snap
            .recent
            .iter()
            .rev()
            .take(n)
            .rev()
            .map(|e| &**e)
            .collect();
        Ok(
            json!({ "status": snap.status, "goal": snap.goal, "dialogs": snap.dialogs, "entries": recent }),
        )
    }

    /// Checks the stored run and optional revision while the caller holds the lane's turn.
    async fn control_record(
        &self,
        key: &str,
        revision: Option<&str>,
    ) -> Result<(Record, Revision), String> {
        let (rec, rev) = self.load(key).await?;
        if revision.is_some_and(|r| r != revision_text(rev)) || !rec.open() {
            return Err(crate::store::lanes::MOVED_ON.into());
        }
        Ok((rec, rev))
    }

    async fn control_session(
        &self,
        key: &str,
        revision: Option<&str>,
    ) -> Result<(Record, Revision, Arc<R::Session>), String> {
        let (rec, rev) = self.control_record(key, revision).await?;
        let session = self.session(key).ok_or("the work session is not live")?;
        if session.snapshot().session_id != rec.session_id {
            return Err(crate::store::lanes::MOVED_ON.into());
        }
        Ok((rec, rev, session))
    }

    pub(crate) async fn answer_card(
        &self,
        card: &LaneDialog,
        answer: &Value,
    ) -> Result<(), String> {
        let id = card.opening.id();
        self.answer(&card.key, id, answer, &Caller::Owner, Some(card))
            .await
    }

    /// Answers the lane's pending dialog (LANE req. 34). An eval approval is the owner's own: the
    /// lead may deny one, never approve it.
    async fn answer(
        &self,
        key: &str,
        dialog: &str,
        answer: &Value,
        caller: &Caller,
        card: Option<&LaneDialog>,
    ) -> Result<(), String> {
        let session = self.session(key).ok_or("the work session is not live")?;
        let (rec, _) = self.load(key).await?;
        let snapshot = session.snapshot();
        if !rec.open() || rec.intent.is_some() || snapshot.session_id != rec.session_id {
            return Err("the work session is closed, closing or bound to another session".into());
        }
        let asked = match card {
            Some(card)
                if rec.discord_thread().and_then(Snowflake::parse) == card.thread
                    && rec.handle.as_ref() == Some(&snapshot.handle) =>
            {
                card.opening.pending(&snapshot)
            }
            Some(_) => None,
            None => snapshot.dialogs.iter().find(|d| d.id == dialog),
        }
        .ok_or("no such pending dialog")?;
        if !may_answer(caller, asked, answer) {
            return Err(EVAL_OWNERS.into());
        }
        let id = rec.session_id.ok_or("the work session is not bound")?;
        let local;
        let opening = if let Some(card) = card {
            &card.opening
        } else {
            local = DialogOpening::new(snapshot.view, &id, asked);
            &local
        };
        session.answer_at(opening, answer).await
    }

    pub(super) async fn empty_retry_action(&self, key: &str) -> Result<&'static str, String> {
        let queued = docs::get::<queue::Queued>(&self.env.store, docs::QUEUED, key).await?;
        Ok(if queued.is_some_and(|(q, _)| q.reserves()) {
            "start"
        } else {
            "open"
        })
    }

    /// The drift report (LANE req. 71); changes nothing.
    async fn drift(&self) -> Result<Value, String> {
        let rows = self
            .env
            .store
            .read(|r| r.lanes(true))
            .await
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                continue;
            };
            let live = self
                .session(&rec.key)
                .map(|s| s.snapshot().session_id.clone());
            let issue = match live {
                None => Some("session gone".to_string()),
                Some(id) if id != rec.session_id => {
                    Some(format!("live session {id:?} differs from the record"))
                }
                Some(_) => None,
            };
            if let Some(issue) = issue {
                out.push(json!({ "key": rec.key, "issue": issue }));
            }
        }
        Ok(Value::Array(out))
    }

    /// Whether Cataly takes the owner's messages in a work thread in the Discord room `room`
    /// (`[cataly] work_threads = "cataly"`): as `[cataly.categories.<id>]` sets it for the
    /// category of the room's channel (a forum post's: the forum's), else as `[cataly]` does.
    /// The category is read only while a category sets `work_threads`; `None` (no Discord room)
    /// follows `[cataly]`.
    pub(crate) async fn cataly_takes(&self, room: Option<&str>) -> bool {
        let category = self.thread_category(room).await;
        self.cfg().lead_takes_lane_threads(category.id())
    }

    pub(crate) async fn reply_threads(&self, room: &str) -> Option<ReplyThreads> {
        if !self.cfg().discord.follow_threads {
            return None;
        }
        Some(ReplyThreads {
            config: self.env.config.clone(),
            category: self.thread_category(Some(room)).await.id(),
        })
    }

    /// Only report a conflict when the current thread policy is known without Discord I/O.
    pub(crate) fn cached_cataly_takes(&self, room: &str) -> Option<bool> {
        let cfg = self.cfg();
        let category = if cfg.lane_threads_by_category() {
            self.env
                .threads
                .cached_category(Snowflake::parse(room)?)?
                .id()
        } else {
            None
        };
        Some(cfg.lead_takes_lane_threads(category))
    }

    async fn thread_category(&self, room: Option<&str>) -> Category {
        if let Some(room) = room
            && self.cfg().lane_threads_by_category()
        {
            return self.env.threads.category(room).await;
        }
        Category::Known(None)
    }

    /// A missing thread follows the global rule. A failed read must not advance the
    /// event cursor past a lane alert whose destination is still unknown.
    pub(crate) async fn cataly_takes_lane(&self, key: &str) -> Result<bool, String> {
        let cfg = self.cfg();
        if !cfg.lane_threads_by_category() {
            return Ok(cfg.lead_takes_lane_threads(None));
        }
        let thread = self.row(key).await?.and_then(|row| row.thread);
        Ok(self
            .cataly_takes(thread.as_deref().and_then(|t| t.strip_prefix("discord:")))
            .await)
    }

    /// Owner messages in a thread go to the one open lane that names it (DISC-IN req. 41-42).
    /// `None`: no lane owns it; `Some(Err)`: held (two lanes claim it).
    pub(crate) async fn owner(
        &self,
        relay: &str,
        room: &str,
    ) -> Result<Option<Result<String, String>>, String> {
        Ok(self
            .thread_route(relay, room)
            .await?
            .map(|owner| owner.map(|(key, _)| key)))
    }

    /// Include the run identity so a fresh launch cannot replace the chosen recipient
    /// between this read and the first durable hand-off.
    pub(crate) async fn thread_route(
        &self,
        relay: &str,
        room: &str,
    ) -> Result<Option<Result<(String, String), String>>, String> {
        let thread = format!("{relay}:{room}");
        let mut owners = self
            .env
            .store
            .read(move |r| r.open_keys_in_thread(&thread))
            .await
            .map_err(|e| e.to_string())?;
        Ok(match owners.len() {
            0 => None,
            1 => owners.pop().map(Ok),
            _ => Some(Err(format!(
                "work sessions {} all claim this thread",
                owners
                    .iter()
                    .map(|(key, _)| key.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        })
    }

    /// The turn the work session runs now ([`crate::host::running_turn`]); `None` when it runs
    /// none.
    pub(crate) fn running_turn(&self, key: &str) -> Option<i64> {
        crate::host::running_turn(&self.session(key)?.snapshot())
    }

    /// Interrupts the work session's turn only while it is still the one [`Self::running_turn`]
    /// named, so a stop never lands on a later turn.
    pub(crate) async fn interrupt_turn(
        self: &Arc<Self>,
        key: &str,
        turn: i64,
    ) -> Result<String, String> {
        let _turn = self.turn(key).await?;
        let (_, _, session) = self.control_session(key, None).await?;
        session.interrupt(Some(turn)).await
    }

    /// Whether thread `room` of `relay`, started from the message `source` in `parent`, is a
    /// lane's: an open lane names it, or a lane being opened (or queued for its worker) created it.
    pub(crate) async fn claims_thread(
        &self,
        relay: &str,
        room: &str,
        parent: &str,
        source: &str,
    ) -> bool {
        let thread = format!("{relay}:{room}");
        let origin = format!("{relay}:{parent}/{source}");
        self.env
            .store
            .read(move |r| r.claims_thread(&thread, &origin))
            .await
            .unwrap_or(false)
    }

    /// The thread a work session made from the message `source` in `parent` of `relay`, from its
    /// journal (DISC-OUT req. 54), for the lead's answer to that message when Cataly takes work
    /// threads. The journal is read first and the running opens after it: an open marks its
    /// message, then its key, before it journals, and leaves both after its record, start and
    /// kickoff, so a confirmed entry whose open no longer runs has its kickoff out. An open with no
    /// kickoff has nothing to wait for once its thread is confirmed. A launch queued for its worker
    /// posts its kickoff only when it starts; the answer does not wait for that. An unreadable
    /// journal claims nothing, as in [`Self::claims_thread`].
    pub(crate) async fn made_thread(&self, relay: &str, parent: &str, source: &str) -> MadeThread {
        let origin = format!("{relay}:{parent}/{source}");
        let read = origin.clone();
        let journal = self
            .env
            .store
            .read(move |r| r.journal(&read))
            .await
            .ok()
            .flatten();
        let kickoff = self
            .threading
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(marked, key, _)| {
                *marked == origin && journal.as_ref().is_none_or(|j| j.lane == *key)
            })
            .map(|(_, _, kickoff)| *kickoff);
        let Some(journal) = journal else {
            return match kickoff {
                Some(_) => MadeThread::Opening(None),
                None => MadeThread::None,
            };
        };
        let thread = (journal.state == "confirmed")
            .then_some(journal.thread)
            .flatten();
        let waits = kickoff.unwrap_or_else(|| {
            self.opening
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&journal.lane)
        });
        match thread {
            Some(thread) if !waits => MadeThread::Made(thread),
            thread if waits || kickoff.is_some() => MadeThread::Opening(thread),
            _ => MadeThread::None,
        }
    }

    /// `None` leaves the pinned hand-off in its room's queue. Never wait for a
    /// lane lock in the relay's serial drain, or mistake contention for a failure.
    pub(crate) async fn hand_off(
        &self,
        key: &str,
        message: Message,
        discord_room: Option<&str>,
    ) -> Result<Option<Receipt>, String> {
        let gate = self.inboxes.gate(key);
        let Ok(mut writer) = gate.writer.try_lock() else {
            return Ok(None);
        };
        // An ordinary close holds this writer through its last check and intent.
        let (mut rec, _) = self.load(key).await?;
        let turn = if rec.desk_draft.is_some() {
            drop(writer);
            let Ok(turn) = turn_lock(&self.turns, key).try_lock_owned() else {
                return Ok(None);
            };
            let Ok(available) = gate.writer.try_lock() else {
                return Ok(None);
            };
            writer = available;
            let run = rec.run_id;
            let rev;
            (rec, rev) = self.load(key).await?;
            if rec.run_id != run {
                return Err(crate::store::lanes::MOVED_ON.into());
            }
            self.desk_input(&mut rec, rev).await?;
            Some(turn)
        } else {
            None
        };
        if !rec.open() || rec.intent.is_some() || rec.state == State::Closing {
            return Err("the work session is closed or closing".into());
        }
        let session = self.session(key);
        if session
            .as_ref()
            .is_some_and(|s| s.snapshot().session_id != rec.session_id)
        {
            return Err("the work session's identity cannot be verified".into());
        }
        // Native interactions arrive outside the serial relay drain. Select the
        // answer route under the same inbox writer that admits their workflows.
        if let Some(room) = discord_room
            && rec.discord_thread().is_some()
            && self.room_waits(key, room).await?
        {
            return Ok(None);
        }
        let mailbox = self.mailbox(key);
        let (receipt, _, notes) = gate
            .deliver(writer, &mailbox, &message, session.as_deref())
            .await?;
        drop(turn);
        self.noted(key, notes, false).await;
        // A message the lane's goal keeps out is told at once (LANE req. 47), as for the lead's.
        self.nudge.notify_one();
        Ok(Some(receipt))
    }

    /// The receipt of a hand-off by request ID.
    pub(crate) async fn receipt(
        &self,
        key: &str,
        request_id: &str,
    ) -> Result<Option<Receipt>, String> {
        self.mailbox(key).lookup(request_id).await
    }

    /// The thread's status from lane state (DESIGN 12.2 C17). A closed lane leaves the thread
    /// alone while another lane on it is open: done would end that lane's thread (LANE req. 42).
    /// That check and the change run under `closing`.
    async fn status_word(&self, rec: &Record) {
        let Some(full) = rec.thread.as_deref() else {
            return;
        };
        let Some(thread) = full.strip_prefix("discord:") else {
            return;
        };
        let (_one, others) = if rec.state == State::Closed {
            let one = self.closing.lock().await;
            match self.others_open(rec, full).await {
                Ok(n) => (Some(one), n),
                Err(e) => {
                    log::info(
                        "thread status not set",
                        &[("lane", &rec.key), ("error", &e)],
                    );
                    return;
                }
            }
        } else {
            (None, 0)
        };
        let Some(status) = thread_status(rec.state, others) else {
            return;
        };
        if let Err(e) = self.env.threads.status(thread, status).await {
            log::info(
                "thread status not set",
                &[("lane", &rec.key), ("error", &e)],
            );
        }
    }

    /// Spend per lane (WS-22): its session and its subagents' totals over the lane's interval.
    async fn spend_view(&self, key: Option<&str>) -> Result<Value, String> {
        let rows = match key {
            Some(k) => self.row(k).await?.into_iter().collect(),
            None => self
                .env
                .store
                .read(|r| r.lanes(false))
                .await
                .map_err(|e| e.to_string())?,
        };
        let mut out = Vec::new();
        for row in rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                continue;
            };
            let totals = rec.spend.map_or_else(|| self.read_spend(&rec), Ok);
            out.push(match totals {
                Ok((tokens, cost)) => json!({ "key": rec.key, "tokens": tokens, "cost_usd": cost }),
                Err(issue) => json!({ "key": rec.key, "tokens": "unknown", "cost_usd": "unknown", "issue": issue }),
            });
        }
        Ok(json!({
            "lanes": out,
            "note": "cost is OMP's per-call estimate at API list prices, not an invoice"
        }))
    }

    /// Reads the lane's session file and its subagent and advisor transcripts incrementally (WS req.
    /// 30-35), so the totals include the spend of subagents. The reader is kept
    /// only while the lane's session is live; the final read at close drops it (the record keeps
    /// the totals), so closed lanes leave no reader behind.
    fn read_spend(&self, rec: &Record) -> Result<(f64, f64), String> {
        let file = rec.session_file.as_deref().ok_or("no session file")?;
        if let Some(worker) = &rec.worker {
            return Err(format!("the session file is on {worker}"));
        }
        let live = self.live_map().contains_key(&rec.key);
        let mut map = self.spend.lock().unwrap_or_else(PoisonError::into_inner);
        let tree = map.entry(rec.key.clone()).or_default();
        let totals = tree
            .read(Path::new(file), rec.opened_ms)
            .map(|(tokens, cost, _)| (tokens, cost));
        if !live {
            map.remove(&rec.key);
        }
        totals
    }
}

/// A fresh timing check precedes the write. Other idle refusals (a paused goal, a
/// different session, a failed readback) must not turn into a queued instruction.
fn steer_reply(out: &crate::host::DeliverOutcome) -> Option<String> {
    (*out != crate::host::DeliverOutcome::wrong_timing(Status::Idle)).then(|| format!("{out:?}"))
}

/// The thread status for a lane in `state` (DESIGN 12.2 C17); `others` is how many other lanes on
/// the thread are open. `None` for a closed lane that shares its thread with an open one: done is
/// refused while a lane is open.
fn thread_status(state: State, others: usize) -> Option<ThreadStatus> {
    (state != State::Closed || others == 0).then(|| ThreadStatus::of(state))
}

/// The turn lock of `key`. Locks that nobody holds or waits for are dropped first (a new one is
/// made when their key is used again), so the map holds only locks in use and the one returned.
fn turn_lock<T: Default>(turns: &Mutex<HashMap<String, Arc<T>>>, key: &str) -> Arc<T> {
    let mut map = turns.lock().unwrap_or_else(PoisonError::into_inner);
    map.retain(|k, lock| k == key || Arc::strong_count(lock) > 1);
    Arc::clone(map.entry(key.to_string()).or_default())
}

/// Owns the open across awaits for either the direct or queued entry point.
struct Opening<'a> {
    keys: &'a Mutex<Vec<String>>,
    key: String,
}

impl<'a> Opening<'a> {
    fn enter(keys: &'a Mutex<Vec<String>>, key: &str) -> Result<Self, String> {
        let mut opening = keys.lock().unwrap_or_else(PoisonError::into_inner);
        if opening.iter().any(|open| open == key) {
            return Err(format!("busy: lane {key} is being opened"));
        }
        opening.push(key.to_string());
        Ok(Self {
            keys,
            key: key.into(),
        })
    }
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|key| key != &self.key);
    }
}

/// Marks the message an open makes a thread from for the whole open ([`Lanes::made_thread`]).
/// Two opens from one message each mark their lane; only the original lane can hold the reply.
struct Threading<'a> {
    marks: &'a Mutex<Vec<(String, String, bool)>>,
    mark: (String, String, bool),
}

impl<'a> Threading<'a> {
    fn enter(
        marks: &'a Mutex<Vec<(String, String, bool)>>,
        source: &str,
        lane: &str,
        kickoff: bool,
    ) -> Self {
        let mark = (source.to_string(), lane.to_string(), kickoff);
        marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(mark.clone());
        Self { marks, mark }
    }
}

impl Drop for Threading<'_> {
    fn drop(&mut self) {
        let mut marks = self.marks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = marks.iter().position(|m| *m == self.mark) {
            marks.swap_remove(at);
        }
    }
}

/// One flush or delivery of a lane's inbox at a time: two at once could write the same batch
/// (PATCH-01 rules 4 and 11). An ordinary close also holds the writer from its last readiness
/// check through its durable intent. Never take the lane turn or act on notes ([`Lanes::noted`])
/// under the writer: the lock order is the lane's turn, then its inbox.
#[derive(Default)]
struct Inboxes(Mutex<HashMap<String, Arc<InboxGate>>>);

#[derive(Default)]
struct InboxGate {
    /// While a model request is pending, admit messages without sending them to the old model.
    writer: AsyncMutex<bool>,
    admitted: Notify,
    paused_answer: Notify,
    sent: Notify,
}

impl InboxGate {
    fn wake_after_send(&self, notes: &[Note]) {
        if notes.iter().any(|note| matches!(note, Note::Sent { .. })) {
            self.sent.notify_one();
        }
    }

    async fn deliver<S: Control>(
        &self,
        waiting: tokio::sync::MutexGuard<'_, bool>,
        mailbox: &Mailbox,
        message: &Message,
        session: Option<&S>,
    ) -> Result<(Receipt, Option<i64>, Vec<Note>), String> {
        // Both work.send and relay answers must be durable before a resume.
        // Only this lane's watch waits for its turn or for a terminal goal change.
        let paused = life::is_answer(
            &message.sender,
            message.urgent,
            message.owner,
            message.identity.as_deref(),
        ) && session
            .is_some_and(|s| crate::host::goal_block(s.snapshot().goal.as_ref()).is_some());
        if *waiting || paused {
            let (receipt, row) = mailbox.admit(message).await?;
            if paused && receipt.state == ReceiptState::Waiting {
                self.paused_answer.notify_one();
            }
            return Ok((receipt, row, Vec::new()));
        }
        let result = mailbox.deliver(message, session).await?;
        self.wake_after_send(&result.2);
        Ok(result)
    }
}

impl Inboxes {
    fn gate(&self, key: &str) -> Arc<InboxGate> {
        turn_lock(&self.0, key)
    }

    async fn flush<S: Control>(
        &self,
        mailbox: &Mailbox,
        session: Option<&S>,
    ) -> Result<Vec<Note>, StoreError> {
        let gate = self.gate(&mailbox.target);
        let waiting = gate.writer.lock().await;
        if *waiting {
            return Ok(Vec::new());
        }
        let notes = mailbox.flush(session).await?;
        gate.wake_after_send(&notes);
        Ok(notes)
    }

    async fn deliver<S: Control>(
        &self,
        mailbox: &Mailbox,
        message: &Message,
        session: Option<&S>,
    ) -> Result<(Receipt, Option<i64>, Vec<Note>), String> {
        let gate = self.gate(&mailbox.target);
        let waiting = gate.writer.lock().await;
        gate.deliver(waiting, mailbox, message, session).await
    }
}

/// The checked parts of a work.open call, ready for dedupe and the start.
struct OpenChecked {
    stored: Value,
    open: OpenInput,
    valid: record::Validated,
    kickoff: Option<String>,
    note_warning: Option<&'static str>,
    owner_tag: Option<String>,
}

#[cfg(test)]
mod overlay_tests;

#[cfg(test)]
mod thread_owner_tests;

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) async fn registration_lane(
        store: Store,
        dir: &Path,
    ) -> (Arc<Lanes<crate::host::headless::Headless>>, Record) {
        let config = Config::default();
        let input = record::OpenInput {
            key: "registration".into(),
            title: "Register work".into(),
            brief: Some("Keep this worktree".into()),
            model: Some("fake/primary".into()),
            cwd: Some(dir.display().to_string()),
            checks: json!([{ "kind": "command", "argv": ["true"] }]),
            ..record::OpenInput::default()
        };
        let valid = record::validate(&input, &config.lanes).unwrap();
        let mut rec =
            Lanes::<crate::host::headless::Headless>::build(&valid, &config, "run".into());
        rec.state = State::Running;
        rec.handle = Some("handle".into());
        rec.session_id = Some("session".into());
        let (_, config) = watch::channel(Arc::new(config));
        let threads = Arc::new(crate::relay::discord::threads::DiscordThreads::new(
            config.clone(),
            Arc::new(|_| panic!("registration does not contact Discord")),
        ));
        let lanes = Lanes::new(Env {
            config,
            omp: Omp::new(),
            event_stream: crate::jobs::Stream::new(store.clone(), Arc::new(Notify::new())),
            store,
            state_dir: dir.to_path_buf(),
            events: Arc::new(|_| panic!("registration does not emit lifecycle events")),
            make: Box::new(|_, _, _| panic!("registration does not start sessions")),
            bridge_link: Arc::new(|| panic!("registration does not start a bridge")),
            lead_live: Arc::new(|| false),
            lead_nudge: Arc::new(|| panic!("registration does not nudge the lead")),
            threads,
        });
        lanes.save(&rec, None, Some("opened".into())).await.unwrap();
        (lanes, rec)
    }

    #[tokio::test]
    async fn matching_headless_pins_survive_disconnect_without_relaxing_desk_identity() {
        use crate::config::session::RuntimeKind;

        let (store, _writer, dir) = crate::store::tests::open_temp("local-pin");
        let (lanes, mut rec) = registration_lane(store, &dir).await;
        rec.state = State::Starting;
        rec.thinking = Some("high".into());
        let facts = json!({ "session": "session", "model": "fake/primary", "thinking": "high" });
        for (runtime, desk, local) in [
            (RuntimeKind::Headless, None, true),
            (RuntimeKind::Headless, Some(true), true),
            (RuntimeKind::Headless, Some(false), true),
            (RuntimeKind::Tern, None, false),
        ] {
            rec.runtime = runtime;
            rec.desk_draft = desk;
            let (_, rev) = lanes.load(&rec.key).await.unwrap();
            lanes.save(&rec, Some(rev), None).await.unwrap();
            let pin = lanes.hello("handle", &facts, None).await.unwrap();
            assert_eq!(pin.local, local, "{pin:?}");
            assert_eq!(
                lanes.model_check("handle", &facts, None).await.unwrap(),
                local
            );
            let fallback = json!({
                "session": "session", "model": "fake/other", "fallback": "fake/other", "thinking": "high"
            });
            assert!(!lanes.hello("handle", &fallback, None).await.unwrap().local);
            assert_eq!(
                matches!(rec.check_pin(&fallback, None), PinMatch::Fallback),
                desk.is_none()
            );
            for (field, change) in [
                ("session", "other"),
                ("model", "fake/other"),
                ("upstream", "other"),
                ("thinking", "low"),
            ] {
                let mut changed = facts.clone();
                changed[field] = json!(change);
                assert!(!lanes.hello("handle", &changed, None).await.unwrap().local);
            }
        }
    }

    #[tokio::test]
    async fn old_windows_worker_records_reopen_with_the_same_checkout_and_remote_file() {
        let (store, _writer, dir) = crate::store::tests::open_temp("worker-record");
        let (lanes, mut rec) = registration_lane(store, &dir).await;
        let (_, rev) = lanes.load(&rec.key).await.unwrap();
        rec.worker = Some("box".into());
        rec.cwd = r"\\?\C:\worker\lanes\fix".into();
        rec.worktrees.push(rec.cwd.clone());
        rec.session_file = Some(r"C:\worker\sessions\fix\live.jsonl".into());
        lanes.save(&rec, Some(rev), None).await.unwrap();
        let (saved, _) = lanes.load(&rec.key).await.unwrap();
        assert_eq!(saved.cwd, r"C:\worker\lanes\fix");
        assert_eq!(saved.worktrees, [r"C:\worker\lanes\fix"]);
        assert_eq!(
            saved.session_file.as_deref(),
            Some(r"worker:box:C:\worker\sessions\fix\live.jsonl")
        );
        assert_eq!(
            lanes.session_root(&saved).to_str(),
            Some(r"worker:box:C:\worker\sessions\fix")
        );
    }

    #[test]
    fn steer_only_falls_back_on_a_pre_write_turn_end() {
        use crate::host::DeliverOutcome as Outcome;

        let mut cases = vec![
            (Outcome::Refused("not current".into()), false),
            (Outcome::TooLarge("over limit".into()), false),
            (Outcome::InDoubt("reply lost".into()), false),
        ];
        for turn_started in [false, true] {
            cases.push((
                Outcome::Delivered {
                    turn_started,
                    written: None,
                },
                false,
            ));
        }
        for (status, ended) in [
            (Status::Idle, true),
            (Status::Working, false),
            (Status::Blocked, false),
            (Status::Error, false),
            (Status::Unknown, false),
        ] {
            cases.push((Outcome::wrong_timing(status), ended));
            cases.push((Outcome::NotReady(status, "no fresh readback".into()), false));
        }
        for (out, queue) in cases.iter().chain(cases.iter().rev()) {
            assert_eq!(steer_reply(out).is_none(), *queue, "{out:?}");
        }
    }

    #[tokio::test]
    async fn open_reports_a_bad_kickoff_and_a_missing_model_together_and_opens_nothing() {
        let (store, _writer, dir) = crate::store::tests::open_temp("open-faults");
        let (_, config) = watch::channel(Arc::new(Config::default()));
        let threads = Arc::new(crate::relay::discord::threads::DiscordThreads::new(
            config.clone(),
            Arc::new(|_| panic!("a refused open does not contact Discord")),
        ));
        let lanes = Lanes::<crate::host::headless::Headless>::new(Env {
            config,
            omp: Omp::new(),
            event_stream: crate::jobs::Stream::new(store.clone(), Arc::new(Notify::new())),
            store,
            state_dir: dir.to_path_buf(),
            events: Arc::new(|_| panic!("a refused open emits no events")),
            make: Box::new(|_, _, _| panic!("a refused open starts no session")),
            bridge_link: Arc::new(|| panic!("a refused open starts no bridge")),
            lead_live: Arc::new(|| false),
            lead_nudge: Arc::new(|| panic!("a refused open does not nudge the lead")),
            threads,
        });
        let input = json!({
            "key": "two-faults",
            "title": "Two faults",
            "request": "Do the thing",
            "kickoff": "Starting now",
            "cwd": dir.display().to_string(),
            "checks": [{ "kind": "command", "argv": ["true"] }],
        });
        assert_eq!(
            lanes.open(&Caller::Lead, &input).await.err(),
            Some(
                "kickoff goes with thread_from; and no model: give one or set [work] model".into()
            )
        );
        assert!(lanes.row("two-faults").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn ops_counts_exclude_unreadable_records() {
        use crate::jobs::ops::work::Line;

        let (store, _writer, dir) = crate::store::tests::open_temp("ops-counts");
        let (lanes, running) = registration_lane(store, &dir).await;
        let mut waiting = running.clone();
        waiting.key = "waiting".into();
        waiting.title = "Waiting for worker".into();
        waiting.run_id = "waiting-run".into();
        waiting.state = State::Held;
        waiting.worker = Some("remote".into());
        waiting.lost = Some("disconnected".into());
        lanes
            .save(&waiting, None, Some("opened".into()))
            .await
            .unwrap();

        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute(
            "INSERT INTO lanes (key, state, opened_ms, revision, record)
             VALUES ('broken', 'held', 1, 1, '{}')",
            [],
        )
        .unwrap();

        let counts = lanes.ops_counts().await;
        assert_eq!((counts.running, counts.waiting), (1, 1));
        assert_eq!(counts.workers, HashMap::from([("remote".into(), (1, 1))]));
        assert_eq!(
            counts.work,
            [
                Line {
                    key: running.key,
                    run: running.run_id,
                    title: running.title,
                    status: ThreadStatus::Working,
                    todo_counts: None,
                    context_percent: None,
                },
                Line {
                    key: waiting.key,
                    run: waiting.run_id,
                    title: waiting.title,
                    status: ThreadStatus::NeedsYou,
                    todo_counts: None,
                    context_percent: None,
                },
            ]
        );
        assert_eq!(
            counts.work_error.as_deref(),
            Some("work session broken has an unreadable record")
        );
    }

    #[tokio::test]
    async fn voice_and_status_reports_follow_the_current_run_after_reopen() {
        let (store, _writer, dir) = crate::store::tests::open_temp("voice-reports");
        let (lanes, mut rec) = registration_lane(store, &dir).await;
        let base = rec.opened_ms;
        for (key, thread, state) in [
            ("alpha", "t2", State::Running),
            ("omega", "t1", State::Running),
            ("closed", "t1", State::Closed),
        ] {
            let mut other = rec.clone();
            other.key = key.into();
            other.thread = Some(thread.into());
            other.state = state;
            other.closed_ms = (state == State::Closed).then_some(base + 350);
            lanes
                .save(&other, None, Some("opened".into()))
                .await
                .unwrap();
        }
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        let report = |key, number, run, at_ms, kind, text| {
            db.execute(
                "INSERT INTO reports (key, number, run_id, at_ms, kind, text, evidence, new_items, relay) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, '[]', 0, 'posted')",
                rusqlite::params![key, number, run, at_ms, kind, text],
            )
            .unwrap();
        };
        report("registration", 1, "run", base + 100, "stopped", "old run");
        report("alpha", 1, "run", base + 300, "progress", "older number");
        report("alpha", 2, "run", base + 200, "progress", "alpha");
        report("omega", 1, "run", base + 200, "progress", "omega");
        report("closed", 1, "run", base + 350, "finished", "closed");

        let line = |key, kind, at_ms, text| {
            format!(
                "{key} ({kind}, {}): {text}",
                crate::jobs::instant_text(at_ms)
            )
        };
        let alpha = line("alpha", "progress", base + 200, "alpha");
        let omega = line("omega", "progress", base + 200, "omega");
        let old = line("registration", "stopped", base + 100, "old run");
        assert_eq!(
            lanes.newest_reports(8, 350).await.unwrap(),
            [omega.as_str(), alpha.as_str(), old.as_str()].join("\n")
        );

        let (_, rev) = lanes.load(&rec.key).await.unwrap();
        rec.run_id = "reopened".into();
        rec.opened_ms = base + 150;
        lanes
            .save(&rec, Some(rev), Some("reopened".into()))
            .await
            .unwrap();
        assert_eq!(
            lanes.newest_reports(8, 350).await.unwrap(),
            [omega.as_str(), alpha.as_str()].join("\n")
        );

        let check = async |row: &Value, key: &str, expected: Value| {
            let single = lanes.status(Some(key), false).await.unwrap();
            assert_eq!(row["key"], key);
            assert_eq!(row.get("last_report"), Some(&expected));
            assert!(row.get("report_error").is_none(), "{row}");
            assert!(single[0].get("report_error").is_none(), "{single}");
            assert_eq!(row.get("last_report"), single[0].get("last_report"));
            assert_eq!(row["status"], single[0]["status"].as_str().unwrap());
        };
        let latest = |text: &str| json!({ "at_ms": base + 200, "text": text });
        let open = lanes.status(None, false).await.unwrap();
        assert_eq!(open.as_array().unwrap().len(), 3);
        assert_eq!(open[0]["run_id"], "reopened");
        check(&open[0], "registration", Value::Null).await;
        check(&open[1], "omega", latest("omega")).await;
        check(&open[2], "alpha", latest("alpha")).await;

        report(
            "registration",
            2,
            "reopened",
            base + 200,
            "progress",
            "new run",
        );
        let new = line("registration", "progress", base + 200, "new run");
        assert_eq!(
            lanes.newest_reports(8, 350).await.unwrap(),
            [new.as_str(), omega.as_str(), alpha.as_str()].join("\n")
        );
        assert_eq!(
            lanes.newest_reports(2, 350).await.unwrap(),
            [new.as_str(), omega.as_str()].join("\n")
        );
        let all = lanes.status(None, true).await.unwrap();
        assert_eq!(all.as_array().unwrap().len(), 4);
        check(&all[0], "registration", latest("new run")).await;
        let closed = json!({ "at_ms": base + 350, "text": "closed" });
        check(&all[1], "closed", closed).await;
        check(&all[2], "omega", latest("omega")).await;
        check(&all[3], "alpha", latest("alpha")).await;
    }

    #[tokio::test]
    async fn unavailable_reports_leave_inbox_and_hold_clocks_readable() {
        let (store, _writer, dir) = crate::store::tests::open_temp("status-reports");
        let (lanes, mut held) = registration_lane(store, &dir).await;
        held.key = "waiting".into();
        held.state = State::Held;
        lanes.save(&held, None, Some("held".into())).await.unwrap();

        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch(
            "INSERT INTO inbox (target, sender, text, urgent, owner, state, created_ms, updated_ms)
             VALUES ('registration', 'lead', 'check', 0, 0, 'in_doubt', 10, 20);
             ALTER TABLE reports RENAME TO unavailable_reports;",
        )
        .unwrap();
        let rows = lanes.status(None, false).await.unwrap();
        let check = |row: &Value, state: &str| {
            assert_eq!(row["state"], state);
            assert_eq!(row.get("last_report"), Some(&Value::Null));
            assert!(
                row["report_error"].as_str().is_some_and(|e| !e.is_empty()),
                "{row}"
            );
        };
        check(&rows[0], "running");
        check(&rows[1], "held");
        assert_eq!(rows[0]["waits"][0]["reason"], "in_doubt");
        assert_eq!(rows[0]["waits"][0]["since_ms"], 20);
        assert_eq!(rows[1]["waits"][0]["reason"], "work_held");
        assert!(rows[1]["waits"][0]["since_ms"].is_number());
    }

    #[tokio::test]
    async fn replacing_a_live_session_leaves_exactly_one_slot_for_competing_starts() {
        use crate::host::testing::{Fake, spec};
        use crate::worker::Place;

        let (store, _writer, dir) = crate::store::tests::open_temp("lane-slots");
        let (lanes, rec) = registration_lane(store, &dir).await;
        let fake = Fake::start();
        let (session, _) = fake.bind(spec("old", None)).await.unwrap();
        lanes.live_map().insert(rec.key.clone(), session);
        let _restart = lanes
            .reserve_slot(Some(&rec.key), Place::Local, |_| Ok(()))
            .unwrap();

        // Keep the winner's slot through both decisions, then abandon it before spawn.
        let barrier = std::sync::Barrier::new(2);
        let compete = |key: &str| {
            barrier.wait();
            lanes.reserve_slot(Some(key), Place::Local, |used| {
                (used < 2).then_some(()).ok_or_else(|| "full".into())
            })
        };
        let (one, two) = std::thread::scope(|scope| {
            let other = scope.spawn(|| compete("other"));
            (compete("here"), other.join().unwrap())
        });
        assert_ne!(one.is_ok(), two.is_ok());
        drop((one, two));
        lanes
            .reserve_slot(Some("next"), Place::Local, |used| {
                assert_eq!(used, 1);
                Ok(())
            })
            .unwrap();
    }

    /// The relay can finish posting before the work session's turn-end task gets to its words.
    #[tokio::test]
    async fn only_a_matching_external_handoff_owns_the_turn_even_after_posting() {
        let (store, _writer, dir) = crate::store::tests::open_temp("desk-words");
        let (lanes, mut rec) = registration_lane(store, &dir).await;
        let path = dir.join("desk.jsonl");
        rec.session_file = Some(path.display().to_string());
        rec.thread = Some("discord:own".into());
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        for (room, target, answer, expected) in [
            ("room", "registration", "waiting", true),
            ("room", "registration", "posting", true),
            ("room", "registration", "posted", true),
            ("room", "registration", "abandoned", true),
            ("room", "other", "posted", false),
            ("own", "registration", "waiting", false),
            ("missing", "", "", false),
        ] {
            if !target.is_empty() {
                db.execute(
                    "INSERT OR REPLACE INTO handoffs (relay, room, message, seq, target, request_id,
                     digest, state, answer, created_ms, updated_ms)
                     VALUES ('discord', ?1, '1', 1, ?2, 'id', 'digest', 'delivered', ?3, 1, 1)",
                    [room, target, answer],
                )
                .unwrap();
            }
            let request = json!({"type":"message","message":{"role":"user",
                "content":format!("[discord {room}/1] request from the owner, room {room}")}});
            let final_word = json!({"type":"message","message":{"role":"assistant",
                "timestamp":42, "stopReason":"stop", "content":[{"type":"text","text":"Answer"}]}});
            std::fs::write(&path, format!("{request}\n{final_word}\n")).unwrap();
            let assistant = crate::host::AssistantMessage {
                timestamp: 42,
                response: None,
                stop: "stop".into(),
            };
            assert_eq!(
                lanes.relay_answers(&rec, 1, Some(assistant)).await.unwrap(),
                expected,
                "{room}, {target}, {answer}"
            );
        }
    }

    #[tokio::test]
    async fn thread_owner_matches_only_open_lanes_and_orders_conflicts() {
        let (store, _writer, dir) = crate::store::tests::open_temp("thread-owner");
        let (lanes, _) = registration_lane(store, &dir).await;
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch(
            "INSERT INTO lanes (key, state, thread, opened_ms, revision, record) VALUES
             ('another-room', 'running', 'discord:100', 1, 0, '{}'),
             ('another-relay', 'running', 'slack:10', 1, 0, '{}'),
             ('finished', 'closed', 'discord:10', 1, 0, '{}');",
        )
        .unwrap();
        assert_eq!(lanes.owner("discord", "10").await.unwrap(), None);

        db.execute(
            "INSERT INTO lanes (key, state, thread, opened_ms, revision, record)
             VALUES ('zeta', 'running', 'discord:10', 1, 0, '{\"run_id\":\"z\"}')",
            [],
        )
        .unwrap();
        assert_eq!(
            lanes.owner("discord", "10").await.unwrap(),
            Some(Ok("zeta".into()))
        );

        db.execute_batch(
            "INSERT INTO lanes (key, state, thread, opened_ms, revision, record) VALUES
             ('epsilon', 'closing', 'discord:10', 1, 0, '{\"run_id\":\"e\"}'),
             ('delta', 'rejected', 'discord:10', 1, 0, '{\"run_id\":\"d\"}'),
             ('charlie', 'claimed', 'discord:10', 1, 0, '{\"run_id\":\"c\"}'),
             ('bravo', 'held', 'discord:10', 1, 0, '{\"run_id\":\"b\"}'),
             ('alpha', 'starting', 'discord:10', 1, 0, '{\"run_id\":\"a\"}');",
        )
        .unwrap();
        assert_eq!(
            lanes.owner("discord", "10").await.unwrap(),
            Some(Err(
                "work sessions alpha, bravo, charlie, delta, epsilon, zeta all claim this thread"
                    .into()
            ))
        );
        db.execute(
            "UPDATE lanes SET state = 'closed' WHERE thread = 'discord:10'",
            [],
        )
        .unwrap();
        assert_eq!(lanes.owner("discord", "10").await.unwrap(), None);
    }

    #[tokio::test]
    async fn worktree_registration_waits_for_the_turn_before_reserving_paths() {
        let (store, _writer, dir) = crate::store::tests::open_temp("registration-order");
        let (lanes, mut rec) = registration_lane(store, &dir).await;
        let lock = turn_lock(&lanes.turns, &rec.key);
        let held = lock.clone().lock_owned().await;
        let input = json!({ "op": "worktree", "path": dir.display().to_string() });
        let mut registration = std::pin::pin!(lanes.lane_call("handle", "session", &input));
        std::future::poll_fn(|cx| {
            assert!(registration.as_mut().poll(cx).is_pending());
            // Map, this handle, held turn, and the registration waiting for that turn.
            if Arc::strong_count(&lock) == 4 {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        let paths = lanes
            .worktree_use
            .try_write()
            .expect("a registration waiting for its turn must not reserve paths");
        let (_, rev) = lanes.load(&rec.key).await.unwrap();
        rec.state = State::Closed;
        rec.closed_ms = Some(now_ms());
        rec.outcome = Some("completed".into());
        lanes.save(&rec, Some(rev), None).await.unwrap();
        drop(paths);
        drop(held);
        assert_eq!(
            registration.await.unwrap_err(),
            crate::store::lanes::MOVED_ON
        );
        assert_eq!(
            lanes.load(&rec.key).await.unwrap().0.worktrees,
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn worktree_registration_reports_store_refusal() {
        let (store, _writer, dir) = crate::store::tests::open_temp("registration-store");
        let (lanes, rec) = registration_lane(store, &dir).await;
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER refuse_registration BEFORE UPDATE ON lanes
             BEGIN SELECT RAISE(FAIL, 'registration denied'); END;",
        )
        .unwrap();
        let result = lanes
            .lane_call(
                "handle",
                "session",
                &json!({ "op": "worktree", "path": dir.display().to_string() }),
            )
            .await;
        assert!(result.unwrap_err().contains("registration denied"));
        assert_eq!(
            lanes.load(&rec.key).await.unwrap().0.worktrees,
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn a_confirmed_lane_batch_clears_only_its_own_doubt_and_ignores_a_late_relay_note() {
        let (store, _writer, dir) = crate::store::tests::open_temp("late-lane-note");
        let (lanes, mut rec) = registration_lane(store, &dir).await;
        rec.state = State::Held;
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch(
            "INSERT INTO deliveries (id, target, handle, session_id, session_file, kind, text,
                                     state, created_ms, sent_ms) VALUES
             ('a', 'workflow:registration', 'h', 's', '/f', 'wake', 'a', 'delivered', 1, 1),
             ('b', 'other', 'h', 's', '/f', 'wake', 'b', 'delivered', 1, 1);",
        )
        .unwrap();
        let (_, rev) = lanes.load(&rec.key).await.unwrap();
        let steer = "steering a: outcome not yet confirmed";
        let other = "unknown; delivery b";
        for (doubt, expected) in [
            ("unknown; delivery a", None),
            (steer, Some(steer)),
            (other, Some(other)),
        ] {
            rec.doubt = Some(doubt.into());
            lanes.save(&rec, Some(rev), None).await.unwrap();
            Box::pin(lanes.recover_one(
                &rec.key,
                &rec.run_id,
                recovery::Resume::Restart { local: true },
            ))
            .await;
            lanes
                .relay_doubt(&rec.key, "a".into(), Vec::new(), "unknown".into())
                .await;
            let (saved, _) = lanes.load(&rec.key).await.unwrap();
            assert_eq!(saved.doubt.as_deref(), expected);
        }
    }

    /// Bookkeeping that finds its change already made (a turn start of a running lane, the idle
    /// reset of a lane never noticed active) writes nothing; a real change is written once.
    #[tokio::test]
    async fn bookkeeping_without_a_change_writes_nothing() {
        let (store, _writer, dir) = crate::store::tests::open_temp("keep-unchanged");
        let (lanes, rec) = registration_lane(store, &dir).await;
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE lane_writes (key TEXT NOT NULL);
             CREATE TRIGGER count_lane_writes AFTER UPDATE ON lanes
             BEGIN INSERT INTO lane_writes VALUES (new.key); END;",
        )
        .unwrap();
        let writes = || -> i64 {
            db.query_row("SELECT count(*) FROM lane_writes", [], |r| r.get(0))
                .unwrap()
        };
        lanes
            .keep_if(&rec.key, |r| {
                std::mem::replace(&mut r.watch.active_noticed, false)
            })
            .await;
        assert_eq!(writes(), 0);
        lanes
            .keep_if(&rec.key, |r| {
                !std::mem::replace(&mut r.watch.active_noticed, true)
            })
            .await;
        assert_eq!(writes(), 1);
        assert!(lanes.load(&rec.key).await.unwrap().0.watch.active_noticed);
    }

    /// Closed lanes leave no turn lock behind, and a lock in use is never replaced.
    #[tokio::test]
    async fn turn_locks_of_finished_lanes_are_dropped() {
        let turns = Mutex::new(HashMap::<String, Arc<AsyncMutex<()>>>::new());
        for n in 0..1000 {
            let _turn = turn_lock(&turns, &format!("lane-{n}")).lock_owned().await;
        }
        assert!(
            turns.lock().unwrap().len() <= 1,
            "{}",
            turns.lock().unwrap().len()
        );
        let held = turn_lock(&turns, "busy").lock_owned().await;
        for n in 0..10 {
            drop(turn_lock(&turns, &format!("other-{n}")));
        }
        let again = turn_lock(&turns, "busy");
        assert!(
            again.try_lock().is_err(),
            "the held lock is the one returned"
        );
        drop(held);
        assert!(again.try_lock().is_ok());
    }

    /// A closed lane marks its thread done only when no other lane on the thread is open (DESIGN
    /// C17, LANE req. 42).
    #[test]
    fn a_closed_lane_leaves_a_shared_thread_open() {
        assert_eq!(thread_status(State::Closed, 0), Some(ThreadStatus::Done));
        assert_eq!(thread_status(State::Closed, 1), None);
        assert_eq!(
            thread_status(State::Running, 1),
            Some(ThreadStatus::Working)
        );
        assert_eq!(thread_status(State::Held, 1), Some(ThreadStatus::NeedsYou));
    }

    /// A forum tag is found by its name in either language.
    #[test]
    fn thread_statuses_are_named_in_either_language() {
        for status in ThreadStatus::ALL {
            for lang in [Language::Korean, Language::English] {
                assert_eq!(ThreadStatus::named(status.word(lang)), Some(status));
            }
        }
        assert_eq!(ThreadStatus::named("bug"), None);
    }

    #[tokio::test]
    async fn scheduled_reset_distinguishes_work_recovery_from_a_stop_and_hub_shutdown() {
        let (store, _writer, dir) = crate::store::tests::open_temp("reset-lane-recovery");
        let (lanes, mut rec) = registration_lane(store, &dir).await;
        let path = dir.join("session.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        rec.session_file = Some(path.display().to_string());
        rec.lost = Some("exited".into());
        let (_, rev) = lanes.load(&rec.key).await.unwrap();
        lanes.save(&rec, Some(rev), None).await.unwrap();
        lanes.resumed.set(Vec::new()).unwrap();
        lanes.starts.schedule(&rec.key, rec.run_id.clone(), None);
        let target = lanes.continuation(&rec.key, None).await.unwrap().unwrap();
        let send = Some((&target, "0123456789abcdef"));
        lanes.starts.unschedule(&rec.key);
        assert!(lanes.continuation(&rec.key, send).await.unwrap().is_none());
        lanes.shutdown().await;
        assert!(lanes.continuation(&rec.key, send).await.is_err());
    }

    #[tokio::test]
    async fn scheduled_reset_resumes_only_the_original_unheld_lane_run() {
        use crate::host::testing::{Fake, spec};
        use crate::store::tests::open_temp;

        let (store, _writer, dir) = open_temp("reset-lane");
        let (mut lanes, mut rec) = registration_lane(store, &dir).await;
        Arc::get_mut(&mut lanes).unwrap().env.events = Arc::new(|event| {
            assert_eq!(event.kind, EventKind::LaneAlert);
        });
        let fake = Fake::start();
        fake.set(|s| s.goal = Some("paused"));
        let mut start = spec("handle", None);
        start.role = crate::host::Role::Lane;
        start.quota_blocked = Some("synthetic limit".into());
        let (session, _) = fake.bind(start).await.unwrap();
        let key = rec.key.clone();
        let (_, rev) = lanes.load(&key).await.unwrap();
        rec.runtime = crate::config::session::RuntimeKind::Headless;
        rec.session_id = Some(fake.session_id());
        rec.session_file = Some(fake.file().display().to_string());
        let rev = lanes.save(&rec, Some(rev), None).await.unwrap();
        lanes.live_map().insert(key.clone(), Arc::clone(&session));
        let original = lanes.continuation(&key, None).await.unwrap().unwrap();
        lanes
            .continuation(&key, Some((&original, "0123456789abcdef")))
            .await
            .unwrap()
            .unwrap();

        // A park/reopen can preserve the transcript. The old notice must
        // neither resume the new run's paused goal nor join its next prompt.
        rec.run_id = "new-run".into();
        let rev = lanes.save(&rec, Some(rev), None).await.unwrap();
        lanes.flush_answer(&key, &session).await;
        assert_eq!(fake.seen("goal"), Vec::<Value>::new());
        assert_eq!(fake.seen("prompt"), Vec::<Value>::new());
        rec.state = State::Held;
        let rev = lanes.save(&rec, Some(rev), None).await.unwrap();
        assert!(lanes.continuation(&key, None).await.unwrap().is_none());
        rec.state = State::Running;
        lanes.save(&rec, Some(rev), None).await.unwrap();
        let current = lanes.continuation(&key, None).await.unwrap().unwrap();
        lanes
            .continuation(&key, Some((&current, "fedcba9876543210")))
            .await
            .unwrap()
            .unwrap();
        lanes.flush_answer(&key, &session).await;
        let prompts = fake.seen("prompt");
        assert_eq!(prompts.len(), 1);
        let text = prompts[0]["message"].as_str().unwrap();
        assert_eq!(text.matches("[scheduled reset confirmed]").count(), 1);
    }

    #[tokio::test]
    async fn late_watch_output_stays_in_the_log_but_pr_feedback_falls_back() {
        let (store, _writer, dir) = crate::store::tests::open_temp("ended-watch");
        let (lanes, mut rec) = registration_lane(store, &dir).await;
        let key = &rec.key;
        for (state, run) in [
            (State::Running, "previous"),
            (State::Closing, "run"),
            (State::Closed, "run"),
        ] {
            let (_, rev) = lanes.load(key).await.unwrap();
            rec.state = state;
            lanes.save(&rec, Some(rev), None).await.unwrap();
            let mut notice = Message {
                sender: inbox::WATCH_SENDER.into(),
                text: "finished".into(),
                urgent: true,
                owner: false,
                identity: Some(format!("event:{run}")),
                request_id: None,
            };
            assert!(lanes.job_notice(key, run, &mut notice).await.unwrap());
            notice.sender = HUB_SENDER.into();
            assert!(!lanes.job_notice(key, run, &mut notice).await.unwrap());
        }
        assert!(lanes.mailbox(key).list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn job_notices_stay_with_the_first_recipient_and_original_run() {
        use crate::host::testing::{Fake, spec};

        let (store, _writer, dir) = crate::store::tests::open_temp("lane-job-notice");
        let (lanes, mut rec) = registration_lane(store, &dir).await;
        let fake = Fake::start();
        fake.set(|s| s.goal = Some("paused"));
        let mut start = spec("handle", None);
        start.role = crate::host::Role::Lane;
        let (session, _) = fake.bind(start).await.unwrap();
        let key = &rec.key;
        let (_, rev) = lanes.load(key).await.unwrap();
        rec.session_id = Some(fake.session_id());
        rec.session_file = Some(fake.file().display().to_string());
        let rev = lanes.save(&rec, Some(rev), None).await.unwrap();
        lanes.live_map().insert(key.clone(), Arc::clone(&session));

        // The lead took the first notice while the goal was paused. A cursor
        // replay after the goal resumes must not send a second copy to the lane.
        let mut notice = Message {
            sender: HUB_SENDER.into(),
            text: "first review".into(),
            urgent: true,
            owner: false,
            identity: Some("event:1".into()),
            request_id: None,
        };
        assert!(!lanes.job_notice(key, "run", &mut notice).await.unwrap());
        lanes.mailbox(inbox::LEAD).admit(&notice).await.unwrap();
        fake.set(|s| s.goal = Some("active"));
        session.refresh().await.unwrap();
        assert!(!lanes.job_notice(key, "run", &mut notice).await.unwrap());

        // Neither a lifecycle action nor an inbox flush may block the router.
        // The lead keeps this event when the lane becomes available again.
        notice.identity = Some("event:4".into());
        let turn = lanes.wait_turn(key).await;
        assert!(!lanes.job_notice(key, "run", &mut notice).await.unwrap());
        drop(turn);
        let gate = lanes.inboxes.gate(key);
        let writer = gate.writer.lock().await;
        let routed = tokio::time::timeout(
            Duration::from_secs(5),
            lanes.job_notice(key, "run", &mut notice),
        )
        .await
        .expect("router waited for the inbox writer");
        assert!(!routed.unwrap());
        drop(writer);
        assert_eq!(notice.identity.as_deref(), Some("event:4"));
        lanes.mailbox(inbox::LEAD).admit(&notice).await.unwrap();
        assert!(!lanes.job_notice(key, "run", &mut notice).await.unwrap());

        // Reopen keeps the transcript. Neither a delayed event nor an admitted
        // quiet note from the old run may join the new run's first wake.
        notice.identity = Some("event:2".into());
        notice.text = "old build".into();
        notice.urgent = false;
        assert!(lanes.job_notice(key, "run", &mut notice).await.unwrap());
        rec.run_id = "new".into();
        lanes.save(&rec, Some(rev), None).await.unwrap();
        assert!(lanes.job_notice(key, "run", &mut notice).await.unwrap());
        notice.identity = Some("event:3".into());
        notice.text = "new build".into();
        notice.urgent = true;
        assert!(!lanes.job_notice(key, "run", &mut notice).await.unwrap());
        notice.sender = inbox::WATCH_SENDER.into();
        assert!(lanes.job_notice(key, "run", &mut notice).await.unwrap());
        assert!(lanes.job_notice(key, "new", &mut notice).await.unwrap());
        lanes.flush_inbox(key, &session, false).await;
        let prompts = fake.seen("prompt");
        assert_eq!(prompts.len(), 1);
        let text = prompts[0]["message"].as_str().unwrap();
        assert!(text.contains("new build"), "{text}");
        assert!(
            !text.contains("old build") && !text.contains("first review"),
            "{text}"
        );
    }

    /// Two flushes of one lane's inbox at once (a turn end and the confirmation beat, a lead's
    /// message and `deliver_wait`'s poll) read the same pending rows, or the same batch to resend:
    /// the lane must get them once, not once per flush.
    #[tokio::test]
    async fn concurrent_lane_flushes_write_a_batch_once() {
        use crate::host::testing::{Fake, spec};
        use crate::store::tests::open_temp;

        let writes = |fake: &Fake| fake.seen("prompt").len() + fake.seen("follow_up").len();
        let message = Message {
            sender: crate::host::inbox::LEAD.into(),
            text: "one".into(),
            urgent: true,
            owner: false,
            identity: None,
            request_id: None,
        };
        let inboxes = Inboxes::default();

        // Pending rows: one batch carries them.
        let (store, _writer, _dir) = open_temp("lane-inbox-pending");
        let mailbox = Mailbox {
            target: "lane-1".into(),
            store,
        };
        let fake = Fake::start();
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        mailbox.admit(&message).await.unwrap();
        let (a, b) = tokio::join!(
            inboxes.flush(&mailbox, Some(&*session)),
            inboxes.flush(&mailbox, Some(&*session))
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(writes(&fake), 1, "the pending row was written twice");

        // A batch to resend: its process gone, the same session bound again without its entry.
        let (store, _writer, _dir) = open_temp("lane-inbox-resend");
        let mailbox = Mailbox {
            target: "lane-2".into(),
            store,
        };
        let fake = Fake::start();
        fake.set(|s| s.write_entries = false);
        std::fs::write(fake.file(), "{\"type\":\"session\"}\n").unwrap();
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        mailbox.admit(&message).await.unwrap();
        inboxes.flush(&mailbox, Some(&*session)).await.unwrap();
        assert_eq!(writes(&fake), 1);
        session.close(false).await.unwrap();
        let next = Fake::start();
        next.set(|s| {
            s.file = fake.file();
            s.write_entries = false;
        });
        let (resumed, _) = next.bind(spec("h2", None)).await.unwrap();
        let (a, b) = tokio::join!(
            inboxes.flush(&mailbox, Some(&*resumed)),
            inboxes.flush(&mailbox, Some(&*resumed))
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(writes(&next), 1, "the batch was resent twice");
    }

    /// An eval approval waits for the owner: the lead may deny or cancel it, never approve it;
    /// any other dialog, and every answer of the owner's, goes through.
    #[test]
    fn the_lead_never_approves_a_lanes_eval_approval() {
        use crate::host::dialogs::DialogKind;
        let dialog = |title: &str| crate::host::Dialog {
            id: "d".into(),
            opened: 0,
            title: Some(title.into()),
            message: None,
            kind: DialogKind::Approval,
            options: Some(vec!["Approve".into(), "Deny".into()]),
            secret: false,
            questions: None,
            html: None,
        };
        let eval = dialog("Allow tool: eval\nLanguage: javascript\nCode:\nconsole.log(1)");
        let bash = dialog("Allow tool: bash\nCommand: ls");
        let approve = json!({ "value": "Approve" });
        let deny = json!({ "value": "Deny" });
        let cancel = json!({ "cancelled": true });
        assert!(!may_answer(&Caller::Lead, &eval, &approve));
        assert!(!may_answer(
            &Caller::Lead,
            &eval,
            &json!({ "value": "Approve Once" })
        ));
        assert!(may_answer(&Caller::Lead, &eval, &deny));
        assert!(may_answer(&Caller::Lead, &eval, &cancel));
        assert!(may_answer(&Caller::Owner, &eval, &approve));
        assert!(may_answer(&Caller::Lead, &bash, &approve));
    }

    const SOURCE: &str = "discord:100000000000000010/100000000000000040";

    /// A thread client answering each creation with the next of `answers`, recording each as
    /// (message, alone).
    struct Making {
        answers: Mutex<Vec<Result<String, (bool, String)>>>,
        made: Mutex<Vec<(String, bool)>>,
        opener: Option<Posted>,
        posting: Notify,
    }

    impl Threads for Making {
        fn post<'a>(
            &'a self,
            thread: &'a str,
            _: &'a str,
            _: &'a str,
            _: &'a [attach::File],
        ) -> BoxFut<'a, Posted> {
            assert_eq!(thread, "52");
            self.posting.notify_one();
            match &self.opener {
                Some(posted) => Box::pin(std::future::ready(posted.clone())),
                None => Box::pin(std::future::pending()),
            }
        }

        fn status<'a>(&'a self, _: &'a str, _: ThreadStatus) -> BoxFut<'a, Result<(), String>> {
            panic!("thread creation sets no status")
        }

        fn create<'a>(
            &'a self,
            _: &'a str,
            message: Option<&'a str>,
            _: &'a str,
            alone: bool,
        ) -> BoxFut<'a, Result<NewThread, (bool, String)>> {
            let message = message.unwrap();
            self.made.lock().unwrap().push((message.to_string(), alone));
            let answer = self.answers.lock().unwrap().remove(0).map(|id| NewThread {
                id,
                opener: alone.then(|| "source link".into()),
                add_owner: None,
            });
            Box::pin(std::future::ready(answer))
        }

        fn category<'a>(&'a self, _: &'a str) -> BoxFut<'a, Category> {
            panic!("thread creation reads no category")
        }

        fn failed<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, Result<(), String>> {
            panic!("thread creation marks no message")
        }
    }

    /// Lanes over `store` whose thread creations `threads` answers: a fresh one stands for the hub
    /// after a restart.
    fn making(
        store: &Store,
        dir: &Path,
        threads: &Arc<Making>,
    ) -> Arc<Lanes<crate::host::headless::Headless>> {
        let (_, config) = watch::channel(Arc::new(Config::default()));
        Lanes::new(Env {
            config,
            omp: Omp::new(),
            event_stream: crate::jobs::Stream::new(store.clone(), Arc::new(Notify::new())),
            store: store.clone(),
            state_dir: dir.to_path_buf(),
            events: Arc::new(|_| panic!("thread creation emits no events")),
            make: Box::new(|_, _, _| panic!("thread creation starts no session")),
            bridge_link: Arc::new(|| panic!("thread creation starts no bridge")),
            lead_live: Arc::new(|| false),
            lead_nudge: Arc::new(|| panic!("thread creation does not nudge the lead")),
            threads: Arc::clone(threads) as Arc<dyn Threads>,
        })
    }

    fn answers(list: Vec<Result<String, (bool, String)>>) -> Arc<Making> {
        with_opener(list, Some(Posted::Confirmed))
    }

    fn with_opener(
        list: Vec<Result<String, (bool, String)>>,
        opener: Option<Posted>,
    ) -> Arc<Making> {
        Arc::new(Making {
            answers: Mutex::new(list),
            made: Mutex::new(Vec::new()),
            opener,
            posting: Notify::new(),
        })
    }

    /// Discord gives a message one thread: a second work session from the same message gets a
    /// thread of its own beside it, journaled apart, and neither is made again after a restart.
    #[tokio::test]
    async fn a_second_session_from_one_message_gets_its_own_thread_once() {
        let (store, _writer, dir) = crate::store::tests::open_temp("second-thread");
        let threads = answers(vec![Ok("51".into()), Ok("52".into())]);
        let lanes = making(&store, &dir, &threads);
        assert_eq!(
            lanes
                .start_thread("first", "First", ThreadStart::Message(SOURCE))
                .await,
            Ok("discord:51".to_string())
        );
        assert_eq!(
            lanes
                .start_thread("second", "Second", ThreadStart::Message(SOURCE))
                .await,
            Ok("discord:52".to_string())
        );
        let message = "100000000000000040".to_string();
        assert_eq!(
            *threads.made.lock().unwrap(),
            vec![(message.clone(), false), (message, true)]
        );
        assert_eq!(
            lanes.journal(SOURCE).await.unwrap().map(|j| j.lane),
            Some("first".to_string()),
            "the message's own entry stays the first session's"
        );
        let restarted = making(&store, &dir, &threads);
        assert_eq!(
            restarted
                .start_thread("second", "Second", ThreadStart::Message(SOURCE))
                .await,
            Ok("discord:52".to_string())
        );
        assert_eq!(
            restarted
                .start_thread("first", "First", ThreadStart::Message(SOURCE))
                .await,
            Ok("discord:51".to_string())
        );
        assert_eq!(threads.made.lock().unwrap().len(), 2, "nothing made again");
    }

    /// A creation from the message still in doubt is never followed by another: the second work
    /// session is refused and nothing is made.
    #[tokio::test]
    async fn a_second_session_is_refused_while_its_messages_thread_is_pending() {
        let (store, _writer, dir) = crate::store::tests::open_temp("pending-thread");
        let threads = answers(vec![Err((true, "timed out".into()))]);
        let lanes = making(&store, &dir, &threads);
        let first = lanes
            .start_thread("first", "First", ThreadStart::Message(SOURCE))
            .await;
        assert!(
            first.as_ref().is_err_and(|e| e.contains("left pending")),
            "{first:?}"
        );
        let second = lanes
            .start_thread("second", "Second", ThreadStart::Message(SOURCE))
            .await;
        assert!(
            second.as_ref().is_err_and(|e| e.contains("pending")),
            "{second:?}"
        );
        assert_eq!(threads.made.lock().unwrap().len(), 1, "nothing made again");
    }

    #[tokio::test]
    async fn a_sibling_opener_does_not_block_other_siblings() {
        let (store, _writer, dir) = crate::store::tests::open_temp("parallel-siblings");
        let threads = with_opener(
            vec![
                Ok("51".into()),
                Ok("52".into()),
                Err((false, "no permission".into())),
            ],
            None,
        );
        let lanes = making(&store, &dir, &threads);
        lanes
            .start_thread("first", "First", ThreadStart::Message(SOURCE))
            .await
            .unwrap();
        let mut second =
            std::pin::pin!(lanes.start_thread("second", "Second", ThreadStart::Message(SOURCE)));
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = &mut second => panic!("opener has no answer: {result:?}"),
                () = threads.posting.notified() => {}
            }
            let third = lanes
                .start_thread("third", "Third", ThreadStart::Message(SOURCE))
                .await;
            assert_eq!(third, Err("thread not created: no permission".into()));
        })
        .await
        .expect("another sibling can reach Discord while the opener waits");
    }

    #[tokio::test]
    async fn a_standalone_thread_id_survives_shutdown_during_its_opener() {
        let (store, _writer, dir) = crate::store::tests::open_temp("interrupted-opener");
        let threads = with_opener(vec![Ok("51".into()), Ok("52".into())], None);
        let lanes = making(&store, &dir, &threads);
        lanes
            .start_thread("first", "First", ThreadStart::Message(SOURCE))
            .await
            .unwrap();
        let posting = threads.posting.notified();
        {
            let opening = lanes.start_thread("second", "Second", ThreadStart::Message(SOURCE));
            tokio::select! {
                result = opening => panic!("opener has no answer: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(5), posting) => {
                    result.expect("the opener starts");
                }
            }
        }
        drop(lanes);
        let restarted = making(&store, &dir, &threads);
        let receipt = restarted
            .journal(&format!("{SOURCE}#second"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.state, "created");
        assert_eq!(receipt.thread.as_deref(), Some("52"));
        let why = restarted
            .start_thread("second", "Second", ThreadStart::Message(SOURCE))
            .await
            .unwrap_err();
        assert!(
            why.contains("source link was not confirmed") && why.contains("discord:52"),
            "{why}"
        );
        assert_eq!(threads.made.lock().unwrap().len(), 2, "nothing made again");
    }

    #[tokio::test]
    async fn a_standalone_thread_with_a_refused_opener_reports_the_partial_outcome() {
        let (store, _writer, dir) = crate::store::tests::open_temp("refused-opener");
        let threads = with_opener(
            vec![Ok("51".into()), Ok("52".into())],
            Some(Posted::Rejected("missing permission".into())),
        );
        let lanes = making(&store, &dir, &threads);
        lanes
            .start_thread("first", "First", ThreadStart::Message(SOURCE))
            .await
            .unwrap();
        let why = lanes
            .start_thread("second", "Second", ThreadStart::Message(SOURCE))
            .await
            .unwrap_err();
        assert!(
            why.contains("source link rejected: missing permission"),
            "{why}"
        );
        assert!(why.contains("thread=\"discord:52\""), "{why}");
        let receipt = lanes
            .journal(&format!("{SOURCE}#second"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.state, "created");
        assert_eq!(receipt.thread.as_deref(), Some("52"));
    }
}
