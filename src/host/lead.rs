//! The standing lead (COORD-01, COORD-02, HOST-26, HOST-28, HOST-29): one session the hub starts,
//! with its resume rules, crash recovery, the session cap, and the API other
//! parts use to reach it:
//!
//! - [`Lead::deliver`] stores a message in the lead's inbox and delivers it when the lead can read;
//!   it returns a [`Receipt`] (slice 2b hands owner messages over with it, 2c urgent events).
//! - [`Lead::receipt`] reads a receipt again by request ID.
//!
//! Resume rule (acceptance check 12): the lead resumes its last session (same ID and file) after a
//! clean close; after an unclean stop with a free lease it resumes with a note; with a held lease it
//! is reported and not started. A configured lead session ID must be resumed exactly. When its OMP
//! exits by itself, the lead resumes with bounded backoff. Reaching the size threshold rolls a
//! verified, unpinned conversation over with a durable handoff ([`rollover`]). Startup
//! timeouts require verified cleanup and a free lease before retrying on the same transcript.
//! A lead idle for `[lead] idle_sleep` wakes for messages ([`sleep`]). A run
//! the provider refused or filtered offers the owner a clean start without replay ([`filtered`]).

pub(crate) mod filtered;
pub(crate) mod notice;
pub(crate) mod ownership;
mod rollover;
mod sleep;
mod switch;

pub(crate) use switch::recover_config;

use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast, watch};

use self::notice::{Cause, Hold};
use super::continuation::Continuation;
use super::inbox::{self, HUB_SENDER, LEAD, Listed, Mailbox, Message, Note, QUOTA_PREFIX, Receipt};
use super::{Control, Role, Runtime, SessionEvent, Snapshot, StartError, StartSpec, Status};
use crate::config::Config;
use crate::config::session::{RuntimeKind, default_lead_cwd};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::omp::Omp;
use crate::omp::launch::Target;
use crate::omp::transcript::{self, Folder};
use crate::proto::LeadStart;
use crate::store::Store;
use crate::store::host::{HostWrite, InboxStatus, SessionRow, SessionUpdate};
use crate::store::lead::LeadWrite;
use crate::sys::latency::Latency;
use crate::sys::now_ms;

/// How often the inbox is checked while a written batch waits for its entry.
const CONFIRM_TICK: Duration = Duration::from_secs(5);
/// Bound for unsampled in-process wakes; timestamps are telemetry, not delivery state.
const WAKE_TIMESTAMPS: usize = 1_000;
/// The sweep that retries anything left (COORD req. 16).
const SWEEP: Duration = Duration::from_mins(5);
/// How often an automatic start that is waiting looks again.
const AUTOSTART_TICK: Duration = Duration::from_secs(30);
/// The `meta` key keeping the lead's quota block (OPC-58) over its sleep, restarts and hub runs;
/// empty while none holds.
const QUOTA_KEY: &str = "lead_quota_blocked";
/// Bound for a graceful stop at hub shutdown: end of input, 15 s, TERM, 5 s, KILL and 5 s to reap
/// it, with 2 s for the state read before. The lead and every lane get all of it, so a slow exit
/// keeps its TERM grace in full instead of being dropped, and so killed, before its KILL is due.
pub(crate) const STOP_BUDGET: Duration = Duration::from_secs(30);

/// Builds one start from the current config, the local executable or worker command, and the
/// runtime the session runs on: the config's for a new local session, the stored one for a resume.
pub(crate) type Factory<R> = Box<dyn Fn(&Config, &Path, RuntimeKind) -> R + Send + Sync>;
/// Records a hub event.
pub(crate) type Events = Arc<dyn Fn(Emit) + Send + Sync>;

/// A configured cancellation is a receipt for the owner, not a request for another turn.
/// Keep the template fields without taking the dialog or the matched phrase.
pub(crate) fn spend_offer(role: Role, subject: &str) -> Emit {
    let role = match role {
        Role::Lead => "lead",
        Role::Lane => "work",
    };
    Emit::new(EventKind::SpendOffer, Severity::Warning, false, subject)
        .with("role", role)
        .with("dialog", "matched a configured spend phrase")
        .with("count", 1)
        .for_owner()
}

/// What the lead needs from the hub.
pub(crate) struct Env<R: Runtime> {
    pub(crate) config: watch::Receiver<Arc<Config>>,
    pub(crate) omp: Arc<Omp>,
    /// Whether the bridge link in OMP's extension folder is current (DESIGN 4.2, 12.2 C19).
    pub(crate) bridge_link: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    pub(crate) events: Events,
    pub(crate) store: Store,
    pub(crate) state_dir: PathBuf,
    pub(crate) make: Factory<R>,
}

/// Where the lead stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    NotStarted,
    Starting,
    Live,
    Stopped,
    /// Not started and not to be started automatically until the owner acts.
    Held,
    /// Its OMP was stopped after a long idle; the session is kept and resumed when a message that
    /// starts a turn arrives.
    Asleep,
}

/// `cataly chat status`.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct View {
    pub(crate) phase: Phase,
    pub(crate) reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) hold_cause: Option<Cause>,
    pub(crate) session: Option<Snapshot>,
    /// Includes the persisted block while no live session can report it.
    pub(crate) quota_blocked: bool,
    /// Pending entries that start a turn (urgent or the owner's).
    pub(crate) waiting: usize,
    /// Pending quiet notes; by design they wait for the next wake.
    pub(crate) notes: usize,
    pub(crate) sent: usize,
    pub(crate) in_doubt: usize,
    /// Source of the inbox counts and timing evidence for status, never the message bodies.
    #[serde(skip)]
    pub(crate) inbox: Option<InboxStatus>,
    /// The session kept while the lead is asleep, and since when.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) asleep: Option<Asleep>,
    pub(crate) anchor: Option<AnchorView>,
    pub(crate) recovery: Option<crate::store::host::episode::Episode>,
    /// The attempt starting now and how the last one ended, with the last lease answer.
    pub(crate) attempt: Attempt,
    /// A start is in its recovery: past the 15 s notice, or a retry is planned.
    pub(crate) recovering: bool,
    /// While held: the text the owner was told, in his language.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) notice: Option<String>,
    /// What the model check at binding found, while the lead keeps working (O11).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model_check: Option<String>,
    /// The target, startup and recovery evidence as `cataly chat status` prints it.
    pub(crate) startup: Vec<String>,
}

impl View {
    /// The target's ID and path, the startup phase with its elapsed time, the attempt count and
    /// next retry, how the last attempt ended in plain words in the owner's `language`, and the
    /// last lease answer.
    fn startup_lines(&self, now: i64, language: crate::config::Language) -> Vec<String> {
        let ago = |ms: i64| (now - ms).max(0) / 1000;
        let until = |ms: i64| ((ms - now).max(0) + 999) / 1000;
        let mut lines = Vec::new();
        if let Some(a) = &self.anchor {
            lines.push(format!("target   {} {}", a.session_id, a.session_file));
        }
        let episode = self.recovery.as_ref();
        let attempt = episode
            .filter(|e| e.state == "active")
            .map_or(1, |e| e.retries.saturating_add(1));
        if let (Phase::Starting, Some(started)) = (&self.phase, self.attempt.started_ms) {
            lines.push(format!(
                "startup  starting for {} s, attempt {attempt}; notice at {} s, attempt deadline {} s",
                ago(started),
                super::startup::STARTUP_NOTICE.as_secs(),
                super::startup::STARTUP_BUDGET.as_secs()
            ));
        }
        if let Some(e) = episode {
            match e.state.as_str() {
                "active" => {
                    let next = e
                        .next_ms
                        .map_or_else(String::new, |n| format!("; next retry in {} s", until(n)));
                    lines.push(format!(
                        "recovery {} retr{}{next}",
                        e.retries,
                        if e.retries == 1 { "y" } else { "ies" }
                    ));
                }
                "bound" => {}
                // The held text below says why in plain words; the raw cause is in `--json`.
                state => lines.push(format!(
                    "recovery {state} after {} retr{}",
                    e.retries,
                    if e.retries == 1 { "y" } else { "ies" },
                )),
            }
        }
        let name = |value: serde_json::Result<Value>| {
            value
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default()
        };
        if let Some(f) = &self.attempt.failed {
            // What happened, in plain words; its stage, outcome, cleanup and raw detail are in
            // `cataly chat status --json`.
            // A single timed-out attempt is not evidence that the recovery window ran out.
            let what = if f.outcome == Some(super::startup::StartupOutcome::Timeout)
                && f.cause == notice::Cause::Exhausted
            {
                match language {
                    crate::config::Language::Korean => "이번 시작 시도의 제한 시간이 지났어요.",
                    crate::config::Language::English => "This startup attempt timed out.",
                }
            } else {
                f.cause.text(language).0
            };
            let ago = ago(f.at_ms);
            lines.push(match language {
                crate::config::Language::Korean => format!("마지막 시도 ({ago}초 전): {what}"),
                crate::config::Language::English => {
                    format!("last attempt ({ago} s ago): {what}")
                }
            });
        }
        if let Some(l) = &self.attempt.lease {
            lines.push(format!(
                "lease    {} for {}, checked {} s ago",
                name(serde_json::to_value(l.lease)),
                l.session_id,
                ago(l.at_ms)
            ));
        }
        lines
    }
}

/// The start attempt evidence `cataly chat status` and `cataly health` show.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Attempt {
    /// When the attempt starting now began (ms); `None` while none starts.
    pub(crate) started_ms: Option<i64>,
    /// How the last attempt that did not bind ended.
    pub(crate) failed: Option<Failed>,
    /// The last lease answer for the lead's session.
    pub(crate) lease: Option<LeaseSeen>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Failed {
    pub(crate) at_ms: i64,
    pub(crate) stage: Option<super::startup::StartupStage>,
    pub(crate) outcome: Option<super::startup::StartupOutcome>,
    /// The process-ownership evidence of the attempt's cleanup.
    pub(crate) cleanup: Option<super::startup::Cleanup>,
    pub(crate) detail: String,
    /// What the failure is about, as the owner reads it.
    #[serde(skip)]
    pub(crate) cause: notice::Cause,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct LeaseSeen {
    pub(crate) session_id: String,
    pub(crate) lease: Lease,
    pub(crate) at_ms: i64,
}

/// The anchor of a target selection, as status shows it.
fn anchor_view(selected: crate::store::host::anchor::Selection) -> Option<AnchorView> {
    let row = selected.row?;
    Some(AnchorView {
        session_id: row.session_id?,
        session_file: row.session_file?,
        cwd: row.cwd,
        runtime: row.runtime,
        provenance: selected.provenance,
    })
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AnchorView {
    pub(crate) session_id: String,
    pub(crate) session_file: String,
    pub(crate) cwd: String,
    pub(crate) runtime: String,
    pub(crate) provenance: Option<String>,
}

/// The lead's kept session while it sleeps.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Asleep {
    #[serde(skip)]
    handle: String,
    pub(crate) session_id: String,
    pub(crate) since_ms: i64,
}

/// How the next start goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// A fresh session, why (for the owner), and the reason in full (for the log).
    Fresh(LeadStart, String),
    Resume {
        handle: String,
        id: String,
        file: PathBuf,
        /// The folder it recorded: a resume keeps it whatever a new session would get.
        cwd: PathBuf,
        note: Option<String>,
        /// The runtime it was started with: a resume stays on it (HOST req. 91).
        runtime: RuntimeKind,
    },
    Wait((String, PathBuf), Hold),
    Refuse(Hold),
}

/// The session a start opens, and where.
struct Chosen {
    target: Target,
    /// The session ID a resume must bind.
    expected: Option<String>,
    note: Option<String>,
    /// A resumed session's recorded working folder, else the one a new session gets.
    cwd: PathBuf,
    how: LeadStart,
    /// A resume's recorded runtime; a fresh session takes the configured one.
    runtime: Option<RuntimeKind>,
}

impl Chosen {
    fn fresh(dir: PathBuf, cwd: PathBuf, how: LeadStart) -> Self {
        Self {
            target: Target::Fresh(dir),
            expected: None,
            note: None,
            cwd,
            how,
            runtime: None,
        }
    }
}

/// OMP can write group-writable transcripts. Both enclosing directories must be private.
fn lead_transcripts(state: &Path) -> Result<PathBuf, String> {
    let sessions = state.join("sessions");
    crate::sys::fs::ensure_private_dir(&sessions).map_err(|e| e.to_string())?;
    let dir = sessions.join("lead");
    crate::sys::fs::ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// A new session's folder: `[cataly] cwd`, else Cataly's own owner-only folder in the home folder.
/// A resume uses the verified transcript's folder and does not need the configured one.
fn new_session_folder(set: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(set) = set {
        return std::fs::canonicalize(set).map_err(|e| format!("lead cwd: {}: {e}", set.display()));
    }
    let folder = default_lead_cwd().ok_or("no working directory: set [lead] cwd")?;
    #[cfg(windows)]
    crate::sys::fs::ensure_private_dir(&folder)
        .map_err(|e| format!("lead cwd: {}: {e}", folder.display()))?;
    #[cfg(unix)]
    match std::fs::DirBuilder::new().mode(0o700).create(&folder) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(format!("lead cwd: {}: {e}", folder.display()));
        }
        _ => {}
    }
    std::fs::canonicalize(&folder).map_err(|e| format!("lead cwd: {}: {e}", folder.display()))
}

/// The lease answer for one session ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Lease {
    Free,
    Held,
    Unknown,
    /// Keep the public ownership verdict unknown; the hold reason names the failed check.
    #[serde(rename = "unknown")]
    TimedOut,
}

impl Lease {
    pub(crate) fn from_reply(reply: &crate::omp::usage::Lease, id: &str) -> Self {
        match reply.free(id) {
            Some(true) => Self::Free,
            Some(false) => Self::Held,
            None => Self::Unknown,
        }
    }
}

/// Decides fresh or resume from the resolver's proven binding (HOST req. 81-82, 86-88).
pub(crate) fn plan(
    last: Option<&SessionRow>,
    required: Option<&str>,
    fresh: bool,
    lease: Lease,
) -> Plan {
    if fresh {
        return match required {
            Some(id) => Plan::Refuse(Hold::new(
                Cause::Target,
                format!(
                    "session_id={id} conflicts with --fresh; remove the pin before requesting a different conversation"
                ),
            )),
            None => Plan::Fresh(
                LeadStart::Asked,
                "the owner asked for a fresh conversation with Cataly".into(),
            ),
        };
    }
    let Some(row) = last else {
        return match required {
            Some(id) => Plan::Refuse(Hold::new(
                Cause::NoAnchor,
                format!("required lead session {id} has no proven binding"),
            )),
            None => Plan::Fresh(LeadStart::First, "no earlier Cataly session".into()),
        };
    };
    let (Some(id), Some(file)) = (&row.session_id, &row.session_file) else {
        return Plan::Refuse(Hold::new(
            Cause::NoAnchor,
            "the earlier lead has no proven identity; conversation retained, held for the owner"
                .into(),
        ));
    };
    if required.is_some_and(|required| required != id) {
        return Plan::Refuse(Hold::new(
            Cause::Target,
            format!("required lead identity differs from {id}; held"),
        ));
    }
    if !Path::new(file).is_file() {
        return Plan::Refuse(Hold::new(
            Cause::Transcript,
            format!(
                "the transcript for lead {id} is missing or is not a regular file: {file}; retained, never replaced"
            ),
        ));
    }
    let Some(runtime) = RuntimeKind::from_name(&row.runtime) else {
        return Plan::Refuse(Hold::new(
            Cause::Runtime,
            format!(
                "lead session {id} was started on the runtime '{}', which this Cataly does not run; \
             start a fresh lead with `cataly chat start --fresh`",
                row.runtime
            ),
        ));
    };
    match lease {
        Lease::Free => Plan::Resume {
            handle: row.handle.clone(),
            id: id.clone(),
            file: PathBuf::from(file),
            cwd: PathBuf::from(&row.cwd),
            note: unclean(row),
            runtime,
        },
        Lease::Held => Plan::Refuse(Hold::new(
            Cause::InUse,
            format!("lead session {id} is held by a running OMP; conversation retained"),
        )),
        Lease::Unknown => Plan::Wait(
            (id.clone(), PathBuf::from(file)),
            Hold::new(
                Cause::LeaseUnknown,
                format!("lead session {id} has an unknown lease; conversation retained"),
            ),
        ),
        Lease::TimedOut => Plan::Wait(
            (id.clone(), PathBuf::from(file)),
            Hold::new(
                Cause::LeaseTimeout,
                format!("lead session {id} lease check timed out; conversation retained"),
            ),
        ),
    }
}

/// The lead's start spec: always on this machine, never on a worker.
fn lead_spec(
    handle: String,
    settings: &crate::config::session::LeadSettings,
    cwd: PathBuf,
    target: Target,
    expected_id: Option<String>,
    quota_blocked: Option<String>,
) -> StartSpec {
    StartSpec {
        handle,
        role: Role::Lead,
        cwd,
        model: settings.model.clone(),
        thinking: settings.thinking.clone(),
        target,
        expected_id,
        instructions: settings.instructions.clone(),
        look_only: false,
        worker: None,
        workspace: None,
        quota_blocked,
    }
}

/// Canonical binding path, including OMP's not-yet-created fresh transcript.
fn binding_file(file: &Path, how: LeadStart) -> Result<PathBuf, String> {
    // A fresh transcript may not exist before its first write; a resume must already exist.
    let canonical = if matches!(
        how,
        LeadStart::First | LeadStart::Asked | LeadStart::RolledOver
    ) {
        crate::sys::fs::canonical_file(file)
    } else {
        std::fs::canonicalize(file)
    };
    canonical.map_err(|error| format!("binding transcript: {error}"))
}

/// Watch can coalesce the stale snapshot at turn end with its readback. A yield can leave
/// both sides Working; wake on the opening, not on every identical delivery readback.
fn opens(previous: &Snapshot, snapshot: &Snapshot) -> bool {
    snapshot.takes_input()
        && (!previous.takes_input()
            || ((snapshot.status == Status::Idle
                || snapshot.activity == super::Activity::Awaiting)
                && (previous.status != snapshot.status
                    || previous.activity != snapshot.activity
                    || previous.last_event != snapshot.last_event)))
}

/// The owner's words when Cataly's chat reached OMP's cost cap: what stopped, and how to go on for
/// each place the cap can come from.
fn cost_cap_text(language: crate::config::Language, message: &str) -> String {
    match language {
        crate::config::Language::Korean => format!(
            "Cataly 대화가 OMP 비용 한도에 닿아 OMP가 모델 요청을 더 보내지 않습니다. 한도를 올리기 전까지 \
             Cataly는 메시지에 답할 수 없습니다.\n\
             - 한도가 OMP 설정 session.maxCost라면 거기서 올리거나 지우세요. 다음 요청부터 적용되며 다시 \
             시작할 필요가 없습니다.\n\
             - 한도가 [sessions] extra_flags의 --max-cost라면 고친 뒤 `cataly config reload`, 이어서 \
             `cataly chat stop`과 `cataly chat start`를 하세요.\n\
             대화와 작업은 그대로 있습니다. 모델이 다시 답하거나 대화가 다시 시작된 뒤(잠들었다 깨어날 \
             때와 허브 재시작 포함) 또 닿으면 다시 알려 드립니다.\nOMP: {message}"
        ),
        crate::config::Language::English => format!(
            "Cataly's chat reached OMP's cost cap: OMP sends no more model requests for it. Until the \
             cap is raised, Cataly cannot answer.\n\
             - If the cap is OMP's session.maxCost setting, raise or remove it there: the next request \
             uses it, no restart needed.\n\
             - If it is --max-cost in [sessions] extra_flags, change it, run `cataly config reload`, \
             then `cataly chat stop` and `cataly chat start`.\n\
             The conversation and its work are kept. You hear this again if the cap is reached after the \
             model answered again or the chat started again (a wake from sleep and a hub \
             restart included).\nOMP: {message}"
        ),
    }
}

/// The recovery of a lead row the hub left starting with no session ID. Every start journals its
/// ownership before it spawns, and an unconfirmed journal is never pruned, so no journal proves
/// nothing was spawned: a 0.2.6 row (it wrote none and marked such rows failed) or a crash before
/// the spawn. That row fails like 0.2.6's (the B1 legacy rule); otherwise only a confirmed exit
/// fails it and anything else holds.
async fn interrupted_startup(state: &Path, handle: &str) -> SessionUpdate {
    let (outcome, detail) = if ownership::recorded(state, handle) == Ok(false) {
        (
            "failed",
            "hub stopped during startup; no startup journal, so nothing was spawned".to_string(),
        )
    } else {
        let cleanup = ownership::reconcile_attempt(state, handle, None).await;
        let confirmed = cleanup.as_ref().is_ok_and(|c| c.confirmed());
        (
            if confirmed { "failed" } else { "held" },
            format!("hub stopped during startup; ownership reconciliation: {cleanup:?}"),
        )
    };
    SessionUpdate {
        state: Some(outcome.into()),
        stop: Some(("failed".into(), Some(detail))),
        ..SessionUpdate::default()
    }
}

/// The note for a resume after anything but a clean close; a sleep records how its close went.
fn unclean(row: &SessionRow) -> Option<String> {
    match (
        row.state.as_str(),
        row.stop_how.as_deref(),
        row.stop_detail.as_deref(),
    ) {
        ("stopped", Some("clean"), _) | ("stopped", Some(sleep::ASLEEP), Some("clean")) => None,
        (_, how, _) => Some(format!(
            "resumed after an unclean stop ({})",
            how.unwrap_or("hub stopped")
        )),
    }
}

/// An unconfirmed rollover exit must survive a hub restart. A retry delay is not a hold.
const RESTART_HOLD_KEY: &str = "lead_restart_hold";

#[derive(Default)]
struct Restarts {
    last: Option<Instant>,
    attempts: u32,
    due: Option<(Instant, (String, PathBuf))>,
}

impl Restarts {
    fn plan(&mut self, now: Instant, session: (String, PathBuf)) -> Duration {
        if self
            .last
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_mins(10))
        {
            self.attempts = 0;
        }
        let delay =
            crate::sys::backoff::Backoff::new(Duration::from_secs(1), Duration::from_secs(60))
                .delay_at(self.attempts);
        self.last = Some(now);
        self.attempts = self.attempts.saturating_add(1);
        self.due = Some((now + delay, session));
        delay
    }
}

/// Counts a launch attempt when it ends, whichever way it ended.
struct Launched<'a>(&'a AtomicU64);

impl Drop for Launched<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

struct Wake {
    called: Instant,
    relay: Option<(Instant, Latency)>,
}

/// A queued request keeps its frame time through a later flush. Only a batch that
/// actually wakes the lead is paired with a turn start, once, for its first live frame.
#[derive(Default)]
struct WakeTiming {
    queued: BTreeMap<i64, Wake>,
    pending: Option<(Instant, Latency)>,
    started: Option<Instant>,
}

impl WakeTiming {
    fn sent(&mut self, inbox: Vec<i64>, turn_started: bool, sending: Instant) -> Option<Instant> {
        let mut first = None;
        let mut relay = None;
        for wake in inbox.into_iter().filter_map(|id| self.queued.remove(&id)) {
            first = Some(wake.called.min(first.unwrap_or(wake.called)));
            if let Some(frame) = wake.relay
                && relay.as_ref().is_none_or(|(at, _)| frame.0 < *at)
            {
                relay = Some(frame);
            }
        }
        if turn_started {
            self.pending = relay;
            // OMP can start while the write or its commit is still in progress.
            // A turn from before this flush cannot belong to a waiting request.
            if let Some(started) = self.started.filter(|s| *s >= sending) {
                self.record(started);
            }
        }
        first
    }

    fn record(&mut self, started: Instant) {
        if let Some((at, latency)) = self.pending.take() {
            latency.record(started - at);
        }
    }
}

#[derive(Clone)]
struct PhaseState {
    kind: Phase,
    reason: Option<String>,
    cause: Option<Cause>,
}

/// The standing lead.
pub(crate) struct Lead<R: Runtime> {
    env: Env<R>,
    mailbox: Mailbox,
    current: Mutex<Option<Arc<R::Session>>>,
    status: Mutex<PhaseState>,
    starting: AsyncMutex<()>,
    /// Launch attempts ended, so a start that waited for `starting` sees whether one ran meanwhile.
    launched: AtomicU64,
    startup_cancel: watch::Sender<bool>,
    flushing: AsyncMutex<()>,
    /// Relays share this guard while committing the proof of an early wake.
    /// A tool citing that message waits for those commits, not for its own turn.
    pub(crate) handoffs: tokio::sync::RwLock<()>,
    /// The lead tool and direct relay commands must not spend saved resets concurrently.
    pub(crate) reset_in_progress: AsyncMutex<()>,
    pub(crate) reset_changed: Notify,
    wake: Notify,
    recovered: AtomicBool,
    overlay: OnceLock<PathBuf>,
    restarts: Mutex<Restarts>,
    /// The hub asked the current child to close, so its end is no exit by itself.
    closing: AtomicBool,
    shutting_down: AtomicBool,
    /// Internal `deliver` call to the prompt line written (DESIGN 2.3 wake, hub part).
    pub(crate) wake_latency: Latency,
    timing: Mutex<WakeTiming>,
    /// Prompt line written to the entry found in the session file.
    pub(crate) confirm_latency: Latency,
    /// Every event of the current session, for the relays (answers, typing, questions).
    followers: LazyLock<broadcast::Sender<SessionEvent>>,
    /// How the first start of this hub run went (the message after an update).
    came: OnceLock<LeadStart>,
    /// The session put to sleep: set before its close, cleared by any phase change but sleep.
    asleep: Mutex<Option<Asleep>>,
    /// The lead's last activity: a session event, a delivery, a start or a busy idle check.
    active: Mutex<Instant>,
    /// What the owner is told directly ([`notice`]).
    notices: notice::Notices,
    attempt: Mutex<Attempt>,
    /// The current child's most recent refusal, until a new turn or stop supersedes it.
    filtered: Mutex<Option<Arc<filtered::FilterCut>>>,
}

impl<R: Runtime> Lead<R> {
    pub(crate) fn new(env: Env<R>) -> Arc<Self> {
        let mailbox = Mailbox {
            target: LEAD.into(),
            store: env.store.clone(),
        };
        Arc::new(Self {
            env,
            mailbox,
            current: Mutex::new(None),
            status: Mutex::new(PhaseState {
                kind: Phase::NotStarted,
                reason: None,
                cause: None,
            }),
            starting: AsyncMutex::new(()),
            launched: AtomicU64::new(0),
            startup_cancel: watch::channel(false).0,
            flushing: AsyncMutex::new(()),
            handoffs: tokio::sync::RwLock::new(()),
            reset_in_progress: AsyncMutex::new(()),
            reset_changed: Notify::new(),
            wake: Notify::new(),
            recovered: AtomicBool::new(false),
            overlay: OnceLock::new(),
            restarts: Mutex::new(Restarts::default()),
            closing: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            wake_latency: Latency::default(),
            timing: Mutex::default(),
            confirm_latency: Latency::default(),
            followers: LazyLock::new(|| broadcast::channel(256).0),
            came: OnceLock::new(),
            asleep: Mutex::new(None),
            active: Mutex::new(Instant::now()),
            notices: notice::Notices::default(),
            attempt: Mutex::new(Attempt::default()),
            filtered: Mutex::default(),
        })
    }

    /// Whether owner messages are handed for an answer with the lead's tool (`[lead] answers =
    /// "tool"`, DISC-OUT req. 21a). Each request says so in its own text, so a reload applies from
    /// the next owner message and never changes how a request already handed is answered.
    pub(crate) fn tool_answers(&self) -> bool {
        self.env.config.borrow().tool_answers()
    }

    fn current(&self) -> Option<Arc<R::Session>> {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Why the lead may not be stopped now, if it may not.
    pub(crate) fn busy(&self) -> Option<crate::host::Busy> {
        self.current().and_then(|s| s.snapshot().busy())
    }

    fn phase(&self) -> MutexGuard<'_, PhaseState> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_hold(&self, failure: Hold) {
        self.notices.send(notice::Notice::Held(failure.clone()));
        self.publish(PhaseState {
            kind: Phase::Held,
            reason: Some(failure.reason),
            cause: Some(failure.cause),
        });
    }

    fn set_phase(&self, phase: Phase, reason: Option<String>) {
        if phase == Phase::Live {
            self.notices.send(notice::Notice::Bound);
        }
        self.publish(PhaseState {
            kind: phase,
            reason,
            cause: None,
        });
    }

    fn publish(&self, state: PhaseState) {
        if state.kind != Phase::Starting {
            self.attempt().started_ms = None;
        }
        *self.phase() = state;
        *self.sleep() = None;
    }

    fn attempt(&self) -> MutexGuard<'_, Attempt> {
        self.attempt.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A start is in its recovery: a retry or restart is planned, or the start passed the 15 s
    /// notice. Not final for an update's report.
    pub(crate) fn recovering(&self) -> bool {
        if self.restarts().due.is_some() {
            return true;
        }
        let phase = self.phase();
        phase.kind == Phase::Starting && phase.reason.is_some()
    }

    pub(crate) fn hold_cause(&self) -> Option<Cause> {
        self.phase().cause
    }

    /// Why the lead is not running, while no session runs and the hub recorded a reason.
    pub(crate) fn refusal(&self) -> Option<String> {
        if self.current().is_some_and(|s| s.alive()) {
            return None;
        }
        self.phase().reason.clone()
    }

    fn restarts(&self) -> MutexGuard<'_, Restarts> {
        self.restarts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn emit(&self, emit: Emit) {
        (self.env.events)(emit);
    }

    /// The supervised task: recovery once, the automatic start when admission allows, then the inbox;
    /// it also carries the idle timer that puts the lead to sleep and wakes it for a message.
    pub(crate) async fn run(
        self: Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), String> {
        let mut last_refusal: Option<String> = None;
        let mut probed = self.env.omp.report_changes();
        let mut config = self.env.config.clone();
        if let Some(rx) = self.notices.take() {
            crate::sys::spawn_detached(notice::serve(
                rx,
                notice::Env {
                    store: self.env.store.clone(),
                    config: self.env.config.clone(),
                    events: Arc::clone(&self.env.events),
                },
            ));
        }
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }
            let mut waking = false;
            if self.env.omp.report().is_some() {
                if !self.recovered.swap(true, Ordering::AcqRel) {
                    let _one = self.starting.lock().await;
                    self.recover().await;
                    self.keep_asleep().await;
                }
                if self.restart_wait() == Some(Duration::ZERO) {
                    self.restart().await;
                }
                {
                    let _one = self.starting.lock().await;
                    waking = self.wants_wake().await;
                    if waking || self.wants_autostart() {
                        *self.restarts() = Restarts::default();
                        // Keep both automatic launch paths out of the resident task's frame.
                        match Box::pin(self.launch(false, false, None)).await {
                            Ok(view) => {
                                if waking {
                                    let session = view.session.and_then(|s| s.session_id);
                                    log::info(
                                        "lead woke",
                                        &[("session", &session.unwrap_or_default())],
                                    );
                                }
                                last_refusal = None;
                            }
                            Err(reason) if last_refusal.as_deref() != Some(&reason) => {
                                log::info("lead not started yet", &[("reason", &reason)]);
                                last_refusal = Some(reason);
                            }
                            Err(_) => {}
                        }
                    }
                }
                self.rollover_if_idle().await;
                let _ = self.flush().await;
            }
            self.sleep_if_idle().await;
            // A batch that found the lead between states (a turn just ending) goes when the lead
            // turns idle or takes input again (see `watch`); the confirm tick is only the backstop.
            // A lead that takes no input (fenced, a paused goal) gets no batch, so a waiting wake
            // is not polled for it.
            let ready = self.current().filter(|s| s.alive()).map(|s| s.snapshot());
            let mut tick = if self.mailbox.unconfirmed().await
                || match ready {
                    Some(s) if s.takes_input() => {
                        self.mailbox.waking_for(s.status).await.unwrap_or(false)
                    }
                    _ => false,
                } {
                CONFIRM_TICK
            } else if waking || self.wants_autostart() || self.env.omp.report().is_none() {
                AUTOSTART_TICK.min(SWEEP)
            } else {
                SWEEP
            };
            for wait in [self.restart_wait(), self.sleep_wait()]
                .into_iter()
                .flatten()
            {
                tick = tick.min(wait);
            }
            tokio::select! {
                () = self.wake.notified() => {}
                _ = probed.changed() => {}
                // Setup can add a model without a new probe. A live lead also
                // needs to re-evaluate its sleep policy when the owner reloads it.
                changed = config.changed(), if matches!(self.phase().kind, Phase::NotStarted | Phase::Live) => {
                    if changed.is_err() {
                        return Ok(());
                    }
                }
                () = tokio::time::sleep(tick) => {}
                _ = shutdown.changed() => {}
            }
        }
    }

    /// An automatic start is due: configured, wanted, nothing running, and not held for the owner.
    fn wants_autostart(&self) -> bool {
        let configured = self
            .env
            .config
            .borrow()
            .lead
            .as_ref()
            .is_some_and(|l| l.autostart || self.current().is_some());
        configured && self.phase().kind == Phase::NotStarted
    }

    /// Start-up recovery (HOST req. 85-88): records left starting or live get their lease checked.
    async fn recover(&self) {
        {
            let _one = self.flushing.lock().await;
            self.mailbox.recover_doubted().await;
            // A previous recovery may have committed receipts but not the shorter notice.
            if let Err(error) = self.mailbox.doubt_notice(self.tool_answers(), true).await {
                log::warn("pending inbox notice not refreshed", &[("error", &error)]);
            }
        }
        let rows = match self
            .env
            .store
            .read(crate::store::Reads::open_sessions)
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                log::warn("session recovery skipped", &[("error", &e)]);
                return;
            }
        };
        for row in rows {
            let update = match &row.session_id {
                None => interrupted_startup(&self.env.state_dir, &row.handle).await,
                Some(id) => match self.lease(&row, id).await {
                    Lease::Free => SessionUpdate {
                        state: Some("lost".into()),
                        stop: Some(("lost".into(), Some("the hub stopped while it ran".into()))),
                        ..SessionUpdate::default()
                    },
                    Lease::Held => {
                        self.emit(
                            Emit::new(EventKind::LeadNotStarted, Severity::Warning, true, "lead")
                                .with(
                                    "reason",
                                    format!("session {id} is still held by a running OMP"),
                                ),
                        );
                        SessionUpdate {
                            state: Some("orphan_held".into()),
                            ..SessionUpdate::default()
                        }
                    }
                    Lease::Unknown | Lease::TimedOut => SessionUpdate {
                        state: Some("held".into()),
                        fault: Some("lease unknown at recovery".into()),
                        ..SessionUpdate::default()
                    },
                },
            };
            let update = SessionUpdate {
                handle: row.handle.clone(),
                ..update
            };
            if let Err(e) = self.env.store.host(HostWrite::Session(update)).await {
                log::warn("session recovery not recorded", &[("error", &e)]);
            }
        }
        if let Err(error) = ownership::prune(&self.env.state_dir, &self.env.store).await {
            log::warn("startup receipts retained", &[("error", &error)]);
        }
    }

    async fn lease(&self, row: &SessionRow, id: &str) -> Lease {
        // OMP cannot attest to an ACP conversation. Its local owner is the AGY
        // process recorded against this exact launch, not an OMP session lease.
        if super::agy::is_model(&row.model) {
            return match ownership::reconcile(&self.env.state_dir, &row.handle).await {
                Ok(cleanup) if cleanup.confirmed() => Lease::Free,
                _ => Lease::Unknown,
            };
        }
        let Some(path) = self.env.omp.path() else {
            return Lease::Unknown;
        };
        let lease = match crate::omp::usage::lease_once(&path, &[id]).await {
            Ok(Some(lease)) => Lease::from_reply(&lease, id),
            Ok(None) => {
                log::warn("lease check timed out", &[("session", &id)]);
                Lease::TimedOut
            }
            Err(e) => {
                log::warn("lease check failed", &[("error", &e)]);
                Lease::Unknown
            }
        };
        self.attempt().lease = Some(LeaseSeen {
            session_id: id.to_string(),
            lease,
            at_ms: now_ms(),
        });
        lease
    }

    fn executable(&self, config: &Config) -> Result<PathBuf, String> {
        if config
            .lead
            .as_ref()
            .is_some_and(|s| super::agy::is_model(&s.model))
        {
            super::agy::program()
        } else {
            let omp = self.env.omp.session_path(&config.omp.path)?;
            (self.env.bridge_link)()?;
            Ok(omp)
        }
    }

    /// Why a start must wait now, if it must (HOST req. 89; DESIGN 3.4): the session cap is the
    /// one limit, as for lanes.
    fn admission(&self, config: &Config) -> Result<PathBuf, String> {
        let exe = self.executable(config)?;
        let live = usize::from(self.current().is_some_and(|s| s.alive()));
        if live >= usize::try_from(config.sessions.cap).unwrap_or(usize::MAX) {
            return Err(format!(
                "the session cap of {} is reached",
                config.sessions.cap
            ));
        }
        Ok(exe)
    }

    /// Starts the lead (COORD req. 2): refused when a lead runs; resume or fresh by [`plan`]. Earlier
    /// automatic restarts no longer count.
    pub(crate) async fn start(self: &Arc<Self>, fresh: bool) -> Result<View, String> {
        let launched = self.launched.load(Ordering::Acquire);
        let _one = if let Ok(lock) = self.starting.try_lock() {
            lock
        } else {
            // Only a different, explicit target supersedes an owned startup. A second
            // same-target request must not turn the first fresh attempt into a held failure.
            if fresh {
                self.startup_cancel.send_replace(true);
            }
            let lock = self.starting.lock().await;
            // A start that ran meanwhile answers this one; a stop or the supervisor's own check
            // held the lock without starting anything, and this start goes ahead.
            if !fresh && self.launched.load(Ordering::Acquire) != launched {
                return Err(self
                    .refusal()
                    .unwrap_or_else(|| "Cataly is already running".into()));
            }
            lock
        };
        self.start_locked(fresh).await
    }

    /// The owner start path, with `starting` held through the new binding.
    async fn start_locked(self: &Arc<Self>, fresh: bool) -> Result<View, String> {
        self.startup_cancel.send_replace(true);
        if self.current().is_some_and(|session| session.alive()) {
            return Err("Cataly is already running".into());
        }
        self.recover().await;
        // A start the hub cannot attempt now (OMP not probed yet, the session cap) is refused
        // before anything is recorded: it is no failed start, so nothing is held for it.
        self.admission(&Arc::clone(&self.env.config.borrow()))?;
        if fresh
            && self
                .env
                .config
                .borrow()
                .lead
                .as_ref()
                .is_some_and(|settings| settings.session_id.is_some())
        {
            return Err("a pinned session_id conflicts with --fresh".into());
        }
        let pin = self
            .env
            .config
            .borrow()
            .lead
            .as_ref()
            .and_then(|lead| lead.session_id.clone());
        // An owner retry can repeat the first fresh start only when no identity ever bound.
        // Automatic recovery never takes this path, and a missing pinned identity stays held.
        let fresh = fresh || (pin.is_none() && !self.resolve(None).await?.ever_bound);
        self.env
            .store
            .host(HostWrite::LeadIntent(if fresh {
                crate::store::host::anchor::Intent::Fresh
            } else {
                crate::store::host::anchor::Intent::Resume
            }))
            .await
            .map_err(|e| e.to_string())?;
        *self.restarts() = Restarts::default();
        self.recovery().end("bound", None).await?;
        self.keep_restart_hold("").await?;
        // Keep the startup state machine out of the common control request's future.
        Box::pin(self.launch(fresh, true, None)).await
    }

    /// If the last process hasn't finished exiting, retry only the scheduled conversation.
    async fn admit_launch(
        &self,
        config: &Config,
        again: Option<(&str, &Path)>,
    ) -> Result<PathBuf, String> {
        self.finish_retirement()
            .await
            .and_then(|()| self.admission(config))
            .inspect_err(|why| {
                if let Some((id, file)) = again {
                    self.defer_resume((id.into(), file.into()), why);
                }
            })
    }

    /// Under the start lock; `again` is the session an already scheduled restart resumes. `owner`
    /// is the owner's own `chat start`, which confirms an ambiguous anchor (see [`Self::target`]).
    async fn launch(
        self: &Arc<Self>,
        fresh: bool,
        owner: bool,
        again: Option<(&str, &Path)>,
    ) -> Result<View, String> {
        let _ended = Launched(&self.launched);
        self.startup_cancel.send_replace(false);
        if self.shutting_down.load(Ordering::Acquire) {
            return Err("the hub is stopping".into());
        }
        if self.current().is_some_and(|s| s.alive()) {
            return Err("a lead is already running".into());
        }
        let config = Arc::clone(&self.env.config.borrow());
        let Some(settings) = config.lead.clone() else {
            return Err("no [lead] section in the config".into());
        };
        let exe = self.admit_launch(&config, again).await?;
        let Chosen {
            target,
            expected,
            note,
            cwd,
            how,
            runtime,
        } = self.target(&settings, fresh, owner, again).await?;
        if !super::agy::is_model(&settings.model) {
            self.overlay(&config)?;
        }
        if let Some(id) = &expected {
            self.recovery()
                .admit(id, self.startup_cancel.subscribe())
                .await
                .inspect_err(|failure| self.set_hold(failure.clone()))?;
        }
        let kind = runtime.unwrap_or(config.sessions.runtime);
        if kind != config.sessions.runtime {
            log::info(
                "the lead resumes on the runtime it was started with",
                &[
                    ("runtime", &kind.name()),
                    ("configured", &config.sessions.runtime.name()),
                ],
            );
        }
        let quota = self.kept_quota().await?;
        let handle = super::random_hex(8);
        let runtime = (self.env.make)(&config, &exe, kind);
        let spec = lead_spec(handle.clone(), &settings, cwd, target, expected, quota);
        self.env
            .store
            .host(HostWrite::Record(Self::starting_row(&spec, runtime.kind())))
            .await
            .map_err(|e| e.to_string())?;
        self.set_phase(Phase::Starting, None);
        self.attempt().started_ms = Some(now_ms());
        let retry = match (&spec.target, &spec.expected_id) {
            (Target::Resume(file), Some(id)) => Some((id.clone(), file.clone())),
            _ => None,
        };
        let result = if self.shutting_down.load(Ordering::Acquire) {
            Err(StartError::Refused("the hub is stopping".into()))
        } else {
            super::note_process_start(&self.env.store, &spec.target).await;
            let existing = spec.expected_id.clone();
            let attempt = spec.handle.clone();
            super::startup::with_notice(
                runtime.start_supervised(spec, self.startup_cancel.subscribe()),
                async {
                    let reason = if existing.is_some() {
                        "still starting existing session; conversation and queued input retained"
                    } else {
                        "still starting the requested fresh session; queued input retained"
                    };
                    self.set_phase(Phase::Starting, Some(reason.into()));
                    self.emit(
                        Emit::new(EventKind::LeadNotStarted, Severity::Warning, true, "lead")
                            .with("reason", reason),
                    );
                    let pending = Arc::new(());
                    self.notices.send(notice::Notice::Slow {
                        handle: attempt,
                        session: existing,
                        pending: Arc::downgrade(&pending),
                    });
                    pending
                },
            )
            .await
        };
        match result {
            Ok((session, started)) => {
                self.bound(handle, session, &started, how, note).await?;
                Ok(self.view().await)
            }
            Err(e) => Err(self.not_started(handle, &e, retry).await),
        }
    }

    fn starting_row(spec: &StartSpec, runtime: &str) -> SessionRow {
        let now = now_ms();
        SessionRow {
            handle: spec.handle.clone(),
            role: "lead".into(),
            runtime: runtime.into(),
            cwd: spec.cwd.display().to_string(),
            name: "lead".into(),
            model: spec.model.clone(),
            thinking: spec.thinking.clone(),
            mode: match spec.target {
                Target::Fresh(_) => "fresh",
                Target::Resume(_) => "resume",
            }
            .into(),
            expected_id: spec.expected_id.clone(),
            expected_file: match &spec.target {
                Target::Resume(file) => Some(file.display().to_string()),
                Target::Fresh(_) => None,
            },
            state: "starting".into(),
            session_id: None,
            session_file: None,
            pid: None,
            started_ms: now,
            updated_ms: now,
            stop_how: None,
            stop_detail: None,
            stop_ms: None,
            fault: None,
        }
    }

    /// Only the owner can re-verify an ambiguous anchor. A scheduled retry cannot change targets.
    fn resume_source(
        &self,
        selected: crate::store::host::anchor::Selection,
        fresh: bool,
        owner: bool,
        again: Option<(&str, &Path)>,
    ) -> Result<Option<SessionRow>, Hold> {
        if !fresh
            && let Some(failure) = selected.hold
            && !(owner && crate::store::host::anchor::ambiguous(&failure.reason))
        {
            return Err(failure);
        }
        if !fresh && selected.intent != "resume" {
            return Err(Hold::new(Cause::Fresh, "a fresh lead attempt did not bind; the old conversation is retained and held. Choose `cataly chat start --fresh` to retry fresh or `cataly chat start` to resume old".into()));
        }
        if !fresh && selected.ever_started && selected.row.is_none() {
            let reason = self.refusal().unwrap_or_else(|| {
                "no proven lead anchor; held, never automatically replaced".into()
            });
            return Err(Hold::new(Cause::NoAnchor, reason));
        }
        let last = selected.row;
        if let Some((id, file)) = again
            && !last.as_ref().is_some_and(|row| {
                row.session_id.as_deref() == Some(id)
                    && row.session_file.as_deref().map(Path::new) == Some(file)
            })
        {
            return Err(Hold::new(
                Cause::Target,
                "lead anchor changed during recovery; held".into(),
            ));
        }
        Ok(last)
    }

    async fn target(
        &self,
        settings: &crate::config::session::LeadSettings,
        fresh: bool,
        owner: bool,
        again: Option<(&str, &Path)>,
    ) -> Result<Chosen, String> {
        let selected = self.resolve(settings.session_id.clone()).await?;
        let last = self
            .resume_source(selected, fresh, owner, again)
            .inspect_err(|failure| self.set_hold(failure.clone()))?;
        let lease = if let Some(row) = &last
            && let Some(id) = row.session_id.as_deref()
        {
            self.lease(row, id).await
        } else {
            Lease::Unknown
        };
        let dir = lead_transcripts(&self.env.state_dir)?;
        match plan(last.as_ref(), settings.session_id.as_deref(), fresh, lease) {
            Plan::Wait(session, failure) if !owner => {
                self.defer_resume(session, &failure.reason);
                Err(failure.reason)
            }
            Plan::Refuse(failure) | Plan::Wait(_, failure) => {
                let reason = failure.reason.clone();
                self.set_hold(failure);
                self.emit(
                    Emit::new(EventKind::LeadNotStarted, Severity::Warning, true, "lead")
                        .with("reason", &reason),
                );
                Err(reason)
            }
            Plan::Fresh(how, reason) => {
                log::info("lead starts fresh", &[("reason", &reason)]);
                Ok(Chosen::fresh(
                    dir,
                    new_session_folder(settings.cwd.as_deref())?,
                    how,
                ))
            }
            Plan::Resume {
                handle,
                id,
                file,
                cwd,
                note,
                runtime,
            } => {
                let folder = Folder::Recorded(cwd);
                let verified = if settings.session_id.is_some() {
                    transcript::verify_exact(file.clone(), dir.clone(), id.clone(), folder)
                        .await
                        .map(transcript::LeadTranscript::Resume)
                } else {
                    transcript::inspect_lead(file.clone(), dir.clone(), id.clone(), folder).await
                };
                let error = match verified {
                    Ok(transcript::LeadTranscript::Resume(saved)) => {
                        return Ok(Chosen {
                            target: Target::Resume(file),
                            expected: Some(id),
                            note,
                            cwd: saved.cwd,
                            how: LeadStart::Resumed,
                            runtime: Some(runtime),
                        });
                    }
                    Ok(transcript::LeadTranscript::Retire { cwd }) => {
                        self.save_handoff(&handle, &id, &file).await?;
                        let mut next = Chosen::fresh(dir, cwd, LeadStart::RolledOver);
                        next.runtime = Some(runtime);
                        return Ok(next);
                    }
                    Err(e) => e,
                };
                let cause = if matches!(error, transcript::TranscriptError::TooLarge) {
                    Cause::TranscriptSize
                } else {
                    Cause::Transcript
                };
                let reason = format!(
                    "the transcript of lead session {id} did not verify for an exact resume: {error}; conversation retained"
                );
                self.set_hold(Hold::new(cause, reason.clone()));
                Err(reason)
            }
        }
    }

    fn binding(
        handle: String,
        started: &super::Started,
        how: LeadStart,
    ) -> Result<SessionUpdate, String> {
        let canonical = binding_file(Path::new(&started.file), how)?;
        Ok(SessionUpdate {
            handle,
            state: Some("live".into()),
            session_id: Some(started.session_id.clone()),
            session_file: Some(canonical.display().to_string()),
            pid: started.pid.map(i64::from),
            fault: started.held.clone(),
            stop: None,
        })
    }

    /// A start bound its identity: record it, follow its events, leave the resume note.
    async fn bound(
        self: &Arc<Self>,
        handle: String,
        session: Arc<R::Session>,
        started: &super::Started,
        how: LeadStart,
        note: Option<String>,
    ) -> Result<(), String> {
        let events = match session.binding_events() {
            Ok(events) => events,
            Err(error) => return Err(self.not_started(handle, &error, None).await),
        };
        let committed = async {
            let update = Self::binding(handle.clone(), started, how)?;
            self.env
                .store
                .host(if started.held.is_some() {
                    HostWrite::Session(update)
                } else {
                    HostWrite::BindLead(update)
                })
                .await
                .map_err(|e| e.to_string())
        }
        .await;
        if let Err(error) = committed {
            let stopped = session.close(true).await;
            self.update(SessionUpdate {
                handle: handle.clone(),
                state: Some(
                    if stopped.as_ref().is_ok_and(|stop| stop.cleanup.confirmed()) {
                        "failed"
                    } else {
                        "held"
                    }
                    .into(),
                ),
                stop: Some(("failed".into(), Some(error.clone()))),
                ..SessionUpdate::default()
            })
            .await;
            let reason =
                format!("binding could not be committed: {error}; input held; cleanup {stopped:?}");
            let hold = Hold::new(Cause::Binding, reason.clone());
            if let Err(failure) = self.recovery().record_hold(&hold).await {
                log::warn("binding hold not persisted", &[("error", &failure)]);
            }
            self.set_hold(hold);
            return Err(reason);
        }
        self.fenced_startup_recorded(started.held.as_deref()).await;
        self.install(handle, &session, started, how, events);
        if let Some(note) = note {
            let _ = self
                .mailbox
                .admit(&Message {
                    sender: HUB_SENDER.into(),
                    text: format!("[resume note] {note}. Check the last turns before going on."),
                    urgent: false,
                    owner: false,
                    identity: Some(format!("resume-note:{}", started.session_id)),
                    request_id: None,
                })
                .await;
        }
        self.wake.notify_one();
        Ok(())
    }

    /// Publish only a committed binding, with its event subscription already attached.
    fn install(
        self: &Arc<Self>,
        handle: String,
        session: &Arc<R::Session>,
        started: &super::Started,
        how: LeadStart,
        events: broadcast::Receiver<(u64, SessionEvent)>,
    ) {
        let _ = self.came.set(how);
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(session));
        self.closing.store(false, Ordering::Release);
        self.set_phase(Phase::Live, started.held.clone());
        self.touch();
        let identity = (started.session_id.clone(), PathBuf::from(&started.file));
        crate::sys::spawn_detached(Arc::clone(self).watch(
            handle,
            identity,
            events,
            session.states(),
        ));
        self.emit(
            Emit::new(EventKind::LeadStarted, Severity::Info, false, "lead")
                .with("session", &started.session_id)
                .with("model", started.model.as_deref().unwrap_or("unknown"))
                .with(
                    "how",
                    if how == LeadStart::Resumed {
                        "resumed"
                    } else {
                        "fresh"
                    },
                ),
        );
        self.tell_model(started.held.as_deref(), session);
    }

    /// What the owner hears about the model at a bind. A held (terminal) session: an unverified
    /// model is told once, not on every start (HOST req. 27), any other hold as a fence. A headless
    /// lead keeps working on the model OMP runs: its check is told, never held on (O11).
    fn tell_model(&self, held: Option<&str>, session: &R::Session) {
        match held {
            Some(reason) if super::model::unverified(reason) => {
                self.notices.send(notice::Notice::Unverified {
                    reason: reason.to_owned(),
                    held: true,
                });
            }
            Some(reason) => self.emit(
                Emit::new(EventKind::SessionFenced, Severity::Warning, true, "lead")
                    .with("role", "lead")
                    .with("reason", reason),
            ),
            None => match session.model_check() {
                Some(reason) if super::model::unverified(&reason) => {
                    self.notices.send(notice::Notice::Unverified {
                        reason,
                        held: false,
                    });
                }
                Some(_) => {
                    let snapshot = session.snapshot();
                    self.emit(
                        Emit::new(EventKind::ModelUnexpected, Severity::Warning, true, "lead")
                            .with("role", "lead")
                            .with("model", snapshot.model.as_deref().unwrap_or("unknown"))
                            .with("requested", &snapshot.requested_model),
                    );
                }
                None => {}
            },
        }
    }

    /// A start that did not bind: the record says why, and the owner hears it unless the start was
    /// an automatic restart (its retry or hold reports instead).
    async fn not_started(
        &self,
        handle: String,
        e: &StartError,
        resume: Option<(String, PathBuf)>,
    ) -> String {
        let detail = e.to_string();
        let cause = Cause::startup(e);
        self.attempt().failed = Some(match e {
            StartError::Startup {
                stage,
                outcome,
                cleanup,
                detail,
            } => Failed {
                at_ms: now_ms(),
                stage: Some(*stage),
                outcome: Some(*outcome),
                cleanup: Some(*cleanup),
                detail: detail.clone(),
                cause,
            },
            StartError::Refused(why) => Failed {
                at_ms: now_ms(),
                stage: None,
                outcome: None,
                cleanup: None,
                detail: why.clone(),
                cause,
            },
        });
        self.update(SessionUpdate {
            handle,
            state: Some(
                if matches!(
                    e,
                    StartError::Startup {
                        cleanup: super::startup::Cleanup::Unknown,
                        ..
                    }
                ) {
                    "held"
                } else {
                    "failed"
                }
                .into(),
            ),
            stop: Some(("failed".into(), Some(detail.clone()))),
            ..SessionUpdate::default()
        })
        .await;
        if let Some(session) = resume
            && e.retryable()
            && !self.shutting_down.load(Ordering::Acquire)
        {
            self.startup_retry(session, e).await;
            return detail;
        }
        let hold = Hold::new(cause, detail.clone());
        if !e.retryable()
            && !self.shutting_down.load(Ordering::Acquire)
            && let Err(error) = self.recovery().record_hold(&hold).await
        {
            log::warn("recovery hold not persisted", &[("error", &error)]);
        }
        self.set_hold(hold);
        self.emit(
            Emit::new(EventKind::LeadNotStarted, Severity::Warning, true, "lead")
                .with("reason", &detail),
        );
        detail
    }

    async fn resolve(
        &self,
        pin: Option<String>,
    ) -> Result<crate::store::host::anchor::Selection, String> {
        let (mut selected, restart_hold) = self
            .env
            .store
            .read(move |r| Ok((r.lead_target(pin.as_deref())?, r.meta(RESTART_HOLD_KEY)?)))
            .await
            .map_err(|e| e.to_string())?;
        // Older releases shared this key between the exit counter and unresolved ownership.
        // Only the retired counter can be ignored; the binding and lease checks still apply.
        if let Some(reason) = restart_hold.filter(|reason| {
            !reason.is_empty()
                && !reason.ends_with(
                    "; more than 5 restarts within 10 minutes, held until `cataly chat start`",
                )
        }) {
            selected.hold = Some(Hold::stored(reason));
            return Ok(selected);
        }
        if selected.provenance.as_deref()
            == Some("two exact get_state identities and accepted model")
            && let Some(row) = &selected.row
            && row.runtime == "headless"
        {
            match ownership::reconcile_attempt(&self.env.state_dir, &row.handle, None).await {
                Ok(cleanup) if cleanup.confirmed() => {}
                evidence => {
                    selected.hold = Some(Hold::new(
                        Cause::Ownership,
                        format!(
                            "lead process ownership is not proven terminated: {evidence:?}; conversation retained"
                        ),
                    ));
                }
            }
        }
        Ok(selected)
    }

    fn recovery(&self) -> super::startup::Recovery<'_> {
        super::startup::Recovery {
            store: &self.env.store,
            target: LEAD,
        }
    }

    /// A fenced session is recorded unbound, but its startup succeeded: the episode ends, so a
    /// later exit gets a fresh retry window. A bound one ended it with the binding.
    async fn fenced_startup_recorded(&self, held: Option<&str>) {
        let Some(reason) = held else {
            return;
        };
        let detail = format!("startup session recorded, fenced: {reason}");
        if let Err(failure) = self.recovery().end("bound", Some(detail)).await {
            log::warn("fenced startup episode not ended", &[("error", &failure)]);
        }
    }

    async fn startup_retry(&self, session: (String, PathBuf), error: &StartError) {
        let retry = self.recovery().retry(error).await;
        let reason = match retry {
            Ok(Some(delay)) => {
                self.restarts().due = Some((Instant::now() + delay, session));
                self.set_phase(
                    Phase::Stopped,
                    Some(format!("{error}; restarting in {} s", delay.as_secs())),
                );
                self.wake.notify_one();
                return;
            }
            Ok(None) => format!("{error}; conversation retained, held"),
            Err(error) => format!("recovery accounting failed: {error}; held"),
        };
        self.set_hold(Hold::new(Cause::Other, reason.clone()));
        self.emit(
            Emit::new(EventKind::LeadNotStarted, Severity::Warning, true, "lead")
                .with("reason", reason),
        );
    }

    /// How long until the planned automatic restart; zero when it is due.
    fn restart_wait(&self) -> Option<Duration> {
        self.restarts()
            .due
            .as_ref()
            .map(|(at, _)| at.saturating_duration_since(Instant::now()))
    }

    /// The automatic restart (DESIGN 2.2): the same session when its lease is free (HOST req. 86-88).
    async fn restart(self: &Arc<Self>) {
        let _one = self.starting.lock().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if self.current().is_some_and(|s| s.alive()) {
            // The owner started the lead meanwhile.
            self.restarts().due = None;
            return;
        }
        let (id, file) = {
            let mut restarts = self.restarts();
            match restarts.due.take() {
                Some((at, session)) if at <= Instant::now() => {
                    self.set_phase(Phase::Starting, None);
                    session
                }
                due => {
                    restarts.due = due;
                    return;
                }
            }
        };
        // `target` verifies this binding before checking its lease under the same lock.
        match Box::pin(self.launch(false, false, Some((&id, &file)))).await {
            Ok(_) => log::info("lead restarted", &[("session", &id)]),
            Err(reason) => {
                log::warn("lead restart failed", &[("reason", &reason)]);
                if self.phase().kind == Phase::Starting {
                    self.set_hold(Hold::new(Cause::Admission, reason));
                }
            }
        }
    }

    /// Persist the unresolved rollover; only `start` writes an empty value.
    async fn keep_restart_hold(&self, reason: &str) -> Result<(), String> {
        self.env
            .store
            .lead(crate::store::lead::LeadWrite::Meta {
                key: RESTART_HOLD_KEY.into(),
                value: reason.into(),
            })
            .await
            .map(|_| ())
            .map_err(|e| format!("Cataly restart hold: {e}"))
    }

    /// Retry the same binding through `target`, including a new ownership and lease check.
    fn defer_resume(&self, session: (String, PathBuf), why: &str) -> Duration {
        let delay = self.restarts().plan(Instant::now(), session);
        self.set_phase(
            Phase::Stopped,
            Some(format!("{why}; restarting in {} s", delay.as_secs())),
        );
        self.wake.notify_one();
        delay
    }

    /// Writes the lead's overlays once per hub run with the configured eval and memory settings.
    fn overlay(&self, config: &Config) -> Result<PathBuf, String> {
        if let Some(path) = self.overlay.get() {
            return Ok(path.clone());
        }
        let worker_memory_db = config
            .lead
            .as_ref()
            .filter(|lead| lead.worker_memory)
            .map(|_| crate::omp::launch::prepare_worker_memory_db(&self.env.state_dir))
            .transpose()?;
        let path = crate::omp::launch::write_overlay(
            &self.env.state_dir,
            config.omp.retry.as_ref(),
            crate::omp::tools::Role::Lead,
            config.lead.as_ref().map_or_default(|l| l.eval),
            config.sessions.memory_backend,
            worker_memory_db.as_deref(),
        )
        .map_err(|e| e.to_string())?;
        Ok(self.overlay.get_or_init(|| path).clone())
    }

    async fn update(&self, update: SessionUpdate) {
        if let Err(e) = self.env.store.host(HostWrite::Session(update)).await {
            log::warn("session record not updated", &[("error", &e)]);
        }
    }

    /// Keeps the lead's quota block, or its end (`None`), for the lead's next process: a sleep, a
    /// restart or a new hub run starts it blocked until a turn completes (OPC-58).
    async fn keep_quota(&self, message: Option<&str>) {
        let value = match message {
            Some("") => "usage limit reached",
            Some(message) => message,
            None => "",
        };
        let write = LeadWrite::Meta {
            key: QUOTA_KEY.into(),
            value: value.into(),
        };
        if let Err(e) = self.env.store.lead(write).await {
            log::warn("lead quota block not recorded", &[("error", &e)]);
        }
    }

    /// The quota block an earlier process left: the next session starts with it, until a turn
    /// completes.
    async fn kept_quota(&self) -> Result<Option<String>, String> {
        let kept = self.env.store.read(|r| r.meta(QUOTA_KEY)).await;
        kept.map(|q| q.filter(|message| !message.is_empty()))
            .map_err(|e| format!("Cataly quota block: {e}"))
    }

    /// A turn ended with the quota exhausted: the block is kept, the owner is alerted and the lead
    /// told once (OPC-58, OPC-64).
    async fn quota_blocked(&self, handle: &str, message: &str) {
        self.keep_quota(Some(message)).await;
        self.emit(
            Emit::new(EventKind::QuotaBlocked, Severity::Warning, true, "lead")
                .with("role", "lead")
                .with("message", message),
        );
        let _ = self
            .mailbox
            .admit(&Message {
                sender: HUB_SENDER.into(),
                text: format!(
                    "[quota exhausted] {message}. Do not switch models to bypass the limit. \
                     Stop, save progress and report; only owner requests reach you until it clears."
                ),
                urgent: false,
                owner: false,
                identity: Some(format!("{QUOTA_PREFIX}{handle}:{}", now_ms() / 3_600_000)),
                request_id: None,
            })
            .await;
    }

    /// OMP refused a request at the cost cap: every later one is refused too until the cap is
    /// raised, so Cataly cannot answer and the owner is told directly. The session tells it once
    /// until a request is answered again or the session starts again.
    fn cost_capped(&self, message: &str) {
        let language = self.env.config.borrow().hub.language;
        self.emit(
            Emit::new(EventKind::CostCapped, Severity::Warning, true, "lead")
                .with("notice", cost_cap_text(language, message))
                .with("role", "lead")
                .with("message", message)
                .for_owner(),
        );
    }

    /// Follows one session's events: hub events, inbox wakes, the stop record and the restart.
    async fn watch(
        self: Arc<Self>,
        handle: String,
        identity: (String, PathBuf),
        mut events: broadcast::Receiver<(u64, SessionEvent)>,
        mut states: watch::Receiver<Arc<Snapshot>>,
    ) {
        let mut states_open = true;
        let mut previous = Arc::clone(&states.borrow());
        // Whether a kept quota block is in force: one this session started with, or its own.
        let mut quota = states.borrow().quota_blocked.is_some();
        let mut rechecks = inbox::Rechecks::default();
        loop {
            let received = tokio::select! {
                received = events.recv() => received,
                changed = states.changed(), if states_open => {
                    // Snapshots change only on events and readbacks, so this never polls.
                    if changed.is_err() {
                        states_open = false;
                        continue;
                    }
                    let current = Arc::clone(&states.borrow_and_update());
                    if opens(&previous, &current) {
                        self.wake.notify_one();
                    }
                    previous = current;
                    continue;
                }
                // The batch a user-message event announced, checked again shortly after it.
                () = rechecks.due() => {
                    self.wake.notify_one();
                    continue;
                }
            };
            let (sequence, event) = match received {
                Ok(item) => item,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.withdraw_filter(&handle);
                    self.wake.notify_one();
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return,
            };
            self.follow_filter(&handle, &identity.0, sequence, &event);
            self.forward(&event);
            rechecks.follow(&event);
            match event {
                SessionEvent::Settled { status, .. } => {
                    // A completed turn ends the block in the session, so in the store too.
                    if quota && status == "completed" {
                        quota = false;
                        self.keep_quota(None).await;
                    }
                    self.wake.notify_one();
                }
                SessionEvent::TurnEnded { .. }
                | SessionEvent::Quiet
                | SessionEvent::LinkRestored
                | SessionEvent::Message { .. } => self.wake.notify_one(),
                event @ (SessionEvent::Fallback { .. }
                | SessionEvent::FallbackRecovered { .. }
                | SessionEvent::ModelUnexpected { .. }) => self.model_event(event),
                SessionEvent::SpendOffer => self.emit(spend_offer(Role::Lead, "lead")),
                SessionEvent::QuotaBlocked { message } => {
                    quota = true;
                    self.quota_blocked(&handle, &message).await;
                }
                SessionEvent::Fault { reason } => {
                    self.update(SessionUpdate {
                        handle: handle.clone(),
                        fault: Some(reason.clone()),
                        ..SessionUpdate::default()
                    })
                    .await;
                    self.emit(
                        Emit::new(EventKind::SessionFenced, Severity::Warning, true, "lead")
                            .with("role", "lead")
                            .with("reason", reason),
                    );
                }
                SessionEvent::Stopped { record } => {
                    self.ended(&handle, identity, &record).await;
                    self.wake.notify_one();
                    return;
                }
                SessionEvent::TurnStarted
                | SessionEvent::DialogOpened { .. }
                | SessionEvent::DialogClosed { .. }
                | SessionEvent::ModelChanged { .. }
                | SessionEvent::LinkLost
                | SessionEvent::CostWarning { .. }
                // The relay settles the owner's requests from the transcript.
                | SessionEvent::TurnFailed { .. }
                | SessionEvent::InterruptUnconfirmed => {}
                SessionEvent::CostCapped { message } => self.cost_capped(&message),
            }
        }
    }

    /// The owner's events for the session's model: a fallback and why, until when it lasts, the
    /// return to the requested model, or a model nobody asked for.
    fn model_event(&self, event: SessionEvent) {
        match event {
            SessionEvent::Fallback {
                from,
                to,
                reason,
                limit,
            } => self.emit(
                Emit::new(EventKind::ModelFallback, Severity::Info, false, "lead")
                    .with("role", "lead")
                    .with("from", from)
                    .with("to", to)
                    .with("reason", reason)
                    .with(
                        "until",
                        if limit {
                            "until OMP returns under your retry settings"
                        } else {
                            "until its next turn"
                        },
                    ),
            ),
            SessionEvent::FallbackRecovered { model } => self.emit(
                Emit::new(EventKind::ModelRestored, Severity::Info, false, "lead")
                    .with("role", "lead")
                    .with("model", model),
            ),
            SessionEvent::ModelUnexpected { model, requested } => self.emit(
                Emit::new(EventKind::ModelUnexpected, Severity::Warning, true, "lead")
                    .with("role", "lead")
                    .with("model", model)
                    .with("requested", requested),
            ),
            _ => {}
        }
    }

    /// The watched session ended: its record and phase, and a restart when its OMP exited by itself.
    /// A deliberate close records its own stop. Its late event must not replace the hold of
    /// a failed fresh start, even when the previous child is still the last known session.
    async fn ended(&self, handle: &str, identity: (String, PathBuf), record: &super::StopRecord) {
        let _one = self.starting.lock().await;
        if self.closing.load(Ordering::Acquire)
            || self.current().is_none_or(|s| s.snapshot().handle != handle)
        {
            return;
        }
        self.record_stop(handle.to_string(), record).await;
        self.set_phase(Phase::Stopped, Some(format!("stopped: {}", record.how)));
        if record.how == "exited" {
            if !record.cleanup.confirmed() {
                let reason = "lead exit ownership is unknown; conversation retained, automatic recovery held";
                self.set_hold(Hold::new(Cause::Ownership, reason.into()));
                self.emit(
                    Emit::new(EventKind::LeadNotStarted, Severity::Warning, true, "lead")
                        .with("reason", reason),
                );
                return;
            }
            let exit = record.detail.as_deref().unwrap_or("no exit status");
            let delay = self.defer_resume(identity, &format!("its OMP exited by itself ({exit})"));
            self.emit(
                Emit::new(EventKind::SessionStopped, Severity::Warning, false, "lead")
                    .with("role", "lead")
                    .with("how", "exited")
                    .with(
                        "detail",
                        format!("{exit}; restarting in {} s", delay.as_secs()),
                    ),
            );
        }
    }

    /// A relay recovered the doubt after the lead's flush. Serialize with that flush so
    /// all producers share one aggregate and one alarm decision.
    pub(crate) async fn notify_relay_doubt(&self) -> Result<(), String> {
        let _one = self.flushing.lock().await;
        let told = self.mailbox.notify_in_doubt(self.tool_answers()).await?;
        if told != inbox::Told::Covered {
            self.nudge();
        }
        Ok(())
    }

    /// Resolves written batches and sends what may go (one flush at a time).
    async fn flush(&self) -> Result<(), String> {
        let _one = self.flushing.lock().await;
        let session = self.current();
        let sending = Instant::now();
        let notes = self
            .mailbox
            .flush_with(session.as_deref(), self.limits())
            .await
            .map_err(|e| e.to_string())?;
        self.report(notes, sending).await;
        Ok(())
    }

    /// Records what a flush or a delivery found.
    async fn report(&self, notes: Vec<Note>, sending: Instant) {
        for note in notes {
            match note {
                Note::Sent {
                    written,
                    turn_started,
                    inbox,
                } => {
                    let first = self
                        .timing
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .sent(inbox, turn_started, sending);
                    if let (Some(called), Some(written)) = (first, written) {
                        self.wake_latency
                            .record(written.saturating_duration_since(called));
                    }
                }
                Note::Confirmed { after_ms } => {
                    self.confirm_latency
                        .record(Duration::from_millis(u64::try_from(after_ms).unwrap_or(0)));
                }
                Note::InDoubt {
                    delivery,
                    rows,
                    reason,
                    notify,
                } => {
                    log::warn(
                        "delivery in doubt",
                        &[("delivery", &delivery), ("reason", &reason)],
                    );
                    // The lead's one notice of what is in doubt, then the event: every delivery in
                    // doubt is recorded, and it alarms the owner only when it raised the lead's
                    // alarm, on the notice's cadence. A notice not stored alarms him at once.
                    let alarm = if notify {
                        match self.mailbox.notify_in_doubt(self.tool_answers()).await {
                            Ok(told) => told == inbox::Told::Alarmed,
                            Err(e) => {
                                log::warn("in-doubt notice not stored", &[("error", &e)]);
                                true
                            }
                        }
                    } else {
                        false
                    };
                    self.emit(
                        Emit::new(EventKind::DeliveryInDoubt, Severity::Warning, alarm, "lead")
                            .with("target", LEAD)
                            .with("count", rows.len())
                            .with("reason", &reason)
                            .with("delivery", &delivery),
                    );
                }
                Note::Failed {
                    delivery,
                    rows,
                    reason,
                    ..
                } => {
                    log::warn(
                        "delivery failed",
                        &[("delivery", &delivery), ("reason", &reason)],
                    );
                    self.emit(
                        Emit::new(EventKind::DeliveryFailed, Severity::Warning, true, "lead")
                            .with("target", LEAD)
                            .with("count", rows)
                            .with("reason", &reason),
                    );
                }
                // Text from one conversation reached another: the owner is told once, nothing is
                // resent (PATCH-01 rule 9).
                Note::Misdelivered {
                    delivery,
                    target_session,
                    found_session,
                } => self.emit(
                    Emit::new(EventKind::DeliveryFailed, Severity::Warning, true, "lead")
                        .with("target", LEAD)
                        .with("delivery", delivery)
                        .with(
                            "reason",
                            format!(
                                "misdelivered: a message for session {target_session} reached \
                                 session {found_session}; it is not resent"
                            ),
                        ),
                ),
            }
        }
    }

    /// Hands a message to the lead (COORD-10, COORD-15): stored, then delivered at once when the lead
    /// can read. Accepted even with no lead session; it goes out once a lead exists (COORD req. 24).
    /// The message commits before it is written: a sender's retry after a crash finds its receipt.
    pub(crate) async fn deliver(&self, request: Message) -> Result<Receipt, String> {
        self.deliver_as(request, false, None).await
    }

    /// [`Lead::deliver`] for an owner request the caller knows was not written to the lead before:
    /// read live in this hub run, or absent from the lead's transcripts. It may be written while
    /// its records commit (decision 15, [`inbox::Mailbox::deliver_as`]).
    pub(crate) async fn deliver_live(
        &self,
        request: Message,
        relay: Option<(Instant, Latency)>,
    ) -> Result<Receipt, String> {
        self.deliver_as(request, true, relay).await
    }

    async fn deliver_as(
        &self,
        request: Message,
        live: bool,
        relay: Option<(Instant, Latency)>,
    ) -> Result<Receipt, String> {
        let called = Instant::now();
        // A waking message must be visible to a sleep waiting on the same lock.
        let waking = request.owner || request.urgent;
        if waking {
            self.touch();
        }
        let (receipt, stored) = {
            let _one = self.flushing.lock().await;
            let session = self.current();
            let sending = Instant::now();
            let (receipt, stored, notes) = self
                .mailbox
                .deliver_as(&request, session.as_deref(), self.limits(), live)
                .await?;
            if let Some(id) = stored {
                if waking {
                    self.track_wake(id, Wake { called, relay });
                } else {
                    // A refused quiet notice isn't activity, even when retried.
                    self.touch();
                }
            }
            self.report(notes, sending).await;
            (receipt, stored)
        };
        let Some(id) = stored else {
            return Ok(receipt);
        };
        // The turn-end notification drains deferred watches. Don't run a flush
        // for each observation while the lead is still working.
        if !request.watch()
            || self
                .current()
                .is_none_or(|s| s.snapshot().status != Status::Working)
        {
            self.wake.notify_one();
        }
        Ok(self.mailbox.receipt(request.request_id, id).await)
    }

    fn track_wake(&self, id: i64, wake: Wake) {
        let mut timing = self.timing.lock().unwrap_or_else(PoisonError::into_inner);
        timing.queued.insert(id, wake);
        if timing.queued.len() > WAKE_TIMESTAMPS {
            timing.queued.pop_first();
        }
    }

    /// Has the lead's loop deliver what its inbox holds now, as after a message stored for it
    /// elsewhere.
    pub(crate) fn nudge(&self) {
        self.wake.notify_one();
    }

    /// When the lead last read a turn start of its session.
    pub(crate) fn turn_started(&self) -> Option<Instant> {
        self.timing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .started
    }

    /// Passes an event to the relays; a turn start is stamped first. Nobody following is fine; a
    /// slow follower sees `Lagged` and reads the state again.
    fn forward(&self, event: &SessionEvent) {
        self.touch();
        if *event == SessionEvent::TurnStarted {
            let mut timing = self.timing.lock().unwrap_or_else(PoisonError::into_inner);
            let started = Instant::now();
            timing.started = Some(started);
            timing.record(started);
        }
        if let Some(followers) = LazyLock::get(&self.followers) {
            let _ = followers.send(event.clone());
        }
    }

    /// The receipt of an earlier request ID; `None` when the ID is unknown.
    pub(crate) async fn receipt(&self, request_id: &str) -> Result<Option<Receipt>, String> {
        self.mailbox.lookup_as(request_id, false).await
    }

    /// Only an owner hand-off can settle the relay's queue item.
    pub(crate) async fn handoff_receipt(
        &self,
        request_id: &str,
    ) -> Result<Option<Receipt>, String> {
        self.mailbox.lookup(request_id).await
    }

    /// Decision 15 recovery: whether an owner request that an earlier hub run may have written
    /// to the lead before its record landed ([`inbox::wake_id`]) reached the lead's transcript.
    /// `Some(true)` when a user entry of the current or the previous lead transcript carries its
    /// marker; `Some(false)` when neither does and a lead started by this hub runs, or the lead is
    /// asleep (either way the process an earlier run wrote to has let go of its session, so its
    /// file is final); `None` while no lead runs yet. A transcript that cannot be searched is an
    /// error: the caller fails closed.
    pub(crate) async fn written_earlier(&self, request_id: &str) -> Result<Option<bool>, String> {
        let current = self
            .current()
            .filter(|s| s.alive())
            .and_then(|s| s.snapshot().session_file.clone());
        if current.is_none() && self.asleep().is_none() {
            return Ok(None);
        }
        // Debug builds only: the test of a transcript that cannot be searched.
        #[cfg(debug_assertions)]
        if crate::sys::fault::named("transcript_unsearchable")
            || crate::sys::fault::named("transcript_unsearchable_stop")
        {
            return Err("fault point transcript_unsearchable".into());
        }
        let earlier = self
            .env
            .store
            .read(|r| r.session_files("lead", 2))
            .await
            .map_err(|e| e.to_string())?;
        let mut files: Vec<String> = current.into_iter().collect();
        for file in earlier {
            if !files.contains(&file) {
                files.push(file);
            }
        }
        let marker = inbox::marker(&inbox::wake_id(LEAD, request_id));
        let mut unknown = None;
        for file in files {
            match transcript::search(PathBuf::from(&file), marker.clone()).await {
                Ok(transcript::Found::Yes) => return Ok(Some(true)),
                Ok(transcript::Found::Absent | transcript::Found::Missing) => {}
                Ok(transcript::Found::Unknown(why)) => {
                    unknown = Some(format!("{file} could not be searched completely: {why}"));
                }
                Err(e) => unknown = Some(format!("{file}: {e}")),
            }
        }
        unknown.map_or(Ok(Some(false)), Err)
    }

    /// Follows the events of whichever lead session runs, across restarts.
    pub(crate) fn follow(&self) -> broadcast::Receiver<SessionEvent> {
        self.followers.subscribe()
    }

    /// The current session's snapshot without waiting.
    pub(crate) fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.current().map(|s| s.snapshot())
    }

    /// A sleeping lead and a scheduled restart still own an exact conversation.
    /// A manual stop, a hold and a pending rollover do not authorize a wake.
    pub(super) async fn continuation(
        &self,
        send: Option<(&Continuation, &str)>,
    ) -> Result<Option<Continuation>, String> {
        let _start = tokio::time::timeout(Duration::from_secs(5), self.starting.lock())
            .await
            .map_err(|_| "chat is busy changing sessions")?;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err("the hub is stopping".into());
        }
        let phase = self.phase().kind;
        if phase == Phase::Starting {
            return Err("chat is still starting".into());
        }
        let binding = if phase == Phase::Live {
            let Some(session) = self.current() else {
                return Ok(None);
            };
            let snap = session.snapshot();
            // The exit watcher needs this same lock to schedule recovery or record a hold.
            if snap.stop.is_some() || !session.alive() {
                return Err("chat exit is still being recorded".into());
            }
            if snap.reason.is_some() || (self.limits().unpinned && snap.rollover_blocks(false)) {
                return Ok(None);
            }
            let (Some(id), Some(file)) = (&snap.session_id, &snap.session_file) else {
                return Ok(None);
            };
            Continuation::chat(id.clone(), file.clone())
        } else {
            if phase == Phase::Held || (phase == Phase::Stopped && self.restart_wait().is_none()) {
                return Ok(None);
            }
            let Some(pin) = self
                .env
                .config
                .borrow()
                .lead
                .as_ref()
                .map(|l| l.session_id.clone())
            else {
                return Ok(None);
            };
            let unpinned = pin.is_none();
            let selected = self.resolve(pin).await?;
            let Ok(Some(row)) = self.resume_source(selected, false, false, None) else {
                return Ok(None);
            };
            let (Some(id), Some(file)) = (row.session_id, row.session_file) else {
                return Ok(None);
            };
            let recoverable = match phase {
                Phase::Asleep => self.asleep().is_some_and(|s| s.handle == row.handle),
                Phase::Stopped => self
                    .restarts()
                    .due
                    .as_ref()
                    .is_some_and(|(_, (old, path))| *old == id && path == Path::new(&file)),
                Phase::NotStarted => {
                    !self.rotation_pending()
                        && (self.wants_autostart()
                            || row.stop_how.as_deref() == Some(sleep::ASLEEP))
                }
                _ => false,
            };
            if !recoverable
                || matches!(row.state.as_str(), "held" | "orphan_held")
                || rollover::due(&file).is_none_or(|due| unpinned && due)
                || self
                    .recovery()
                    .read()
                    .await?
                    .is_some_and(|e| matches!(e.state.as_str(), "held" | "cancelled"))
            {
                return Ok(None);
            }
            Continuation::chat(id, file)
        };
        if let Some((expected, id)) = send {
            if !expected.matches(&binding) {
                return Ok(None);
            }
            if !Continuation::admitted(&self.deliver(expected.message(id)?).await?) {
                return Ok(None);
            }
            if phase == Phase::Asleep {
                // Recovery may have found the row already stored but not yet signalled.
                self.nudge();
            }
        }
        Ok(Some(binding))
    }

    pub(crate) async fn memory_target(&self) -> Option<Arc<Snapshot>> {
        if !self.worker_memory_enabled() || self.mailbox.unconfirmed().await {
            return None;
        }
        // Revalidate the launch directory, including its native Windows ACL, before each import.
        let pins = crate::omp::launch::policy_env(self.overlay.get()?).ok()?;
        if !pins
            .iter()
            .any(|(key, value)| *key == "CATALY_WORKER_MEMORY_SINK" && value == "on")
        {
            return None;
        }
        self.current()
            .filter(|s| s.alive())
            .map(|s| s.snapshot())
            .filter(|snap| snap.idle_for_memory())
    }

    pub(crate) fn worker_memory_enabled(&self) -> bool {
        self.env
            .config
            .borrow()
            .lead
            .as_ref()
            .is_some_and(|lead| lead.worker_memory)
    }

    /// After start-up recovery and the automatic start: how the lead came back in this hub run.
    /// `None` while it may still come up.
    /// A refused automatic start settles it too:
    /// the lead is not running, and the reason says why.
    pub(crate) fn settled(&self) -> Option<LeadStart> {
        if let Some(how) = self.came.get() {
            return Some(*how);
        }
        if self.restart_wait().is_some() {
            return None;
        }
        let (refused, starting) = {
            let phase = self.phase();
            (
                phase.reason.is_some(),
                matches!(phase.kind, Phase::Starting),
            )
        };
        let coming = (self.wants_autostart() && !refused) || starting;
        (self.recovered.load(Ordering::Acquire) && !coming).then_some(LeadStart::NotRunning)
    }

    pub(crate) async fn view(&self) -> View {
        let PhaseState {
            kind: phase,
            mut reason,
            cause: hold_cause,
        } = self.phase().clone();
        let recovering = self.recovering();
        let (pin, language) = {
            let config = self.env.config.borrow();
            (
                config
                    .lead
                    .as_ref()
                    .and_then(|settings| settings.session_id.clone()),
                config.hub.language,
            )
        };
        let unpinned = pin.is_none();
        let metadata = self
            .env
            .store
            .read(move |reads| {
                Ok((
                    reads.lead_target(pin.as_deref())?,
                    reads.startup_episode(LEAD)?,
                    phase != Phase::Live && reads.meta(QUOTA_KEY)?.is_some_and(|q| !q.is_empty()),
                    reads.inbox_status(LEAD)?,
                ))
            })
            .await;
        let (anchor, recovery, kept_quota, inbox) = match metadata {
            Ok((selected, recovery, quota, inbox)) => {
                (anchor_view(selected), recovery, quota, Some(inbox))
            }
            Err(error) => {
                reason = Some(format!(
                    "identity/recovery/inbox status unavailable: {error}"
                ));
                (None, None, false, None)
            }
        };
        let notice = hold_cause.map(|cause| notice::held_text(language, cause, anchor.as_ref()));
        let current = self.current();
        let session = current.as_ref().map(|s| (*s.snapshot()).clone());
        let mut view = View {
            phase,
            reason,
            hold_cause,
            quota_blocked: kept_quota
                || session.as_ref().is_some_and(|s| s.quota_blocked.is_some()),
            session,
            waiting: inbox.as_ref().map_or(0, |i| i.waiting),
            notes: inbox.as_ref().map_or(0, |i| i.notes),
            sent: inbox.as_ref().map_or(0, |i| i.sent),
            in_doubt: inbox.as_ref().map_or(0, |i| i.in_doubt),
            inbox,
            asleep: self.asleep(),
            anchor,
            recovery,
            attempt: self.attempt().clone(),
            recovering,
            notice,
            model_check: current.and_then(|s| s.model_check()),
            startup: Vec::new(),
        };
        if phase == Phase::Live
            && view.reason.is_none()
            && view.waiting > 0
            && unpinned
            && view
                .session
                .as_ref()
                .is_some_and(|s| s.rollover_blocks(false))
        {
            view.reason = Some("transcript rollover pending; waiting messages are kept".into());
        }
        view.startup = view.startup_lines(now_ms(), language);
        view
    }

    pub(crate) async fn inbox(&self) -> Result<Vec<Listed>, String> {
        Ok(self
            .mailbox
            .list()
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(l, _)| l)
            .collect())
    }

    /// The running lead process, if there is one.
    pub(crate) fn live(&self) -> Result<Arc<R::Session>, String> {
        self.current()
            .filter(|s| s.alive())
            .ok_or_else(|| "no Cataly session is running".to_string())
    }

    pub(crate) async fn interrupt(&self) -> Result<String, String> {
        self.live()?.interrupt(None).await
    }

    /// The turn the lead runs now ([`super::running_turn`]); `None` when it runs none.
    pub(crate) fn running_turn(&self) -> Option<i64> {
        super::running_turn(&*self.snapshot()?)
    }

    /// Interrupts the lead's turn only while it is still the one [`Self::running_turn`] named, so
    /// a stop never lands on a later turn.
    pub(crate) async fn interrupt_turn(&self, turn: i64) -> Result<String, String> {
        self.live()?.interrupt(Some(turn)).await
    }

    /// The lead's state as the panel words it, read without the store.
    pub(crate) fn state(&self) -> crate::jobs::ops::status::LeadState {
        let phase = self.phase().kind;
        crate::jobs::ops::status::LeadState::of(
            self.snapshot().as_deref(),
            phase,
            self.recovering(),
        )
    }

    pub(crate) async fn set_model(&self, selector: &str) -> Result<String, String> {
        let _start = self
            .starting
            .try_lock()
            .map_err(|_| super::CHANGE_IN_FLIGHT)?;
        self.live()?.set_model(selector).await.map(|r| r.model())
    }

    pub(crate) async fn accept_model(&self) -> Result<(), String> {
        let session = self.live()?;
        let snapshot = session.snapshot();
        if !snapshot
            .reason
            .as_deref()
            .is_some_and(super::model::accepts)
        {
            return Err(
                "the session is not held for a model mismatch or an unverified model".into(),
            );
        }
        let file = snapshot
            .session_file
            .as_deref()
            .ok_or("Cataly has no bound file")?;
        let canonical = binding_file(Path::new(file), LeadStart::Asked)?;
        self.env
            .store
            .host(HostWrite::BindLead(SessionUpdate {
                handle: snapshot.handle.clone(),
                state: Some("live".into()),
                session_id: snapshot.session_id.clone(),
                session_file: Some(canonical.display().to_string()),
                ..SessionUpdate::default()
            }))
            .await
            .map_err(|e| e.to_string())?;
        // The durable anchor must exist before releasing the session's input fence.
        session.accept_model()?;
        self.set_phase(Phase::Live, None);
        self.wake.notify_one();
        Ok(())
    }

    pub(crate) async fn answer(&self, dialog: &str, answer: &Value) -> Result<(), String> {
        let session = self.live()?;
        let id = session
            .snapshot()
            .session_id
            .clone()
            .ok_or("Cataly is not bound")?;
        session.answer(&id, dialog, answer).await
    }

    pub(crate) fn events(&self, after: u64) -> Result<super::EventPage, String> {
        Ok(self
            .current()
            .ok_or("no Cataly session")?
            .events_after(after, super::EVENT_PAGE))
    }

    /// Stops the lead; refused while it works or has a dialog unless forced (HOST req. 83). With no
    /// lead running it cancels a planned automatic restart, or keeps a sleeping lead stopped.
    pub(crate) async fn stop(&self, force: bool) -> Result<View, String> {
        let starting = self.phase().kind == Phase::Starting;
        self.startup_cancel.send_replace(true);
        let _one = self.starting.lock().await;
        let session = match self.live() {
            Ok(session) => session,
            Err(e) => {
                if self.stop_asleep().await {
                    return Ok(self.view().await);
                }
                if self.restarts().due.is_none() && !starting && !self.rotation_pending() {
                    return Err(e);
                }
                self.recovery()
                    .end("cancelled", Some("owner stopped recovery".into()))
                    .await?;
                self.restarts().due = None;
                self.set_phase(
                    Phase::Stopped,
                    Some("the automatic restart was cancelled".into()),
                );
                return Ok(self.view().await);
            }
        };
        self.close_live(&session, force).await?;
        Ok(self.view().await)
    }

    /// Close this exact child with `starting` held. A selected restart also needs the cleanup proof.
    async fn close_live(
        &self,
        session: &R::Session,
        force: bool,
    ) -> Result<super::StopRecord, String> {
        let snapshot = session.snapshot();
        if !force && snapshot.busy().is_some() {
            return Err("Cataly is working or has a pending dialog; use --force".into());
        }
        let handle = snapshot.handle.clone();
        self.closing.store(true, Ordering::Release);
        let record = match session.close(force).await {
            Ok(record) => record,
            Err(e) => {
                self.closing.store(false, Ordering::Release);
                return Err(e);
            }
        };
        self.record_stop(handle, &record).await;
        self.set_phase(Phase::Stopped, Some(format!("stopped: {}", record.how)));
        Ok(record)
    }

    // Written before the answer, so an immediate start sees the stop record.
    async fn record_stop(&self, handle: String, record: &super::StopRecord) {
        self.update(SessionUpdate {
            handle,
            state: Some("stopped".into()),
            stop: Some((record.how.clone(), record.detail.clone())),
            ..SessionUpdate::default()
        })
        .await;
    }

    /// Hub shutdown: a clean close so the next start resumes the same session.
    pub(crate) async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.startup_cancel.send_replace(true);
        let _one = self.starting.lock().await;
        self.restarts().due = None;
        let Some(session) = self.current().filter(|s| s.alive()) else {
            return;
        };
        let handle = session.snapshot().handle.clone();
        self.closing.store(true, Ordering::Release);
        // As for sleep and rollover, let an in-flight delivery release the session's
        // change guard before closing it. The wait shares the shutdown budget.
        let close = async {
            let _flush = self.flushing.lock().await;
            session.close(true).await
        };
        match tokio::time::timeout(STOP_BUDGET, close).await {
            Ok(Ok(record)) => {
                self.record_stop(handle, &record).await;
            }
            Ok(Err(e)) => log::warn("lead not closed at shutdown", &[("error", &e)]),
            Err(_) => log::warn("lead close timed out at shutdown", &[]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plain `cataly chat status` says how the last attempt ended in the owner's language, with
    /// the same plain cause as the hold texts; the raw detail stays in `--json`.
    #[test]
    fn the_last_attempt_line_is_plain_in_the_owner_language() {
        let detail = "startup Ready Rejected: bad protocol (cleanup: LocalReaped)".to_string();
        let view = View {
            phase: Phase::Held,
            reason: None,
            hold_cause: Some(Cause::Rejected),
            session: None,
            quota_blocked: false,
            waiting: 0,
            notes: 0,
            sent: 0,
            in_doubt: 0,
            inbox: None,
            asleep: None,
            anchor: None,
            recovery: None,
            attempt: Attempt {
                started_ms: None,
                failed: Some(Failed {
                    at_ms: 1_000,
                    stage: Some(crate::host::startup::StartupStage::Ready),
                    outcome: Some(crate::host::startup::StartupOutcome::Rejected),
                    cleanup: Some(crate::host::startup::Cleanup::LocalReaped),
                    cause: Cause::Rejected,
                    detail,
                }),
                lease: None,
            },
            recovering: false,
            model_check: None,
            notice: None,
            startup: Vec::new(),
        };
        assert_eq!(
            view.startup_lines(31_000, crate::config::Language::Korean),
            ["마지막 시도 (30초 전): Cataly를 시작했지만 준비되기 전에 멈췄어요."]
        );
        assert_eq!(
            view.startup_lines(31_000, crate::config::Language::English),
            ["last attempt (30 s ago): Cataly was started but stopped before it was ready."]
        );
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(
            json["attempt"]["failed"]["detail"],
            "startup Ready Rejected: bad protocol (cleanup: LocalReaped)"
        );
    }

    fn row(state: &str, how: Option<&str>, file: Option<&Path>) -> SessionRow {
        SessionRow {
            handle: "h".into(),
            role: "lead".into(),
            runtime: "headless".into(),
            cwd: "/".into(),
            name: "lead".into(),
            model: "p/m".into(),
            thinking: None,
            mode: "fresh".into(),
            expected_id: None,
            expected_file: None,
            state: state.into(),
            session_id: Some("s1".into()),
            session_file: file.map(|f| f.display().to_string()),
            pid: None,
            started_ms: 1,
            updated_ms: 1,
            stop_how: how.map(Into::into),
            stop_detail: None,
            stop_ms: None,
            fault: None,
        }
    }

    /// Acceptance check 12: clean close resumes; unclean with a free lease resumes with a note; a held
    /// lease is reported and not started; a required ID is never replaced by a fresh lead.
    #[test]
    fn resume_rules() {
        let dir = crate::sys::fs::tests::scratch("lead-plan");
        let file = dir.join("s.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        let resume = |note: Option<&str>| Plan::Resume {
            handle: "h".into(),
            id: "s1".into(),
            file: file.clone(),
            cwd: PathBuf::from("/"),
            note: note.map(Into::into),
            runtime: RuntimeKind::Headless,
        };
        assert!(matches!(
            plan(None, None, false, Lease::Free),
            Plan::Fresh(LeadStart::First, _)
        ));
        let clean = row("stopped", Some("clean"), Some(&file));
        assert_eq!(plan(Some(&clean), None, false, Lease::Free), resume(None));
        assert!(matches!(
            plan(Some(&clean), None, true, Lease::Unknown),
            Plan::Fresh(LeadStart::Asked, _)
        ));
        let crashed = row("stopped", Some("exited"), Some(&file));
        assert_eq!(
            plan(Some(&crashed), None, false, Lease::Free),
            resume(Some("resumed after an unclean stop (exited)"))
        );
        let lost = row("lost", Some("lost"), Some(&file));
        assert!(matches!(
            plan(Some(&lost), None, false, Lease::Free),
            Plan::Resume { note: Some(_), .. }
        ));
        let held = row("orphan_held", None, Some(&file));
        for record in [&held, &crashed] {
            assert!(matches!(
                plan(Some(record), None, false, Lease::Held),
                Plan::Refuse(_)
            ));
            for lease in [Lease::Unknown, Lease::TimedOut] {
                assert!(matches!(
                    plan(Some(record), None, false, lease),
                    Plan::Wait((_, path), _) if path == file
                ));
            }
        }
        assert!(matches!(
            plan(Some(&held), None, false, Lease::Free),
            Plan::Resume { note: Some(_), .. }
        ));
        let gone = row("stopped", Some("clean"), Some(&dir.join("missing.jsonl")));
        assert!(matches!(
            plan(Some(&gone), None, false, Lease::Free),
            Plan::Refuse(_)
        ));
        assert!(matches!(
            plan(Some(&clean), Some("s1"), true, Lease::Free),
            Plan::Refuse(_)
        ));
        assert!(matches!(
            plan(Some(&clean), Some("s2"), false, Lease::Free),
            Plan::Refuse(_)
        ));
        assert!(matches!(
            plan(Some(&gone), Some("s1"), false, Lease::Free),
            Plan::Refuse(_)
        ));
        let old = SessionRow {
            runtime: "old".into(),
            ..clean.clone()
        };
        assert!(matches!(
            plan(Some(&old), None, false, Lease::Free),
            Plan::Refuse(r) if r.reason.contains("runtime 'old'")
        ));
    }

    #[tokio::test]
    async fn scheduled_reset_checks_sleeping_chat_at_the_rollover_boundary() {
        let (store, _writer, dir) = crate::store::tests::open_temp("chat-reset");
        let path = dir.join("s1.jsonl");
        let file = std::fs::File::create(&path).unwrap();
        let mut attempt = row("starting", None, None);
        attempt.runtime = RuntimeKind::Tern.name().into();
        attempt.session_id = None;
        store.host(HostWrite::Record(attempt)).await.unwrap();
        store
            .host(HostWrite::BindLead(SessionUpdate {
                handle: "h".into(),
                state: Some("stopped".into()),
                session_id: Some("s1".into()),
                session_file: Some(path.display().to_string()),
                stop: Some((sleep::ASLEEP.into(), None)),
                ..SessionUpdate::default()
            }))
            .await
            .unwrap();
        let config = crate::config::parse("[cataly]\nmodel = 'p/m'\nautostart = false").unwrap();
        let (settings, config) = watch::channel(Arc::new(config));
        let lead = Lead::<crate::host::headless::Headless>::new(Env {
            config,
            omp: Omp::new(),
            bridge_link: Arc::new(|| panic!("no bridge needed")),
            events: Arc::new(|_| panic!("no session started")),
            store,
            state_dir: dir.to_path_buf(),
            make: Box::new(|_, _, _| panic!("no session started")),
        });
        lead.keep_asleep().await;
        file.set_len(transcript::LEAD_ROLLOVER_BYTES - 1).unwrap();
        let target = lead.continuation(None).await.unwrap().unwrap();
        file.set_len(transcript::LEAD_ROLLOVER_BYTES).unwrap();
        assert!(lead.continuation(None).await.unwrap().is_none());
        let send = Some((&target, "0123456789abcdef"));
        assert!(lead.continuation(send).await.unwrap().is_none());
        assert!(!lead.wants_wake().await);

        settings.send_modify(|cfg| {
            Arc::make_mut(cfg).lead.as_mut().unwrap().session_id = Some("s1".into());
        });
        assert_eq!(
            lead.continuation(None).await.unwrap().as_ref(),
            Some(&target)
        );
        assert!(lead.stop_asleep().await);
        assert!(lead.continuation(send).await.unwrap().is_none());
        lead.shutdown().await;
        assert!(lead.continuation(send).await.is_err());
    }

    #[test]
    fn repeated_exits_slow_down_without_losing_the_resume_target() {
        let mut restarts = Restarts::default();
        let start = Instant::now();
        let session = ("s1".to_string(), PathBuf::from("/s.jsonl"));
        let mut now = start;
        for seconds in [1, 2, 4, 8, 16, 32, 60, 60] {
            let delay = restarts.plan(now, session.clone());
            assert_eq!(delay, Duration::from_secs(seconds));
            now += delay;
            assert_eq!(restarts.due, Some((now, session.clone())));
        }
        assert_eq!(
            restarts.plan(now + Duration::from_mins(10), session),
            Duration::from_secs(1)
        );
    }

    /// A row left starting with no session ID and no startup journal (a 0.2.6 start the hub
    /// crashed in) fails as 0.2.6 marked it; a journaled start of unknown ownership holds.
    #[tokio::test]
    async fn an_unjournaled_interrupted_start_fails_and_a_journaled_one_holds() {
        let dir = crate::sys::fs::tests::scratch("lead-interrupted");
        let legacy = interrupted_startup(&dir, "legacy").await;
        assert_eq!(legacy.state.as_deref(), Some("failed"), "{legacy:?}");
        let _journal = ownership::Ownership::prepare(&dir, "journaled").unwrap();
        let unknown = interrupted_startup(&dir, "journaled").await;
        assert_eq!(unknown.state.as_deref(), Some("held"), "{unknown:?}");
    }

    /// #409: the snapshots of a lead that takes no input (its goal paused) wake no flush, however
    /// many come; the one that shows it taking input again does. A headless lead with an
    /// unverified model takes input from the start (O11).
    #[tokio::test]
    async fn only_a_lead_that_takes_input_wakes_a_flush() {
        use crate::host::testing::{Fake, spec};
        let fake = Fake::start();
        fake.set(|s| s.resolution_version = None);
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        assert!(session.snapshot().takes_input());
        let fake = Fake::start();
        fake.set(|s| s.goal = Some("paused"));
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        let paused = session.snapshot();
        assert!(!paused.takes_input());
        session.refresh().await.unwrap();
        assert!(!opens(&paused, &session.snapshot()));
        fake.set(|s| s.goal = Some("active"));
        session.refresh().await.unwrap();
        let idle = session.snapshot();
        assert!(opens(&paused, &idle));
        session.refresh().await.unwrap();
        assert!(!opens(&idle, &session.snapshot()));

        fake.set(|s| s.streaming = true);
        session.refresh().await.unwrap();
        let running = session.snapshot();
        fake.set(|s| {
            s.streaming = false;
            s.awaiting = true;
        });
        fake.push(serde_json::json!({"type":"agent_end", "awaitingAsyncWork":true}));
        let waiting = fake
            .wait_for(&session, |s| s.activity == crate::host::Activity::Awaiting)
            .await;
        assert_eq!(running.status, waiting.status);
        assert!(opens(&running, &waiting));
        session.refresh().await.unwrap();
        assert!(!opens(&waiting, &session.snapshot()));
    }
}
