//! The shared relay pipeline (DESIGN 5.1): after a relay's owner gate has queued a message durably,
//! this hands it to the lead through the lead's inbox (owner messages, `owner: true`, the relay
//! message ID as request ID), adds the seen mark in parallel (DESIGN 12.2 C9), records the owed
//! reply, finishes the queue item in one transaction once the session file confirms the hand-off
//! (DISC-IN req. 49), gives up a hand-off still in doubt after the inbox's one resend while the room
//! goes on (the lead hears of it once), holds the room when the hand-off failed and tells the owner
//! (DESIGN 9.3), and posts the lead's final answer as a linked reply in parts from a durable outbox
//! (DISC-OUT req. 20-29, DESIGN 12.2 A16). Answers and later turns have credential-shaped strings
//! masked before splitting and storage, so retries use the same safe parts (OPC req. 66).

mod background;
mod controls;
mod journal;
mod outbox;
mod queue;
mod recovery;
mod rooms;
mod routing;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use tokio::sync::{RwLock, watch};

use super::context::{self, Context};
use super::intake::{AnswerLatency, Shared};
use super::usage_reset::Command as UsageReset;
use super::{Inbound, Relay};
use crate::config::Config;
use crate::host::Runtime;
use crate::host::lead::{Events, Lead};
use crate::log;
use crate::omp::transcript;
use crate::store::Store;
use crate::store::relay::{HandoffRow, PartRow, QueueRow, Recall};
use crate::sys::latency::Latency;
use journal::LaterTurns;
use outbox::Delivery;
use queue::LiveMessages;
use rooms::Lookup;

/// Outbox suffix prefix for follow-ups pinned to their audience. The platform message ID
/// doesn't contain `~`, and `p` is outside the hex digest alphabet.
const PROMISE_OUTBOX: &str = "~p";

/// Independent of `PROGRESS_SUFFIX`: starting the original answer must not drop an
/// occurrence's pending parts, nor should they extend the original request's lifetime.
pub(crate) const OCCURRENCE_PROGRESS: &str = "~occurrence-progress";

/// A promise key is `~p` followed by a hex digest, including behind the progress marker.
pub(crate) fn promise_outbox(suffix: &str) -> bool {
    suffix
        .strip_prefix(OCCURRENCE_PROGRESS)
        .unwrap_or(suffix)
        .strip_prefix(PROMISE_OUTBOX)
        .is_some_and(|hash| !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Candidate independent source. The store also checks receipts, proposal headers
/// and retained occurrence IDs for unmarked progress from earlier writers.
pub(crate) fn follow_up_outbox(suffix: &str) -> bool {
    suffix
        .strip_prefix(PROMISE_OUTBOX)
        .or_else(|| suffix.strip_prefix('~'))
        .is_some_and(|hash| hash.len() == 12 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn outbox_hash(said: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, said.as_bytes());
    crate::sys::hex(digest.as_ref().get(..6).unwrap_or_default())
}

pub(crate) fn occurrence_suffix(id: &str, progress: bool) -> String {
    let (marker, kind) = if progress {
        (OCCURRENCE_PROGRESS, "occurrence-progress")
    } else {
        ("", "occurrence")
    };
    let audience = if id.starts_with("promise:") {
        PROMISE_OUTBOX
    } else {
        "~"
    };
    let hash = outbox_hash(&format!("\0{kind}\0{id}"));
    format!("{marker}{audience}{hash}")
}

/// Where a hand-off stands after a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// Finished: confirmed in the session file, or still in doubt after its one resend and given up.
    Done,
    /// In the lead's inbox or written; not confirmed yet.
    Waiting,
    /// A new message reached the lead and advanced the owner's last-seen time (OJ req. 50).
    OwnerInterval { previous_ms: i64, at_ms: i64 },
    /// A hand-off failed: the room is held.
    Held(String),
    /// Not handed yet and to be tried again next round; later messages of its room wait behind it.
    Deferred,
}

pub(crate) enum HandoffSource<'a> {
    Room,
    /// A new message in a Discord thread verified by the intake.
    Thread,
    Retry(&'a HandoffRow),
}

/// An owner message for the arrival queue, live or found by a catch-up read.
pub(crate) struct Arrival {
    /// A live original covered by a discovery snapshot, not a processed position.
    /// The queue and hand-off still deduplicate the exact message.
    pub(crate) in_snapshot: bool,
    pub(crate) room: String,
    pub(crate) message: String,
    pub(crate) seq: i64,
    pub(crate) parent: Option<String>,
    pub(crate) raw: String,
}

/// A message by room and message ID.
type Key = (String, String);

/// A message whose live arrival still commits: its hand-off waits for the commit.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Committing;

/// What the relay permits after an uncertain or refused answer post.
struct PostPolicy {
    repeatable: bool,
    refused_fallback: bool,
}

/// The part of a relay's pipeline that does not depend on the relay's type: the relay's facts are
/// values here and its calls go through [`super::AnyRelay`], so this is built once for every relay.
pub(crate) struct Core<T: Runtime> {
    relay: Arc<dyn super::AnyRelay>,
    guidance: Arc<super::guidance::Invitations>,
    /// A binding reset waits for this intake's last writer, including detached tasks.
    _intake: watch::Receiver<()>,
    /// [`Relay::NAME`].
    pub(super) name: &'static str,
    post: PostPolicy,
    /// [`Relay::LIVE_ONCE`].
    live_once: bool,
    /// [`Relay::POSITION_DEDUPE`].
    position_dedupe: bool,
    pub(super) store: Store,
    pub(super) lead: Arc<Lead<T>>,
    /// The owning lane of a thread takes its owner messages (DISC-IN-14).
    lanes: Arc<crate::lanes::Lanes<T>>,
    spill_dir: PathBuf,
    events: Events,
    /// `[context]` is read from here at each hand-off.
    config: watch::Receiver<Arc<Config>>,
    context: Context,
    /// Transient state of the deliveries still being posted, by request room and source.
    deliveries: Mutex<HashMap<Key, Delivery>>,
    /// The answer room looked up per open request, shared by typing and posting.
    lookups: Mutex<HashMap<Key, Lookup>>,
    /// Only the lead's later turns post as continuations of a relay answer.
    later: Mutex<LaterTurns>,
    /// Request positions retained only while their answer or later turns are being read, by
    /// answerer.
    reply_offsets: Mutex<HashMap<String, Arc<Mutex<transcript::ReplyOffsets>>>>,
    /// A failed seen mark is logged once per run (MSG-04).
    seen_failed: AtomicBool,
    /// A failed done mark is logged once per run (MSG-04).
    done_failed: AtomicBool,
    /// Requests whose done mark is being added, so it is added once.
    marking: Mutex<HashSet<Key>>,
    /// Pending unmarked progress found by the start-of-intake recovery sweep.
    /// This writer only creates marked occurrence progress.
    legacy_progress: OnceLock<HashSet<Key>>,
    /// Live messages not handed off yet.
    live: Mutex<LiveMessages>,
    /// The hub's stop: once raised, no new try of a part starts.
    stop: watch::Receiver<bool>,
    /// Held by a part's try until its outcome is stored; the stop waits for it ([`Shared::tries`]).
    tries: Arc<RwLock<()>>,
    /// Relay frame read to OMP `agent_start` (DESIGN 2.3, wake end to end).
    pub(crate) wake_latency: Latency,
    /// The answer path by stage.
    answer_latency: AnswerLatency,
    /// At most one background pass through the pending Discord warning reactions.
    marking_failed: AtomicBool,
}

/// What a relay's pipeline needs from the hub besides the relay itself.
pub(crate) struct Parts<T: Runtime> {
    pub(crate) store: Store,
    pub(crate) lead: Arc<Lead<T>>,
    pub(crate) lanes: Arc<crate::lanes::Lanes<T>>,
    pub(crate) spill_dir: PathBuf,
    pub(crate) events: Events,
    pub(crate) config: watch::Receiver<Arc<Config>>,
    pub(crate) stop: watch::Receiver<bool>,
}

impl<T: Runtime> Core<T> {
    pub(super) fn new<R: Relay>(relay: Arc<R>, parts: Parts<T>, shared: &Shared) -> Arc<Self> {
        Arc::new(Self {
            relay,
            guidance: Arc::clone(&shared.guidance),
            _intake: shared.writer(),
            name: R::NAME,
            post: PostPolicy {
                repeatable: R::REPEATABLE,
                refused_fallback: R::REFUSED_FALLBACK,
            },
            live_once: R::LIVE_ONCE,
            position_dedupe: R::POSITION_DEDUPE,
            store: parts.store,
            lead: parts.lead,
            lanes: parts.lanes,
            spill_dir: parts.spill_dir,
            events: parts.events,
            config: parts.config,
            context: Context::default(),
            deliveries: Mutex::default(),
            lookups: Mutex::default(),
            later: Mutex::default(),
            reply_offsets: Mutex::default(),
            seen_failed: AtomicBool::new(false),
            done_failed: AtomicBool::new(false),
            marking: Mutex::default(),
            legacy_progress: OnceLock::new(),
            live: Mutex::default(),
            wake_latency: shared.wake_latency.clone(),
            answer_latency: shared.answer.clone(),
            marking_failed: AtomicBool::new(false),
            stop: parts.stop,
            tries: Arc::clone(&shared.tries),
        })
    }

    /// Finish replays and local controls before any relay routes a new owner message.
    pub(super) async fn prepare_inbound(
        self: &Arc<Self>,
        row: &QueueRow,
    ) -> Result<std::ops::ControlFlow<Step, (Inbound, Option<Instant>)>, String> {
        use std::ops::ControlFlow::{Break, Continue};

        // A live arrival still committing: the next round hands it off with its read time.
        let Ok(read_at) = self.read_at(&row.room, &row.message) else {
            return Ok(Break(Step::Deferred));
        };
        let inbound = match self.relay.normalise(row) {
            Ok(i) => i,
            Err(fault) => {
                log::warn(
                    "owner message unreadable; skipped",
                    &[
                        ("relay", &self.name),
                        ("message", &row.message),
                        ("fault", &fault),
                    ],
                );
                self.finish(&row.room, &row.message, None).await?;
                return Ok(Break(Step::Done));
            }
        };
        if let Some(step) = self.resume(row, &inbound, read_at).await? {
            return Ok(Break(step));
        }
        self.guidance.received(&inbound);
        // Recognize direct examples too, so even an ineligible reset never becomes a model
        // request. Only the platform's own control text can authorize the command.
        let text = inbound
            .control_text()
            .unwrap_or_else(|| self.relay.unaddressed(&inbound.text));
        if let Some(command) = UsageReset::message(text, self.relay.bot_username()) {
            self.usage_reset_message(row, &inbound, command).await?;
            return Ok(Break(Step::Done));
        }
        // Discord checks explicit replies against its open cards first. Standalone
        // controls still precede an implicit match on a choice label.
        if (inbound.reply_to.is_none() || self.name != super::discord::intake::NAME)
            && let Some(step) = self.superkit(row, &inbound).await?
        {
            return Ok(Break(step));
        }
        Ok(Continue((inbound, read_at)))
    }

    fn request_id(&self, room: &str, message: &str) -> String {
        format!("{}:{room}:{message}", self.name)
    }

    /// Capture the lookup policy and mask the text before passing it to the writer.
    fn recall(&self, message: String, text: &str) -> Option<Recall> {
        let settings = &self.config.borrow().context;
        settings.lookup.then(|| Recall {
            message,
            text: context::stored(text),
            keep_ms: settings.lookup_days * 86_400_000,
        })
    }

    /// `room` as a Discord room, for its category; `None` on another relay.
    fn discord_room<'a>(&self, room: &'a str) -> Option<&'a str> {
        (self.name == crate::relay::discord::intake::NAME).then_some(room)
    }

    async fn handoff(&self, room: &str, message: &str) -> Result<Option<HandoffRow>, String> {
        let (name, room, message) = (self.name, room.to_string(), message.to_string());
        self.store
            .read(move |r| r.handoff(name, &room, &message))
            .await
            .map_err(|e| e.to_string())
    }

    async fn parts_of(&self, room: &str, source: &str) -> Result<Vec<PartRow>, String> {
        let (name, room, source) = (self.name, room.to_string(), source.to_string());
        self.store
            .read(move |r| r.parts(name, &room, &source))
            .await
            .map_err(|e| e.to_string())
    }
}

/// The tag that names a request of the relay `relay` in the envelope and the session file.
pub(crate) fn tag(relay: &str, room: &str, message: &str) -> String {
    format!("[{relay} {room}/{message}]")
}

/// The text the lead receives from the relay `relay` (DISC-IN req. 35-38): the tag and the owner's
/// authenticated origin, data lines the owner did not write, attachments, then the owner's own
/// words quoted.
pub(crate) fn envelope(relay: &str, inbound: &Inbound) -> String {
    let mut text = format!(
        "{}{} (authenticated), room {}",
        tag(relay, &inbound.room, &inbound.message),
        transcript::REQUEST_FROM_OWNER,
        inbound.room
    );
    if let Some(parent) = &inbound.parent {
        let _ = write!(text, " (a thread of {parent})");
    }
    for line in &inbound.data {
        text.push_str("\n[data] ");
        text.push_str(line);
    }
    for line in &inbound.attachments {
        text.push_str("\n[file] ");
        text.push_str(line);
    }
    text.push_str("\nThe owner wrote:\n");
    text.push_str(&super::discord::types::quote(&inbound.text));
    text
}

#[cfg(test)]
fn key(message: &str) -> Key {
    ("C1".to_string(), message.to_string())
}
