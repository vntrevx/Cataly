//! What the intake of every relay shares (DESIGN 5.1): health for `cataly <relay> status` (MSG
//! req. 15), the supervised start-serve-stop loop, and the handling round that drains the durable
//! arrival queue through the pipeline and posts answers, driven by the lead's events. A relay brings
//! its live source (Gateway, long poll, Socket Mode) and its start-up checks; one stalled relay never
//! delays another, since each runs in its own task with its own queue (MSG req. 2).

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::{Notify, RwLock, broadcast, oneshot, watch};

use super::Relay;
use super::pipeline::{Arrival, Core, HandoffSource, Step};
use crate::config::Config;
use crate::host::lead::{Events, Lead};
use crate::host::{Runtime, SessionEvent, Status};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::store::Store;
use crate::store::relay::{Arrived, QueueRow, RelayDone, RelayWrite};
use crate::sys::latency::Latency;
use crate::sys::now_ms;

/// A failed start that may pass is tried again after this long.
pub(crate) const RETRY_START: Duration = Duration::from_secs(30);
/// Leave time for the store and the reply within the CLI's 30-second call.
const RESET_WAIT: Duration = Duration::from_secs(20);
/// The handling round runs at least this often while work is open.
pub(super) const TICK: Duration = Duration::from_secs(3);
const IDLE_TICK: Duration = Duration::from_secs(30);

/// Intake health (DISC-IN req. 60, MSG req. 15).
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct Health {
    /// `off`, `starting`, `connecting`, `connected`, `unhealthy`, `stopped`.
    pub(crate) state: String,
    pub(crate) reason: Option<String>,
    /// The relay's own account: the bot, or workspace and member.
    pub(crate) bot: Option<String>,
    pub(crate) owner: Option<String>,
    pub(crate) connected_ms: Option<i64>,
    /// The catch-up read owed for this connection finished.
    pub(crate) caught_up: bool,
    /// Discord channels still in scope, not the historical positions in the store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) watched_channels: Option<usize>,
    /// Completion of a Discord handling round, independent of Gateway heartbeats.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_round_ms: Option<i64>,
    pub(crate) buttons: bool,
    /// Followed Discord threads; remembered Slack threads.
    pub(crate) followed_threads: usize,
    pub(crate) last_event_ms: Option<i64>,
    pub(crate) last_error: Option<String>,
}

impl Health {
    /// A quiet Gateway is normal. Even an idle handler finishes a round every 30 seconds.
    pub(crate) fn discord_problem(&self, oldest: Option<i64>, now: i64) -> Option<&'static str> {
        let overdue = |at: i64| now.saturating_sub(at) >= 120_000;
        if self.state == "stopped" {
            Some("intake stopped; not processing messages")
        } else if self.state == "connected" && self.watched_channels == Some(0) {
            Some(
                "no readable watched channels; check channel IDs and Discord permissions, then run cataly config reload",
            )
        } else if oldest.is_some_and(overdue) {
            Some("a message has waited in the arrival queue for at least 2 minutes")
        } else if self.state == "connected"
            && self
                .last_round_ms
                .or(self.connected_ms)
                .is_some_and(overdue)
        {
            Some("no message processing round has finished in 2 minutes")
        } else {
            None
        }
    }
}

/// Where an answer's time goes between its text being read and its first part posted (DESIGN 2.3).
#[derive(Debug, Clone, Default)]
pub(crate) struct AnswerLatency {
    /// One read of the waiting answers in the session file.
    pub(crate) read: Latency,
    /// One lookup of the room an answer goes to.
    pub(crate) room: Latency,
    /// One part's post: request sent to its confirming response.
    pub(crate) post: Latency,
    /// An answer stored to its first part's post stored.
    pub(crate) first_part: Latency,
}

impl AnswerLatency {
    pub(crate) fn stats(&self) -> crate::proto::AnswerStats {
        crate::proto::AnswerStats {
            read: self.read.summary().map(Into::into),
            room: self.room.summary().map(Into::into),
            post: self.post.summary().map(Into::into),
            first_part: self.first_part.summary().map(Into::into),
        }
    }
}

/// What the hub keeps of one relay's intake: health, the restart signal, the measurements and the
/// part tries its stop waits for.
#[derive(Default)]
pub(crate) struct Shared {
    health: Mutex<Health>,
    pub(crate) guidance: Arc<super::guidance::Invitations>,
    /// Restarts intake (after a reset or a release).
    pub(crate) kick: Notify,
    /// Only reset and the admission of a new attempt contend for this gate.
    start: tokio::sync::Mutex<()>,
    /// One receiver per active attempt and per pipeline, including detached writers.
    writers: OnceLock<watch::Sender<()>>,
    /// Frame or poll response read to OMP `agent_start` (DESIGN 2.3).
    pub(crate) wake_latency: Latency,
    /// Connection established to its catch-up read finished.
    pub(crate) catch_up_latency: Latency,
    /// Receive time minus the platform's message time (TELE-07).
    pub(crate) receive_lag: Latency,
    /// The answer path by stage.
    pub(crate) answer: AnswerLatency,
    /// Answers the lead gave with its tool, for the next handling round (DISC-OUT req. 21).
    answers: Mutex<VecDeque<LeadAnswer>>,
    /// Wakes the handling round for a new answer.
    pub(crate) answer_wake: Notify,
    answer_ids: AtomicU64,
    /// Held shared by each part's try from before it starts until its outcome is stored, and
    /// exclusively by the hub's stop ([`Shared::tries_ended`]).
    pub(crate) tries: Arc<RwLock<()>>,
}

/// Only the hub can supply a pre-cut preview or a switch result bound to its acknowledgment.
pub(crate) enum AnswerText {
    Plain(String),
    Guidance {
        text: String,
        parts: Arc<[String]>,
    },
    Switch {
        text: String,
        route: Box<crate::store::relay::SwitchRoute>,
    },
}

/// An answer the lead gave with its tool's `answer` operation, waiting for the relay's round.
pub(crate) struct LeadAnswer {
    id: u64,
    pub(crate) room: String,
    pub(crate) message: String,
    pub(crate) text: AnswerText,
    /// Another room to post in, such as a thread the lead opened.
    pub(crate) to: Option<String>,
    /// Checked files posted after the text (canonical paths).
    pub(crate) files: Vec<String>,
    pub(crate) restart_result: bool,
    pub(crate) progress: bool,
    /// The follow-up's own ID (a timer's occurrence): the same text under another ID is a new
    /// follow-up, not a repeat.
    pub(crate) occurrence: Option<String>,
    pub(crate) done: oneshot::Sender<Result<String, String>>,
}

/// How long the lead's `answer` call waits for the relay's round to take and post it; the lead's
/// tool definition gives the bridge longer (`hub::tool`).
pub(crate) const ANSWER_WAIT: Duration = Duration::from_secs(120);

impl Shared {
    pub(crate) fn health(&self) -> Health {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Health> {
        self.health.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn set(&self, f: impl FnOnce(&mut Health)) {
        f(&mut self.lock());
    }

    pub(super) fn writer(&self) -> watch::Receiver<()> {
        self.writers
            .get_or_init(|| watch::channel(()).0)
            .subscribe()
    }

    /// Stop the old intake before clearing its binding. No new attempt can bind until the
    /// reset commits. The store processes any already queued writes ahead of the reset.
    pub(crate) async fn reset(&self, store: &Store, relay: &str) -> Result<(), String> {
        let drain = async {
            let gate = self.start.lock().await;
            if let Some(writers) = self.writers.get()
                && !writers.is_closed()
            {
                self.kick.notify_one();
                writers.closed().await;
            }
            gate
        };
        let _gate = tokio::time::timeout(RESET_WAIT, drain).await.map_err(|_| {
            format!("{relay} intake is still busy; nothing reset. Try again later.")
        })?;
        store
            .relay(RelayWrite::Reset {
                relay: relay.into(),
            })
            .await
            .map_err(|e| e.to_string())?;
        self.guidance.clear();
        // A stopped intake, including one that failed while draining, needs a fresh wake.
        self.kick.notify_one();
        Ok(())
    }

    /// Waits for this relay's part try under way to end with its outcome stored. The hub's stop is
    /// raised first, so no other try starts and the exit cuts none (DISC-OUT req. 27).
    pub(crate) async fn tries_ended(&self, relay: &str) {
        if self.tries.try_write().is_err() {
            log::info(
                "the stop waits for the answer part being posted",
                &[("relay", &relay)],
            );
            drop(self.tries.write().await);
        }
    }

    fn queue(&self) -> MutexGuard<'_, VecDeque<LeadAnswer>> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hands the lead's answer to `message` in `room` to the relay's handling round and waits for
    /// its outcome. One the round has not taken within [`ANSWER_WAIT`] is taken back unposted.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn answer(
        &self,
        room: &str,
        message: &str,
        text: AnswerText,
        to: Option<&str>,
        files: Vec<String>,
        restart_result: bool,
        occurrence: Option<&str>,
        progress: bool,
    ) -> Result<String, String> {
        if self.health().state == "off" {
            return Err("this messenger's intake is off: nothing can be posted there".into());
        }
        let id = self.answer_ids.fetch_add(1, Ordering::Relaxed);
        let (done, outcome) = oneshot::channel();
        self.queue().push_back(LeadAnswer {
            id,
            room: room.into(),
            message: message.into(),
            text,
            to: to.map(str::to_string),
            files,
            restart_result,
            progress,
            occurrence: occurrence.map(str::to_string),
            done,
        });
        self.answer_wake.notify_one();
        match tokio::time::timeout(ANSWER_WAIT, outcome).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                Err("the messenger stopped while posting: check before answering again".into())
            }
            Err(_) => {
                let mut queue = self.queue();
                match queue.iter().position(|a| a.id == id) {
                    Some(at) => {
                        queue.remove(at);
                        Err(format!(
                            "the messenger did not take the answer within {} s (not connected?): nothing was posted",
                            ANSWER_WAIT.as_secs()
                        ))
                    }
                    None => Err(
                        "the answer is still being posted: calling again with the same text only reports it"
                            .into(),
                    ),
                }
            }
        }
    }

    /// The answers waiting for the handling round, oldest first.
    pub(crate) fn take_answers(&self) -> Vec<LeadAnswer> {
        self.queue().drain(..).collect()
    }
}

/// Why a start or a run ended.
pub(crate) enum Stop {
    /// Waits for a config change or the owner (bad token, binding, permission).
    Fatal(String),
    /// May pass by itself (network); tried again after 30 s.
    Retry(String),
    /// The config changed or the owner asked: start again now.
    Again,
    Shutdown,
}

/// One live source per intake. Dropping the intake cancels the source even during unwinding;
/// a panic in the source belongs to the same supervised task, not to hub shutdown.
pub(super) struct Source(tokio::task::JoinHandle<Stop>);

impl Source {
    pub(super) fn spawn(source: impl Future<Output = Stop> + Send + 'static) -> Self {
        Self(crate::sys::spawn(source))
    }

    pub(super) async fn join(&mut self) -> Stop {
        match (&mut self.0).await {
            Ok(end) => end,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => Stop::Retry("relay source cancelled".into()),
        }
    }

    /// The Gateway has no per-attempt halt channel. Wait for its cancellation before restarting.
    pub(super) async fn cancel(mut self) {
        self.0.abort();
        self.join().await;
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The supervised intake task of one relay: runs while `off` finds nothing missing in the config;
/// fatal conditions wait for the owner instead of ending the task (DISC-IN req. 1-3, 20).
pub(crate) async fn supervise<F, Fut>(
    name: &'static str,
    shared: Arc<Shared>,
    config_rx: watch::Receiver<Arc<Config>>,
    shutdown: watch::Receiver<bool>,
    events: Events,
    mut off: impl Fn(&Config) -> Option<String> + Send,
    mut attempt: F,
) -> Result<(), String>
where
    F: FnMut(Arc<Config>) -> Fut + Send,
    Fut: Future<Output = Stop> + Send,
{
    // Share the loop across relays, boxing only a live connection attempt.
    supervise_loop(
        name,
        shared,
        config_rx,
        shutdown,
        events,
        &mut off,
        &mut |config| Box::pin(attempt(config)),
    )
    .await
}

async fn supervise_loop<'a>(
    name: &'static str,
    shared: Arc<Shared>,
    mut config_rx: watch::Receiver<Arc<Config>>,
    mut shutdown: watch::Receiver<bool>,
    events: Events,
    off: &mut (dyn FnMut(&Config) -> Option<String> + Send),
    attempt: &mut (dyn FnMut(Arc<Config>) -> futures_util::future::BoxFuture<'a, Stop> + Send),
) -> Result<(), String> {
    let mut reported: Option<String> = None;
    loop {
        let gate = shared.start.lock().await;
        if *shutdown.borrow() {
            return Ok(());
        }
        // This start already covers releases and resets that raced the last stop.
        let _ = futures_util::FutureExt::now_or_never(shared.kick.notified());
        let config = Arc::clone(&config_rx.borrow_and_update());
        let wait = if let Some(reason) = off(&config) {
            drop(gate);
            shared.set(|h| {
                *h = Health {
                    state: "off".into(),
                    reason: Some(reason),
                    ..Health::default()
                };
            });
            None
        } else {
            let _attempt = shared.writer();
            drop(gate);
            shared.set(|h| h.state = "starting".into());
            let (reason, retry) = match attempt(config).await {
                Stop::Shutdown => return Ok(()),
                Stop::Again => continue,
                Stop::Fatal(reason) => (reason, None),
                Stop::Retry(reason) => (reason, Some(RETRY_START)),
            };
            // Suppress repeated notices, never change the restart policy of a failure.
            shared.set(|h| {
                h.state = "stopped".into();
                h.reason = Some(reason.clone());
                h.caught_up = false;
            });
            if reported.as_ref() != Some(&reason) {
                stopped(name, &events, &reason);
                reported = Some(reason);
            }
            retry
        };
        tokio::select! {
            _ = config_rx.changed() => {}
            () = shared.kick.notified() => {}
            () = async {
                match wait {
                    Some(w) => tokio::time::sleep(w).await,
                    None => std::future::pending().await,
                }
            } => {}
            _ = shutdown.changed() => {}
        }
    }
}

fn stopped(name: &'static str, events: &Events, reason: &str) {
    log::warn(
        "relay intake stopped",
        &[("relay", &name), ("reason", &reason)],
    );
    events(
        Emit::new(EventKind::RelayStopped, Severity::Warning, true, name)
            .with("relay", name)
            .with("reason", reason),
    );
}

/// Binds the relay's state to (account, owner), refusing state that belongs to another pair
/// (DISC-IN req. 3; TELE req. 17; SLACK-03).
pub(crate) async fn bind(
    store: &Store,
    relay: &str,
    account: &str,
    owner: &str,
) -> Result<(), Stop> {
    let bound = store
        .relay(RelayWrite::Bind {
            relay: relay.into(),
            account: account.into(),
            owner: owner.into(),
        })
        .await
        .map_err(|e| Stop::Retry(e.to_string()))?;
    if let RelayDone::Bound(Some((account, was))) = bound {
        return Err(Stop::Fatal(format!(
            "intake state belongs to account {account} and owner {was}; `cataly {relay} reset` starts afresh"
        )));
    }
    Ok(())
}

/// Only the serving loop reads lead events and decides when a reply is final. A failed session
/// stops the busy indicator but is not evidence that a running turn finished its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LeadTurn {
    Unknown,
    Running,
    Ended,
}

impl LeadTurn {
    fn observe(&mut self, event: &SessionEvent, wake: &Notify) {
        match event {
            SessionEvent::TurnStarted => *self = Self::Running,
            event if event.ends_turn() => {
                *self = Self::Ended;
                wake.notify_one();
            }
            SessionEvent::Fault { .. } | SessionEvent::Stopped { .. } => {
                if *self == Self::Running {
                    *self = Self::Unknown;
                }
                wake.notify_one();
            }
            _ => {}
        }
    }

    /// A missed start invalidates an earlier end just as a missed end invalidates a start.
    fn recover(status: Option<Status>) -> Self {
        match status {
            Some(Status::Working) => Self::Running,
            Some(Status::Idle) => Self::Ended,
            _ => Self::Unknown,
        }
    }

    pub(super) async fn next<T: Runtime>(
        &mut self,
        events: &mut broadcast::Receiver<SessionEvent>,
        lead: &Lead<T>,
        wake: &Notify,
    ) -> Option<SessionEvent> {
        match events.recv().await {
            Ok(event) => {
                self.observe(&event, wake);
                Some(event)
            }
            Err(error) => {
                if error == broadcast::error::RecvError::Closed {
                    *events = lead.follow();
                }
                *self = Self::recover(lead.snapshot().map(|s| s.status));
                None
            }
        }
    }
}

/// The handling round of a relay without questions (Telegram, Slack): queue, answers, lead events.
pub(crate) struct Round<T: Runtime> {
    pub(super) core: Arc<Core<T>>,
    pub(crate) wake: Notify,
    /// Rooms awaiting history; None fences every room until the source lists them.
    recovering: RwLock<Option<HashSet<String>>>,
}

impl<T: Runtime> Round<T> {
    pub(super) fn new(core: Arc<Core<T>>) -> Self {
        Self {
            core,
            wake: Notify::new(),
            recovering: RwLock::new(Some(HashSet::new())),
        }
    }

    /// Changes the rooms whose hand-offs wait for catch-up, without blocking durable arrivals.
    /// The write lock waits out any drain using an older queue snapshot.
    pub(crate) async fn recovering(&self, rooms: Option<HashSet<String>>) {
        *self.recovering.write().await = rooms;
        self.wake.notify_one();
    }

    /// Releases one room after its history is durably queued.
    pub(crate) async fn recovered(&self, room: &str) {
        if let Some(rooms) = self.recovering.write().await.as_mut() {
            rooms.remove(room);
        }
        self.wake.notify_one();
    }

    /// Queues an owner message durably (MSG req. 4): its position moves only after hand-off.
    /// `read_at` is when its frame or poll response was read, for the wake latency.
    pub(crate) async fn arrive(
        &self,
        room: &str,
        message: &str,
        seq: i64,
        parent: Option<&str>,
        raw: String,
        read_at: Instant,
    ) -> Result<Arrived, String> {
        let arrival = Arrival {
            in_snapshot: false,
            room: room.into(),
            message: message.into(),
            seq,
            parent: parent.map(str::to_string),
            raw,
        };
        self.core.arrive(arrival, Some(read_at), &self.wake).await
    }

    /// Runs rounds until `source` ends, the config's `settings` change, or the owner or a shutdown
    /// stops them. `source` (the poller or socket) runs on a stop signal of its own that is raised,
    /// and the task joined, before this returns: a restart never leaves the old source running
    /// beside the next one with the settings it was started with.
    pub(crate) async fn serve<S, F>(
        &self,
        source: impl FnOnce(watch::Receiver<bool>) -> F + Send,
        mut config: watch::Receiver<Arc<Config>>,
        started: Arc<Config>,
        settings: impl Fn(&Config) -> &S + Send + Sync,
        shared: &Shared,
        shutdown: watch::Receiver<bool>,
    ) -> Stop
    where
        S: Clone + PartialEq + Send + Sync,
        F: Future<Output = Stop> + Send + 'static,
    {
        // A reload may have overtaken the identity checks. Mark exactly the version we
        // compare as seen, keeping it stable until its source has been admitted.
        let (current, halt, task) = {
            let applied = config.borrow_and_update();
            let current = settings(&started);
            if settings(&applied) != current {
                return Stop::Again;
            }
            let (halt, halted) = watch::channel(false);
            (current.clone(), halt, Source::spawn(source(halted)))
        };
        drop(started);
        let changed = |next: &Config| settings(next) != &current;
        self.serve_started(task, halt, config, &changed, shared, shutdown)
            .await
    }

    async fn serve_started(
        &self,
        mut task: Source,
        halt: watch::Sender<bool>,
        mut config: watch::Receiver<Arc<Config>>,
        changed: &(dyn Fn(&Config) -> bool + Sync),
        shared: &Shared,
        mut shutdown: watch::Receiver<bool>,
    ) -> Stop {
        let _notices = self.core.start_notices();
        let mut events = self.core.lead.follow();
        let mut turn = LeadTurn::Unknown;
        let end = loop {
            let retry = self.round(shared, turn).await;
            let mut tick = if turn == LeadTurn::Running || self.busy().await {
                TICK
            } else {
                IDLE_TICK
            };
            if let Some(at) = retry {
                tick = tick.min(at.saturating_duration_since(Instant::now()));
            }
            // The stop first: a wake-up ready beside it starts no new round.
            tokio::select! {
                biased;
                _ = shutdown.changed() => break Stop::Shutdown,
                end = task.join() => return end,
                () = shared.kick.notified() => break Stop::Again,
                () = self.wake.notified() => {}
                () = shared.answer_wake.notified() => {}
                _ = turn.next(&mut events, &self.core.lead, &self.wake) => {}
                () = tokio::time::sleep(tick) => {}
                _ = config.changed() => {
                    if changed(&config.borrow_and_update()) {
                        break Stop::Again;
                    }
                }
            }
        };
        let _ = halt.send(true);
        match task.join().await {
            failed @ (Stop::Fatal(_) | Stop::Retry(_)) if matches!(end, Stop::Again) => failed,
            _ => end,
        }
    }

    async fn busy(&self) -> bool {
        let name = self.core.name;
        self.core
            .store
            .read(move |r| {
                Ok(r.queue_waiting(name)?
                    || !r.answers_open(name)?.is_empty()
                    || !r.controls_posting(name)?.is_empty())
            })
            .await
            .unwrap_or(true)
    }

    async fn round(&self, shared: &Shared, turn: LeadTurn) -> Option<Instant> {
        self.core.lead_answers(shared).await;
        // Keep the fence through the queue snapshot and its drain: releasing a room must
        // trigger a fresh snapshot, which includes the older messages just found by catch-up.
        let recovering = self.recovering.read().await;
        let drained = self
            .core
            .drain(|row| {
                let blocked = recovering
                    .as_ref()
                    .is_none_or(|rooms| rooms.contains(&row.room));
                async move {
                    if blocked {
                        Ok(Step::Deferred)
                    } else {
                        self.handle(&row).await
                    }
                }
            })
            .await;
        drop(recovering);
        if let Err(e) = drained {
            log::warn(
                "relay queue not drained",
                &[("relay", &self.core.name), ("error", &e)],
            );
        }
        match self.core.answers(turn == LeadTurn::Ended).await {
            Ok(retry) => retry,
            Err(e) => {
                log::warn(
                    "relay answers not posted",
                    &[("relay", &self.core.name), ("error", &e)],
                );
                Some(Instant::now() + TICK)
            }
        }
    }

    async fn handle(&self, row: &QueueRow) -> Result<Step, String> {
        match self.core.prepare_inbound(row).await? {
            std::ops::ControlFlow::Break(step) => Ok(step),
            std::ops::ControlFlow::Continue((inbound, read_at)) => {
                self.core
                    .hand_off(row, &inbound, read_at, HandoffSource::Room)
                    .await
            }
        }
    }
}

/// Marks an event seen now in a relay's health.
pub(crate) fn touched(shared: &Shared) {
    shared.set(|h| h.last_event_ms = Some(now_ms()));
}

/// What a relay's intake needs from the hub (Telegram, Slack).
pub(crate) struct Env<T: Runtime> {
    pub(crate) config: watch::Receiver<Arc<Config>>,
    pub(crate) store: Store,
    pub(crate) lead: Arc<Lead<T>>,
    pub(crate) lanes: Arc<crate::lanes::Lanes<T>>,
    pub(crate) events: Events,
    pub(crate) spill_dir: std::path::PathBuf,
    /// Token files default to `secrets/` beside it.
    pub(crate) config_file: std::path::PathBuf,
}

impl<T: Runtime> Env<T> {
    /// Supervise an owner-gated relay, giving each start its own shutdown receiver.
    pub(super) async fn run<F: Future<Output = Stop> + Send>(
        self: Arc<Self>,
        name: &'static str,
        shared: Arc<Shared>,
        shutdown: watch::Receiver<bool>,
        enabled: impl Fn(&Config) -> bool + Send,
        start: impl Fn(Arc<Shared>, Arc<Self>, Arc<Config>, watch::Receiver<bool>) -> F + Send,
    ) -> Result<(), String> {
        let stop = shutdown.clone();
        supervise(
            name,
            Arc::clone(&shared),
            self.config.clone(),
            shutdown,
            Arc::clone(&self.events),
            move |c| (!enabled(c)).then(|| format!("set [{name}] owner to start intake")),
            move |config| start(Arc::clone(&shared), Arc::clone(&self), config, stop.clone()),
        )
        .await
    }

    pub(super) fn round<R: Relay>(
        &self,
        relay: Arc<R>,
        shared: &Shared,
        stop: &watch::Receiver<bool>,
    ) -> Arc<Round<T>> {
        let parts = super::pipeline::Parts {
            store: self.store.clone(),
            lead: Arc::clone(&self.lead),
            lanes: Arc::clone(&self.lanes),
            spill_dir: self.spill_dir.clone(),
            events: Arc::clone(&self.events),
            config: self.config.clone(),
            stop: stop.clone(),
        };
        Arc::new(Round::new(Core::new(relay, parts, shared)))
    }
}

/// A relay's token file: the configured path, else `<config dir>/secrets/<name>`.
pub(crate) fn secret_path(
    configured: Option<&std::path::PathBuf>,
    config_file: &std::path::Path,
    name: &str,
) -> std::path::PathBuf {
    configured.cloned().unwrap_or_else(|| {
        config_file
            .parent()
            .unwrap_or(std::path::Path::new("/"))
            .join("secrets")
            .join(name)
    })
}

/// Reads an owner-only token file (SLACK req. 35): missing, empty, foreign-owned, too open or not a
/// regular file is refused, and the error names only the path. The secret read is masked from then
/// on wherever the hub shows text.
pub(crate) fn read_secret(path: &std::path::Path) -> Result<String, String> {
    match crate::sys::fs::read_private(path, 64 * 1024) {
        Ok(Some(bytes)) => {
            let text =
                String::from_utf8(bytes).map_err(|_| format!("{} is not text", path.display()))?;
            let text = text.trim().to_string();
            if text.is_empty() {
                Err(format!("{} is empty", path.display()))
            } else {
                crate::sys::secrets::learn(&text);
                Ok(text)
            }
        }
        Ok(None) => Err(format!("no token file at {}", path.display())),
        Err(e) => Err(format!("token file {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use crate::sys::fs::{create_atomic, tests::scratch};
    use crate::sys::secrets::mask_known;

    #[test]
    fn a_continuation_is_not_final_and_lag_cannot_keep_a_stale_end() {
        use super::{LeadTurn, Notify, SessionEvent, Status};

        let mut turn = LeadTurn::Unknown;
        let wake = Notify::new();
        turn.observe(&SessionEvent::TurnStarted, &wake);
        let end = |awaiting| SessionEvent::TurnEnded {
            will_continue: true,
            awaiting,
            at_ms: 1,
        };
        turn.observe(&end(false), &wake);
        assert_eq!(turn, LeadTurn::Running);
        turn.observe(&end(true), &wake);
        assert_eq!(turn, LeadTurn::Ended);
        turn = LeadTurn::recover(Some(Status::Working));
        turn.observe(
            &SessionEvent::Fault {
                reason: "lost".into(),
            },
            &wake,
        );
        assert_eq!(turn, LeadTurn::Unknown);
        assert_eq!(LeadTurn::recover(Some(Status::Idle)), LeadTurn::Ended);
        assert_eq!(LeadTurn::recover(Some(Status::Blocked)), LeadTurn::Unknown);
    }

    #[tokio::test]
    async fn an_intake_cannot_leave_its_old_source_running_or_swallow_its_panic() {
        use super::Source;
        use tokio::sync::oneshot;

        let (held, released) = oneshot::channel::<()>();
        let (started, running) = oneshot::channel();
        let source = Source::spawn(async move {
            let _held = held;
            started.send(()).unwrap();
            std::future::pending().await
        });
        running.await.unwrap();
        drop(source);
        let released = tokio::time::timeout(super::TICK, released).await.unwrap();
        assert!(released.is_err());

        let intake = tokio::spawn(async {
            let mut source = Source::spawn(async { panic!("poller failed") });
            source.join().await;
        });
        assert!(intake.await.unwrap_err().is_panic());
    }

    #[tokio::test]
    async fn reset_drains_the_old_round_and_its_writers_before_rebinding() {
        use super::{Config, RelayWrite, Shared, Stop, bind, supervise};
        use crate::host::inbox::LEAD;
        use crate::store::relay::OwnerWords;
        use futures_util::FutureExt as _;
        use std::sync::Arc;
        use tokio::sync::{oneshot, watch};

        let (store, _writer, _dir) = crate::store::tests::open_temp("relay-reset-drain");
        let shared = Arc::new(Shared::default());
        let (_reload, config) = watch::channel(Arc::new(Config::default()));
        let (_stop, shutdown) = watch::channel(false);
        assert!(bind(&store, "telegram", "bot", "old").await.is_ok());
        let (done, pending) = oneshot::channel();
        let mut first = Some(done);
        let task = supervise(
            "telegram",
            Arc::clone(&shared),
            config,
            shutdown,
            Arc::new(|_| {}),
            |_| None,
            |_| {
                let (shared, store, old) = (&shared, &store, first.take());
                async move {
                    let Some(done) = old else {
                        assert!(bind(store, "telegram", "bot", "new").await.is_ok());
                        return Stop::Shutdown;
                    };
                    // The old round was processing a message when reset arrived.
                    shared.kick.notified().await;
                    store
                        .relay(RelayWrite::Handed {
                            relay: "telegram".into(),
                            room: "room".into(),
                            message: "1".into(),
                            seq: 1,
                            target: LEAD.into(),
                            request_id: "telegram:room:1".into(),
                            digest: "digest".into(),
                            words: Some(OwnerWords::Lead {
                                text: "old owner's request".into(),
                                original_owner_sent_ms: Some(1),
                                superkit_text: None,
                            }),
                        })
                        .await
                        .unwrap();
                    done.send(shared.writer()).unwrap();
                    Stop::Again
                }
            },
        );
        tokio::pin!(task);
        assert!(task.as_mut().now_or_never().is_none());
        let reset = shared.reset(&store, "telegram");
        tokio::pin!(reset);
        let writer = tokio::select! {
            result = &mut task => panic!("restarted before draining: {result:?}"),
            result = &mut reset => panic!("reset before draining: {result:?}"),
            writer = pending => writer.unwrap(),
        };
        // A concurrent release wakes intake with the same config, not a new config revision.
        shared.kick.notify_one();
        assert!(task.as_mut().now_or_never().is_none());
        assert!(reset.as_mut().now_or_never().is_none());
        let proof = || store.read(|r| r.owner_word("telegram", "room", "1", LEAD));
        assert!(proof().await.unwrap().is_some());
        drop(writer);
        reset.await.unwrap();
        task.await.unwrap();
        assert_eq!(proof().await.unwrap(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn reset_times_out_without_unbinding_and_retries_without_a_running_intake() {
        use super::{Shared, Stop, bind};

        let (store, _writer, _dir) = crate::store::tests::open_temp("relay-reset-busy");
        let shared = Shared::default();
        assert!(bind(&store, "slack", "team", "old").await.is_ok());
        let pending = shared.writer();
        assert!(shared.reset(&store, "slack").await.is_err());
        assert!(matches!(
            bind(&store, "slack", "team", "new").await,
            Err(Stop::Fatal(_))
        ));
        drop(pending);
        shared.reset(&store, "slack").await.unwrap();
        assert!(bind(&store, "slack", "team", "new").await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_failures_keep_their_retry_policy_when_the_notice_is_suppressed() {
        use super::{Config, RETRY_START, Shared, Stop, supervise};
        use futures_util::FutureExt as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        use tokio::sync::watch;

        let shared = Arc::new(Shared::default());
        let (_reload, config) = watch::channel(Arc::new(Config::default()));
        let (stop, shutdown) = watch::channel(false);
        let attempts = AtomicUsize::new(0);
        let (notices, mut received) = tokio::sync::mpsc::unbounded_channel();
        let task = supervise(
            "telegram",
            Arc::clone(&shared),
            config,
            shutdown,
            Arc::new(move |e| notices.send(e).unwrap()),
            |_| None,
            |_| {
                std::future::ready(if attempts.fetch_add(1, Relaxed) < 2 {
                    Stop::Retry("same reason".into())
                } else {
                    Stop::Fatal("same reason".into())
                })
            },
        );
        tokio::pin!(task);
        for n in 1..=3 {
            assert!(task.as_mut().now_or_never().is_none());
            assert_eq!(attempts.load(Relaxed), n);
            tokio::time::advance(RETRY_START * 2).await;
        }
        assert!(task.as_mut().now_or_never().is_none());
        assert_eq!(
            attempts.load(Relaxed),
            3,
            "fatal failure must wait for the owner"
        );
        shared.kick.notify_one();
        assert!(task.as_mut().now_or_never().is_none());
        assert_eq!(attempts.load(Relaxed), 4);
        tokio::time::advance(RETRY_START * 2).await;
        assert!(task.as_mut().now_or_never().is_none());
        assert_eq!(attempts.load(Relaxed), 4);
        assert_eq!(shared.health().reason.as_deref(), Some("same reason"));
        assert!(received.try_recv().is_ok());
        assert!(received.try_recv().is_err());
        stop.send(true).unwrap();
        task.await.unwrap();
    }

    /// A token file's secret is masked once read, a short one is not; what is read or refused
    /// stays as it was.
    #[test]
    fn a_token_read_is_masked_from_then_on() {
        let dir = scratch("intake-secret");
        let token = dir.join("token");
        create_atomic(&token, b"  Tk7-river-sage-91\n").unwrap();
        assert_eq!(super::read_secret(&token).unwrap(), "Tk7-river-sage-91");
        assert_eq!(mask_known("a Tk7-river-sage-91 b"), "a [masked] b");
        let short = dir.join("short");
        create_atomic(&short, b"Tk7-sh\n").unwrap();
        assert_eq!(super::read_secret(&short).unwrap(), "Tk7-sh");
        assert_eq!(mask_known("a Tk7-sh b"), "a Tk7-sh b");
        let empty = dir.join("empty");
        create_atomic(&empty, b"\n").unwrap();
        let refused = super::read_secret(&empty).unwrap_err();
        assert_eq!(refused, format!("{} is empty", empty.display()));
    }
}
