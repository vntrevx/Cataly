//! The per-target inbox (COORD-10, COORD-12, COORD-13, COORD-15, COORD-18) and delivery confirmation
//! from session files (PATCH-01 headless rules 1-5, 8-11, 15-17; DESIGN 9.3).
//!
//! A message is stored first, then delivered when its target can read: idle gets a wake (`prompt`),
//! a turn that streams gets a steer (OMP takes it in at the turn's next tool boundary), a turn that
//! only waits for background work gets a follow-up (with nothing streaming, OMP starts a run for
//! either at once, and the terminal runtime's bridge steers only a streaming turn), anything else
//! waits. A target that takes no input (held, a dialog, a paused goal) gets no batch at all until
//! it takes input again: a steer would answer the dialog. Quiet notes never wake a session; they go
//! out with the next wake. A lead watch waits for idle and yields to other waking messages.
//! Eligible messages go out in arrival-ordered batches of at most 256 KiB,
//! including the envelope. Every batch is a delivery whose text starts with the marker
//! `[cataly:<id>]`; it is delivered only when a user entry carrying the marker is found in the
//! target session file (OMP's answer to a steer or follow-up only says it was queued). OMP sends a
//! user message's event before it appends the entry, so the session's owner checks the batch again
//! 100, 300 and 700 ms after that event ([`Rechecks`]), and every 5 s while it is unconfirmed.
//! An unconfirmed batch holds back another idle wake, not input to the running turn. Each batch
//! waits for its own entry for as long as the same OMP process queues it or the session
//! is busy (in a turn or a dialog), since OMP writes a queued entry only when it takes the message
//! in; once the session is idle, 30 s without the entry (counted from the end of the turn a steer
//! or follow-up went into) make the batch uncertain. It remains visible but does not block later
//! input. A replay needs proof that the old process is gone and its complete transcript lacks
//! the entry, with the exact same conversation bound again. The retry is recorded before writing.
//! Otherwise the outcome stays uncertain: a marker in prompt text is not receiver deduplication.
//! A wake OMP explicitly rejected before invoking the lead can put automatic notices back as
//! quiet notes. If uncertain instead, they stay in doubt without waking the lead about themselves.
//! Other entries in doubt share one notice ([`Mailbox::notify_in_doubt`]). At recovery,
//! a late marker in the original file confirms the batch without sending anything.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use serde::Serialize;

use super::continuation::Continuation;
use super::{
    Activity, Control, DeliverOutcome, Delivery, Snapshot, Status, TEXT_MAX, Timing, Workflow,
};
use crate::omp::transcript::{self, Found};
use crate::store::host::{
    Admission, Admit, Admitted, DeliveryRow, HANDOFF_PREFIX, HostDone, HostWrite, IN_DOUBT_NOTICE,
    IN_DOUBT_PREFIX, InboxRow, LATEST_PREFIX,
};
use crate::store::{Store, StoreError};
use crate::sys::now_ms;

/// The lead's mailbox.
pub(crate) const LEAD: &str = "lead";
/// A written batch without its entry is in doubt after this long with its session idle (PATCH-01
/// rules 4 and 10).
pub(crate) const CONFIRM_WITHIN_MS: i64 = 30_000;
/// A written batch is checked again this long after its session's user-message event (plan R3):
/// OMP sends that event before it appends the entry, so a check at the event misses it. The 5 s
/// check while a batch is unconfirmed stays the backstop.
const RECHECKS: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(300),
    Duration::from_millis(700),
];
/// A record whose session the user left waits this long for it to be current again (PATCH-01 rule 13).
const LEFT_KEEP_MS: i64 = 24 * 60 * 60 * 1000;
/// Sender label of the hub's own notices.
pub(crate) const HUB_SENDER: &str = "cataly";
/// Monitoring updates, not input for a running lead.
pub(crate) const WATCH_SENDER: &str = "cataly:watch";
/// The lead's notice of its entries in doubt wakes it at most this often; in between, a notice waits
/// for its next wake. The owner's in-doubt alarm keeps the same cadence (COORD req. 20).
const ALARM_EVERY_MS: i64 = 15 * 60 * 1000;
/// Entries the lead's notice of its entries in doubt names; it counts the rest.
const NOTICE_LISTED: u32 = 20;
/// Characters of an entry's text its preview needs: 60 shown, one more to tell it was cut.
const PREVIEW_READ: u32 = 61;
/// Identity prefix of notes that may reach a quota-blocked lead.
pub(crate) const QUOTA_PREFIX: &str = "quota-blocked:";
/// A delivery ID as wide as every real one: random and early-wake IDs are 16 hex digits.
const ID_WIDTH: &str = "0000000000000000";
// This sender is created only by the trusted lane dispatcher. Relay text is always below
// the sender line, and lane keys cannot contain a colon.
const WORKFLOW_SENDER: &str = "lead:workflow:";

/// A reopened lane can keep the same transcript but not the previous run's job notices.
pub(crate) fn job_identity(run: &str, event: &str) -> String {
    format!("job:{run}:{event}")
}

fn job_run(identity: &str) -> Option<&str> {
    Some(identity.strip_prefix("job:")?.rsplit_once(":event:")?.0)
}

pub(crate) fn workflow_sender(workflow: Workflow) -> String {
    format!("{WORKFLOW_SENDER}{}", workflow.name())
}

pub(crate) fn sender_workflow(sender: &str) -> Option<Workflow> {
    Workflow::parse(sender.strip_prefix(WORKFLOW_SENDER)?)
}

pub(crate) fn batch_workflow(text: &str) -> Option<Workflow> {
    let header = text.lines().next()?;
    delivery_id(header)?;
    sender_workflow(header.split_once("] from ")?.1)
}

/// A message for a target's inbox.
#[derive(Clone, Debug)]
pub(crate) struct Message {
    /// Who it is from, shown to the agent: `owner`, a lane key, `cataly`.
    pub(crate) sender: String,
    pub(crate) text: String,
    /// Wakes an idle session; quiet notes wait for the next wake.
    pub(crate) urgent: bool,
    /// The owner's own message (still delivered while the session is quota-blocked).
    pub(crate) owner: bool,
    /// Once-only identity (COORD req. 19).
    pub(crate) identity: Option<String>,
    /// Caller request ID for an idempotent submission (HOST req. 56-57).
    pub(crate) request_id: Option<String>,
}

impl Message {
    pub(super) fn watch(&self) -> bool {
        !self.owner && self.sender == WATCH_SENDER
    }
}

/// Where a message stands (COORD req. 25, HOST req. 58).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReceiptState {
    /// Stored; it goes out when the target can read.
    Waiting,
    /// Written to OMP and admitted; the session-file entry is not confirmed yet.
    Sent,
    /// Found in the target session file.
    Delivered,
    /// It may have arrived: retained for visibility, never automatically resent.
    InDoubt,
    Failed,
    /// An identical once-only message is pending or was delivered recently.
    Duplicate,
}

/// The receipt of one submission. It states admission, never which reply belongs to it (HOST req. 61).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Receipt {
    pub(crate) request_id: Option<String>,
    pub(crate) inbox_id: Option<i64>,
    pub(crate) state: ReceiptState,
    pub(crate) delivery_id: Option<String>,
    pub(crate) reason: Option<String>,
}

/// An inbox entry as `cataly chat inbox` lists it (COORD req. 21).
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Listed {
    pub(crate) index: usize,
    pub(crate) state: String,
    pub(crate) sender: String,
    pub(crate) queued_ms: i64,
    pub(crate) preview: String,
    /// Whether the entry starts a turn (urgent or the owner's); a quiet note waits for the next one.
    pub(crate) wakes: bool,
}

/// Something the inbox owner must report or measure.
#[derive(Clone, Debug)]
pub(crate) enum Note {
    /// A batch was written; when, for the wake latency.
    Sent {
        written: Option<Instant>,
        turn_started: bool,
        inbox: Vec<i64>,
    },
    /// A batch was found in the session file this long after it was written.
    Confirmed { after_ms: i64 },
    /// A batch is in doubt; `notify` unless it carries only in-doubt notices or only the
    /// lead's automatic notifications.
    InDoubt {
        delivery: String,
        rows: Vec<InboxRow>,
        reason: String,
        notify: bool,
    },
    Failed {
        delivery: String,
        rows: usize,
        workflow: Option<Workflow>,
        reason: String,
    },
    /// The batch was found in another session's file (PATCH-01 rule 9): never resent, the owner is
    /// told once.
    Misdelivered {
        delivery: String,
        target_session: String,
        found_session: String,
    },
}

/// Caller request IDs: 1-128 characters, a letter or digit first, then letters, digits, `.`, `_`, `:`
/// or `-` (HOST req. 56).
pub(crate) fn valid_request_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id.len() <= 128
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// SHA-256 of the delivery kind and text (HOST req. 57).
pub(crate) fn digest(kind: &str, text: &str) -> String {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(kind.as_bytes());
    digest.update(&[0]);
    digest.update(text.as_bytes());
    crate::sys::hex(digest.finish().as_ref())
}

/// The prompt receipt binds the structured selection as well as the lead's prose.
pub(crate) fn prompt_digest(sender: &str, text: &str) -> String {
    digest(
        sender_workflow(sender).map_or("prompt", Workflow::name),
        text,
    )
}

/// The marker that identifies a delivery in the session file.
pub(crate) fn marker(delivery_id: &str) -> String {
    format!("[cataly:{delivery_id}]")
}

/// The delivery ID a batch carries in its first-line marker, `[cataly:<id>]`.
pub(crate) fn delivery_id(text: &str) -> Option<&str> {
    text.strip_prefix("[cataly:")?
        .split_once(']')
        .map(|(id, _)| id)
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The delivery ID of an owner request's early wake (decision 15), derived from the target and the
/// request ID: a recovery can look for its marker in the transcript without any record of it.
pub(crate) fn wake_id(target: &str, request_id: &str) -> String {
    digest(&format!("wake\0{target}"), request_id)
        .chars()
        .take(16)
        .collect()
}

/// An arrival time as `HH:MM UTC`, or nothing when out of range, written in place.
struct Clock(i64);

impl std::fmt::Display for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match jiff::Timestamp::from_millisecond(self.0) {
            Ok(t) => write!(f, "{}", t.strftime("%H:%M UTC")),
            Err(_) => Ok(()),
        }
    }
}

/// Counts the bytes written to it: a text's length without building the text.
struct Size(usize);

impl std::fmt::Write for Size {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0 += s.len();
        Ok(())
    }
}

/// Shared by the multi-message writer and the transcript receipt reader.
pub(crate) const BATCH_SUFFIX: &str = " messages queued during your turn, oldest first:";

/// One message as its text; several as one prompt that says how many arrived while the agent was
/// busy, then each numbered with its sender, in arrival order (COORD req. 17). Each part is sender,
/// arrival time and text. The one builder of a batch's text: into a `String` to send, or into a
/// [`Size`] to measure.
fn write_batch(
    out: &mut impl std::fmt::Write,
    head: &str,
    parts: &[(&str, i64, &str)],
) -> std::fmt::Result {
    match parts {
        [(sender, _, text)] => write!(out, "{head} from {sender}\n{text}"),
        many => {
            write!(out, "{head} {}{BATCH_SUFFIX}", many.len())?;
            for (n, (sender, at_ms, body)) in many.iter().enumerate() {
                write!(out, "\n\n({}) {sender}, {}:\n{body}", n + 1, Clock(*at_ms))?;
            }
            Ok(())
        }
    }
}

/// A batch's text (see [`write_batch`]).
pub(crate) fn batch_text(delivery_id: &str, parts: &[(&str, i64, &str)]) -> String {
    let mut text = String::new();
    let _ = write_batch(&mut text, &marker(delivery_id), parts);
    text
}

/// Whether the text of a batch under `head` fits the delivery limit.
fn batch_fits(head: &str, parts: &[(&str, i64, &str)]) -> bool {
    let mut size = Size(0);
    let _ = write_batch(&mut size, head, parts);
    size.0 <= TEXT_MAX
}

/// The longest arrival-ordered prefix that fits. An oversized first row from an older hub goes
/// alone, so its size refusal can end it as failed.
fn batch_prefix(delivery_id: &str, parts: &[(&str, i64, &str)]) -> usize {
    let head = marker(delivery_id);
    let (mut fits, mut over) = (1, parts.len());
    if batch_fits(&head, parts) {
        return over;
    }
    // Every part lengthens the text: bisect for the last prefix that fits.
    while over - fits > 1 {
        let mid = fits + (over - fits) / 2;
        if parts.get(..mid).is_some_and(|p| batch_fits(&head, p)) {
            fits = mid;
        } else {
            over = mid;
        }
    }
    fits
}

/// The first 60 characters, escaped, with an ellipsis when longer (COORD req. 21).
fn preview(text: &str) -> String {
    let escaped: String = text.chars().flat_map(char::escape_default).collect();
    let mut out: String = escaped.chars().take(60).collect();
    if escaped.chars().count() > 60 {
        out.push('…');
    }
    out
}

fn receipt_of(request_id: Option<String>, row: Option<InboxRow>) -> Receipt {
    let state = match row.as_ref().map(|r| r.state.as_str()) {
        Some("pending") => ReceiptState::Waiting,
        Some("sent") => ReceiptState::Sent,
        Some("delivered") => ReceiptState::Delivered,
        Some("failed") => ReceiptState::Failed,
        _ => ReceiptState::InDoubt,
    };
    Receipt {
        request_id,
        inbox_id: row.as_ref().map(|r| r.id),
        state,
        reason: row
            .is_none()
            .then(|| "the original inbox entry cannot be verified".into()),
        delivery_id: row.and_then(|r| r.delivery_id),
    }
}

/// CLI and work.send request IDs are caller-supplied, even when they look like
/// relay IDs. Match the owner's actual envelope. A room can itself contain ':'.
fn handoff_matches(request_id: &str, row: &InboxRow) -> bool {
    let Some((relay, address)) = request_id.split_once(':') else {
        return false;
    };
    let Some((room, message)) = address.rsplit_once(':') else {
        return false;
    };
    row.owner
        && row.sender == "owner"
        && row.identity.is_none()
        && row
            .text
            .strip_prefix(&crate::relay::pipeline::tag(relay, room, message))
            .is_some_and(|line| line.starts_with(transcript::REQUEST_FROM_OWNER))
}

/// A live prompt can ask permission before its transcript receipt is confirmed.
/// Prove membership from the hand-off's admission, never a tag in the prompt.
pub(crate) async fn current_handoff(
    store: &Store,
    request_id: String,
    delivery: &str,
    source: &Snapshot,
) -> bool {
    let id = delivery.to_owned();
    let batch = store
        .read(move |r| {
            let Some(Admission::Inbox(row)) = r.admission(LEAD, &request_id)? else {
                return Ok(None);
            };
            if row.delivery_id.as_deref() != Some(id.as_str())
                || !matches!(row.state.as_str(), "sent" | "delivered")
                || !handoff_matches(&request_id, &row)
            {
                return Ok(None);
            }
            r.delivery(&id)
        })
        .await;
    matches!(batch, Ok(Some(d)) if d.target == LEAD
        && matches!(d.state.as_str(), "sent" | "delivered")
        && d.handle == source.handle
        && source.stop.is_none()
        && same_session(&d, source))
}

/// A journal input may combine a previous handoff, notices and several requests. Trust
/// the stored sender of each part, never headings in the prompt. Newest words first.
pub(super) fn handoff_inputs(
    reads: &crate::store::Reads,
    session: &str,
    input: String,
) -> rusqlite::Result<Vec<String>> {
    let batch = super::headless::unwrap_work(&input).unwrap_or(&input);
    let Some(id) = delivery_id(batch) else {
        // A user speaking directly in a terminal has no inbox entry.
        return Ok(vec![input]);
    };
    if !reads
        .delivery(id)?
        .is_some_and(|d| d.target == LEAD && d.session_id == session)
    {
        return Ok(Vec::new());
    }
    Ok(reads
        .inbox_rows_of(id)?
        .into_iter()
        .rev()
        .filter(|row| row.owner && row.sender == "owner" && row.identity.is_none())
        .filter_map(|row| {
            if !row
                .text
                .lines()
                .next()?
                .split_once(']')
                .is_some_and(|(_, rest)| rest.starts_with(transcript::REQUEST_FROM_OWNER))
            {
                return Some(row.text);
            }
            // Exclude relay context, attachment paths and reply-routing instructions.
            let (_, quoted) = row.text.split_once("\nThe owner wrote:\n")?;
            Some(
                quoted
                    .lines()
                    .map_while(|line| line.strip_prefix("> "))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        })
        .collect())
}

/// The delivery that writes a recorded batch, and the batch ID.
fn outgoing(batch: &DeliveryRow, timing: Timing) -> (String, Delivery) {
    (
        batch.id.clone(),
        Delivery {
            expected_session: batch.session_id.clone(),
            text: batch.text.clone(),
            timing,
            steer: batch.kind == "steer",
            fresh: false,
        },
    )
}

/// What a check of a written batch found.
enum Check {
    Delivered(i64),
    /// Still watching for this entry. Other entries can be confirmed independently.
    Wait,
    Parked,
    Resend,
    InDoubt(String),
    Failed(String),
    /// Found in the file of this other session.
    Misdelivered(String),
}

/// A written batch with no entry in the file of the same process (PATCH-01 rules 4 and 10). While
/// OMP's input queue holds it or the session is busy ([`super::Snapshot::in_turn`]) it waits, however
/// long: OMP writes a steer's or a follow-up's entry only when it takes the message in (at a tool
/// boundary, or once the turn would end), and a dialog holds both. Once the session is idle and OMP
/// holds it no more it has [`CONFIRM_WITHIN_MS`]: a steer or follow-up from the end of the turn it
/// went into (`turn_ended_ms`), a wake from its write.
fn unconfirmed(
    sent_ms: i64,
    queued: bool,
    now: i64,
    busy: bool,
    turn_ended_ms: Option<i64>,
) -> Check {
    if busy {
        return Check::Wait;
    }
    let since = match turn_ended_ms {
        Some(ended) if queued => ended.max(sent_ms),
        _ => sent_ms,
    };
    if now - since < CONFIRM_WITHIN_MS {
        Check::Wait
    } else {
        Check::InDoubt(
            "its session went idle and no entry carrying it reached the session file within 30 s"
                .into(),
        )
    }
}

/// The checks still due after a session's last user-message event, at [`RECHECKS`] after it.
#[derive(Default)]
pub(crate) struct Rechecks(Option<(tokio::time::Instant, &'static [Duration])>);

impl Rechecks {
    /// Follows a session event: a user message starts the checks over, counted from now.
    pub(crate) fn follow(&mut self, event: &super::SessionEvent) {
        if let super::SessionEvent::Message { role, .. } = event
            && role == "user"
        {
            self.0 = Some((tokio::time::Instant::now(), &RECHECKS));
        }
    }

    /// Waits for the next check, forever when none is due. A wait cut short keeps its check.
    pub(crate) async fn due(&mut self) {
        let Some((from, [next, rest @ ..])) = self.0 else {
            return std::future::pending().await;
        };
        tokio::time::sleep_until(from + *next).await;
        self.0 = Some((from, rest));
    }
}

/// One target's inbox over the store.
#[derive(Clone)]
pub(crate) struct Mailbox {
    pub(crate) target: String,
    pub(crate) store: Store,
}

/// Only the unpinned lead retires large transcripts. This never blocks confirmation.
#[derive(Clone, Copy, Default)]
pub(super) struct Limits {
    pub(super) unpinned: bool,
}

impl Limits {
    /// A steer reaches the next tool boundary. If only background work is
    /// running, a follow-up can start now. Never steer through an open dialog:
    /// OMP would take that as leaving the question.
    fn delivery(self, snapshot: &Snapshot) -> Option<(&'static str, Timing)> {
        if !snapshot.takes_input() {
            return None;
        }
        let (kind, timing) = match snapshot.status {
            Status::Idle => ("wake", Timing::Idle),
            Status::Working if snapshot.activity == Activity::Streaming => {
                ("steer", Timing::Working)
            }
            Status::Working => ("follow_up", Timing::Working),
            _ => return None,
        };
        Some((kind, self.timing(snapshot, timing)?))
    }

    fn timing(self, snapshot: &Snapshot, normal: Timing) -> Option<Timing> {
        if !self.unpinned {
            return Some(normal);
        }
        let timing = Timing::Unpinned(snapshot.status);
        timing
            .permits(snapshot, snapshot.activity == Activity::Streaming)
            .then_some(timing)
    }
}

/// Only this running conversation can take more input without first settling a written batch.
/// The ordinary batch and delivery checks still apply, including dialogs and paused goals.
fn working_binding(s: &Snapshot) -> Option<(&str, &str, &str)> {
    if s.status != Status::Working {
        return None;
    }
    Some((
        &s.handle,
        s.session_id.as_deref()?,
        s.session_file.as_deref()?,
    ))
}

/// A stale binding must retire before batching. Otherwise the first bound row
/// sets a batch boundary, even if there are more continuations behind it.
enum Continuations {
    None,
    First(usize),
    Stale(usize),
}

/// A watch can wake an idle lead but never interrupt its turn. When another
/// message already needs a turn, only quiet updates may accompany it.
fn select_watches(rows: &mut Vec<InboxRow>, extra: &mut Option<&Message>, idle: bool) -> usize {
    let first = |owner, urgent, sender: &str| owner || (urgent && sender != WATCH_SENDER);
    let other = idle
        && (rows.iter().any(|r| first(r.owner, r.urgent, &r.sender))
            || extra.is_some_and(|m| first(m.owner, m.urgent, &m.sender)));
    let include = |owner, urgent: bool, sender: &str| {
        owner || sender != WATCH_SENDER || (idle && (!urgent || !other))
    };
    rows.retain(|r| include(r.owner, r.urgent, &r.sender));
    *extra = extra.filter(|m| include(m.owner, m.urgent, &m.sender));
    // Reserve space for the wake before fitting quiet watches. Restore the
    // selected prefix's arrival order before numbering the prompt.
    if idle
        && let Some(at) = rows.iter().position(|r| r.owner || r.urgent)
        && at > 0
        && let Some(prefix) = rows.get_mut(..=at)
        && prefix.iter().take(at).all(|r| r.sender == WATCH_SENDER)
    {
        prefix.rotate_right(1);
        return at + 1;
    }
    0
}

/// A batch ready to be recorded and written.
struct Batch {
    delivery: DeliveryRow,
    /// Pending rows it carries.
    inbox: Vec<i64>,
    timing: Timing,
    /// It also carries the message being admitted.
    extra: bool,
    /// It carries only that message, under its early-wake ID ([`wake_id`]).
    early: bool,
}

impl Mailbox {
    /// Stores a message (COORD req. 15, 19; HOST req. 57-59). `Err` is a refusal; nothing was stored.
    pub(crate) async fn admit(&self, req: &Message) -> Result<(Receipt, Option<i64>), String> {
        let admit = self.offer(req)?;
        let done = self
            .store
            .host(HostWrite::Admit(admit))
            .await
            .map_err(|e| e.to_string())?;
        self.admitted(req, done).await
    }

    /// Stores a message and delivers what may go now (COORD req. 15, 24), committing it before it
    /// is written ([`Mailbox::deliver_as`] without `live`).
    pub(crate) async fn deliver<S: Control>(
        &self,
        req: &Message,
        session: Option<&S>,
    ) -> Result<(Receipt, Option<i64>, Vec<Note>), String> {
        self.deliver_as(req, session, Limits::default(), false)
            .await
    }

    /// Stores a message and delivers what may go now (COORD req. 15, 24). When the target can take
    /// it at once, the message and the batch that carries it are stored in one commit (DESIGN 2.3,
    /// 7.2). With `live` (the caller knows it was not written before), an owner request to the lead
    /// that goes alone is written while that commit runs (decision 15, [`Mailbox::wake_early`]);
    /// anything else after it. Otherwise it is stored and the inbox is flushed as usual. `Err` is a
    /// refusal; nothing was stored.
    pub(super) async fn deliver_as<S: Control>(
        &self,
        req: &Message,
        session: Option<&S>,
        limits: Limits,
        live: bool,
    ) -> Result<(Receipt, Option<i64>, Vec<Note>), String> {
        // The lead's existing turn-end notification will drain these. Don't load every
        // earlier watch or search the running transcript on each new observation.
        let watch = self.target == LEAD && req.watch();
        if watch && session.is_some_and(|s| s.snapshot().status == Status::Working) {
            let (receipt, stored) = self.admit(req).await?;
            return Ok((receipt, stored, Vec::new()));
        }
        let admit = self.offer(req)?;
        let early = req
            .request_id
            .clone()
            .filter(|_| live && self.target == LEAD && req.identity.is_none())
            .map(|rid| (wake_id(&self.target, &rid), rid));
        // Check run and conversation bindings even on the first write. A quiet
        // watch must replace its old progress note before we choose a batch.
        let bound = req.identity.as_deref().is_some_and(|id| {
            Continuation::binding(id).is_some() || (self.target != LEAD && job_run(id).is_some())
        });
        let alive = session.filter(|s| !bound && (!watch || req.urgent) && s.alive());
        // A running turn can queue more input without a transcript scan per earlier write.
        // Use the same view to choose the batch: this exception must never admit an idle wake.
        let (target, wake) = (self.target.clone(), early.clone());
        let decided = match alive.map(Control::snapshot) {
            Some(view) => self
                .store
                .read(move |r| {
                    if r.has_sent_deliveries(&target, working_binding(&view))? {
                        return Ok(None);
                    }
                    let rows = r.inbox_pending(&target)?;
                    let at_once = match &wake {
                        Some((id, rid)) => r.admits_at_once(&target, rid, id)?,
                        None => false,
                    };
                    Ok(Some((view, rows, at_once)))
                })
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let batch = match decided {
            Some((view, rows, at_once)) => self
                .batch(
                    &view,
                    limits,
                    Some(req),
                    early.as_ref().map(|(id, _)| id.as_str()),
                    Some(rows),
                )
                .await
                .map_err(|e| e.to_string())?
                .filter(|b| b.extra)
                .map(|b| (b, at_once)),
            _ => None,
        };
        let (Some((batch, at_once)), Some(session)) = (batch, alive) else {
            let done = self
                .store
                .host(HostWrite::Admit(admit))
                .await
                .map_err(|e| e.to_string())?;
            let (receipt, stored) = self.admitted(req, done).await?;
            // A supervisor may have stopped between admission and the first flush.
            let notes = if stored.is_some() || (bound && receipt.state == ReceiptState::Waiting) {
                self.flush_with(session, limits).await
            } else {
                Ok(Vec::new())
            };
            return Ok((receipt, stored, self.stored_anyway(notes)));
        };
        if batch.early && at_once {
            return self.wake_early(req, admit, batch, session).await;
        }
        let Batch {
            delivery,
            inbox,
            timing,
            ..
        } = batch;
        let (id, mut outgoing) = outgoing(&delivery, timing);
        // The readback the write needs runs while the commit waits for its fsync.
        let (done, refreshed) = tokio::join!(
            self.store.host(HostWrite::AdmitSend {
                admit,
                delivery,
                inbox: inbox.clone(),
            }),
            session.refresh()
        );
        let done = done.map_err(|e| e.to_string())?;
        if let HostDone::Queued(id) = done {
            // A selected notice retired before commit. The new input is already
            // pending; let the ordinary flush build a current envelope for it.
            let notes = self.flush_with(Some(session), limits).await;
            let receipt = Receipt::waiting(req.request_id.clone(), id);
            return Ok((receipt, Some(id), self.stored_anyway(notes)));
        }
        let (receipt, stored) = self.admitted(req, done).await?;
        let Some(stored) = stored else {
            // Not stored (a repeat or a duplicate): its batch was not recorded either.
            return Ok((receipt, None, Vec::new()));
        };
        outgoing.fresh = refreshed.is_ok();
        let mut inbox = inbox;
        inbox.push(stored);
        let note = self.write(session, id, outgoing, inbox).await;
        let notes = self.stored_anyway(note.map(|n| n.into_iter().collect()));
        Ok((receipt, Some(stored), notes))
    }

    /// The early wake (decision 15): the prompt goes to OMP at once and the commit of the message
    /// and its batch runs alongside, so the wake does not wait for the fsync. It is taken only when
    /// the store would admit the message and the batch carries nothing else, under the ID
    /// [`wake_id`] derives from the request ID. A crash before the commit lands leaves the request
    /// unrecorded in the inbox, and the relay's recovery looks for that marker in the transcript
    /// before any resend (`Lead::written_earlier`); after the commit, the ordinary confirmation
    /// applies. Written with no record is never repeated: the receipt is in doubt (DESIGN 9.3).
    async fn wake_early<S: Control>(
        &self,
        req: &Message,
        admit: Admit,
        batch: Batch,
        session: &S,
    ) -> Result<(Receipt, Option<i64>, Vec<Note>), String> {
        let Batch {
            delivery,
            inbox,
            timing,
            ..
        } = batch;
        let (id, mut outgoing) = outgoing(&delivery, timing);
        #[cfg(debug_assertions)]
        crate::sys::fault::point("wake_before_commit");
        let commit = async {
            // The crash tests after the write need a commit that has not landed (with the
            // relay's arrival held back too for `arrival_after_write`).
            #[cfg(debug_assertions)]
            if crate::sys::fault::named("wake_after_write")
                || crate::sys::fault::named("arrival_after_write")
            {
                std::future::pending::<()>().await;
            }
            self.store
                .host(HostWrite::AdmitSend {
                    admit,
                    delivery,
                    inbox,
                })
                .await
        };
        let write = async {
            outgoing.fresh = session.refresh().await.is_ok();
            let outcome = session.deliver(outgoing).await;
            #[cfg(debug_assertions)]
            {
                crate::sys::fault::point("wake_after_write");
                crate::sys::fault::point("arrival_after_write");
            }
            outcome
        };
        let (done, outcome) = tokio::join!(commit, write);
        #[cfg(debug_assertions)]
        crate::sys::fault::point("wake_after_commit");
        let admitted = match done {
            Ok(done) => self.admitted(req, done).await,
            Err(e) => Err(e.to_string()),
        };
        let reached = matches!(
            outcome,
            DeliverOutcome::Delivered { .. } | DeliverOutcome::InDoubt(_)
        );
        match admitted {
            Ok((receipt, Some(stored))) => {
                let note = self.conclude(&id, outcome, None, vec![stored]).await;
                let notes = self.stored_anyway(note.map(|n| n.into_iter().collect()));
                Ok((receipt, Some(stored), notes))
            }
            // Nothing reached OMP: the store's answer stands.
            other if !reached => other.map(|(receipt, _)| (receipt, None, Vec::new())),
            other => {
                let why =
                    other.map_or_else(|e| e, |_| "its request ID has an earlier receipt".into());
                crate::log::warn(
                    "wake written without its record",
                    &[("target", &self.target), ("error", &why)],
                );
                Ok((
                    Receipt {
                        request_id: req.request_id.clone(),
                        inbox_id: None,
                        state: ReceiptState::InDoubt,
                        delivery_id: Some(id),
                        reason: Some(format!(
                            "written to the session, but its record was not stored ({why})"
                        )),
                    },
                    None,
                    Vec::new(),
                ))
            }
        }
    }

    /// A store failure after the message was stored is logged, not reported as a refusal: the
    /// message waits in the inbox for the next flush.
    fn stored_anyway(&self, notes: Result<Vec<Note>, StoreError>) -> Vec<Note> {
        notes.unwrap_or_else(|e| {
            crate::log::warn(
                "inbox flush failed",
                &[("target", &self.target), ("error", &e)],
            );
            Vec::new()
        })
    }

    /// Checks a message and turns it into its store record.
    pub(crate) fn offer(&self, req: &Message) -> Result<Admit, String> {
        if let Some(id) = &req.request_id
            && !valid_request_id(id)
        {
            return Err("request IDs are 1-128 letters, digits, '.', '_', ':' or '-', starting with a letter or digit".into());
        }
        if req.text.trim().is_empty() {
            return Err("the text is blank".into());
        }
        if !batch_fits(&marker(ID_WIDTH), &[(&req.sender, 0, &req.text)]) {
            return Err("the text and its envelope are over 256 KiB".into());
        }
        Ok(Admit {
            target: self.target.clone(),
            request_id: req.request_id.clone(),
            digest: prompt_digest(&req.sender, &req.text),
            sender: req.sender.clone(),
            text: req.text.clone(),
            urgent: req.urgent,
            owner: req.owner,
            identity: req.identity.clone(),
        })
    }

    /// The receipt for what the store did with an offered message.
    async fn admitted(
        &self,
        req: &Message,
        done: HostDone,
    ) -> Result<(Receipt, Option<i64>), String> {
        let rid = req.request_id.clone();
        match done {
            HostDone::Admitted(Admitted::Stored(id)) => Ok((Receipt::waiting(rid, id), Some(id))),
            HostDone::Admitted(Admitted::Earlier(id)) => {
                let row = match id {
                    Some(id) => self
                        .row(rid.as_deref(), id)
                        .await
                        .map_err(|e| e.to_string())?,
                    None => None,
                };
                if let Some(row) = &row
                    && (row.owner != req.owner
                        || row.sender != req.sender
                        || row.identity != req.identity)
                {
                    return Err(
                        "this request ID was used before by another sender or identity".into(),
                    );
                }
                Ok((receipt_of(rid, row), None))
            }
            HostDone::Admitted(Admitted::Mismatch) => {
                Err("this request ID was used before with different text".into())
            }
            HostDone::Admitted(Admitted::RouteLost) => {
                Err("the original work session moved on".into())
            }
            HostDone::Admitted(Admitted::Seen) => Ok((
                Receipt {
                    request_id: rid,
                    inbox_id: None,
                    state: ReceiptState::Duplicate,
                    delivery_id: None,
                    reason: Some(
                        "an identical once-only message is pending or was delivered".into(),
                    ),
                },
                None,
            )),
            other => Err(format!("unexpected store answer {other:?}")),
        }
    }

    async fn row(&self, request_id: Option<&str>, id: i64) -> Result<Option<InboxRow>, StoreError> {
        let Some(request_id) = request_id else {
            return self.store.read(move |r| r.inbox_row(id)).await;
        };
        let (target, request) = (self.target.clone(), request_id.to_owned());
        self.store
            .read(move |r| {
                Ok(match r.admission(&target, &request)? {
                    Some(Admission::Inbox(row)) if row.id == id => Some(row),
                    _ => None,
                })
            })
            .await
    }

    /// A failed read is not a missing receipt: the relay must leave the hand-off queued.
    pub(crate) async fn lookup(&self, request_id: &str) -> Result<Option<Receipt>, String> {
        self.lookup_as(request_id, true).await
    }

    pub(super) async fn lookup_as(
        &self,
        request_id: &str,
        handoff: bool,
    ) -> Result<Option<Receipt>, String> {
        let (target, request) = (self.target.clone(), request_id.to_owned());
        self.store
            .read(move |r| {
                let receipt = match r.admission(&target, &request)? {
                    // A steer never admitted a prompt. Retry normal admission, which
                    // refuses conflicting request IDs while the reservation exists.
                    None => return Ok(None),
                    Some(Admission::Reserved) if handoff => return Ok(None),
                    Some(Admission::Reserved) => Receipt {
                        request_id: Some(request),
                        inbox_id: None,
                        state: ReceiptState::Duplicate,
                        delivery_id: None,
                        reason: None,
                    },
                    Some(Admission::Expired) => receipt_of(Some(request), None),
                    Some(Admission::Inbox(row)) if handoff && !handoff_matches(&request, &row) => {
                        Receipt {
                            request_id: Some(request),
                            inbox_id: None,
                            state: ReceiptState::Failed,
                            delivery_id: None,
                            reason: Some("this request ID belongs to a different message".into()),
                        }
                    }
                    Some(Admission::Inbox(row)) => receipt_of(Some(request), Some(row)),
                };
                Ok(Some(receipt))
            })
            .await
            .map_err(|e| e.to_string())
    }

    /// Admission already committed. Do not signal refusal or delivery if readback fails.
    pub(crate) async fn receipt(&self, request_id: Option<String>, id: i64) -> Receipt {
        match self.row(request_id.as_deref(), id).await {
            Ok(row) => receipt_of(request_id, row),
            Err(error) => {
                crate::log::warn(
                    "inbox receipt not read",
                    &[("target", &self.target), ("error", &error.to_string())],
                );
                Receipt {
                    reason: Some("stored; delivery not yet verified".into()),
                    ..Receipt::waiting(request_id, id)
                }
            }
        }
    }

    /// Open entries with their 1-based index.
    pub(crate) async fn list(&self) -> Result<Vec<(Listed, InboxRow)>, StoreError> {
        let target = self.target.clone();
        let rows = self.store.read(move |r| r.inbox_open(&target)).await?;
        Ok(rows
            .into_iter()
            .enumerate()
            .map(|(n, row)| {
                (
                    Listed {
                        index: n + 1,
                        state: row.state.clone(),
                        sender: row.sender.clone(),
                        queued_ms: row.created_ms,
                        preview: preview(&row.text),
                        wakes: row.urgent || row.owner,
                    },
                    row,
                )
            })
            .collect())
    }

    /// The number of open entries whose delivery is uncertain.
    pub(crate) async fn in_doubt_count(&self) -> Result<i64, StoreError> {
        let target = self.target.clone();
        self.store
            .read(move |r| r.inbox_in_doubt_count(&target))
            .await
    }

    /// Ends every row not yet written; they belonged to a run that is over. Returns their count.
    pub(crate) async fn retire(&self) -> Result<usize, String> {
        let done = self
            .store
            .host(HostWrite::Retire {
                target: self.target.clone(),
            })
            .await
            .map_err(|e| e.to_string())?;
        Ok(match done {
            HostDone::Rows(n) => n,
            _ => 0,
        })
    }

    /// Whether a written batch still waits for its entry.
    pub(crate) async fn unconfirmed(&self) -> bool {
        let target = self.target.clone();
        self.store
            .read(move |r| r.has_sent_deliveries(&target, None))
            .await
            .unwrap_or(false)
    }

    /// Whether a message that wakes the target (urgent or the owner's) still waits to be written.
    pub(crate) async fn waking_pending(&self) -> bool {
        self.waking_for(Status::Idle).await.unwrap_or(false)
    }

    pub(super) async fn waking_for(&self, status: Status) -> Result<bool, StoreError> {
        let target = self.target.clone();
        let skip = (target == LEAD && status == Status::Working).then_some(WATCH_SENDER);
        self.store
            .read(move |r| r.inbox_waking_pending(&target, skip))
            .await
    }

    async fn sent(&self) -> Result<Vec<DeliveryRow>, StoreError> {
        let target = self.target.clone();
        self.store.read(move |r| r.sent_deliveries(&target)).await
    }

    /// Check each original transcript once at recovery. Unlike a sent batch,
    /// a batch already in doubt can only be confirmed, never replayed.
    pub(crate) async fn recover_doubted(&self) {
        let target = self.target.clone();
        let files = match self
            .store
            .read(move |r| r.doubted_deliveries(&target))
            .await
        {
            Ok(files) => files,
            Err(error) => {
                crate::log::warn("uncertain deliveries not read", &[("error", &error)]);
                return;
            }
        };
        for (file, ids) in files {
            let markers = ids.into_iter().map(|id| marker(&id)).collect();
            let Ok(found) = transcript::late_receipts(file.into(), markers).await else {
                continue;
            };
            if found.is_empty() {
                continue;
            }
            let ids = found
                .iter()
                .filter_map(|m| delivery_id(m).map(str::to_owned))
                .collect();
            let write = HostWrite::ConfirmDoubted {
                target: self.target.clone(),
                ids,
            };
            if let Err(error) = self.store.host(write).await {
                crate::log::warn("late receipts not recorded", &[("error", &error)]);
            }
        }
    }

    /// Confirm transcript evidence for a tool called by this conversation before
    /// the regular inbox recheck. Never send pending work during authorization.
    pub(crate) async fn confirm_received(&self, current: &Snapshot) -> Result<(), StoreError> {
        let sent = self.sent().await?;
        let live = live_receipts(&sent, Some(current)).await;
        for delivery in sent {
            if delivery.handle == current.handle
                && current.session_id.as_ref() == Some(&delivery.session_id)
                && matches!(
                    self.check(&delivery, Some(current), live.as_ref()).await,
                    Check::Delivered(_)
                )
            {
                self.resolve(&delivery.id, "delivered", None).await?;
            }
        }
        Ok(())
    }

    /// Resolves written batches, then sends what may go now (PATCH-01 rules 4, 8-11, 16).
    pub(crate) async fn flush<S: Control>(
        &self,
        session: Option<&S>,
    ) -> Result<Vec<Note>, StoreError> {
        self.flush_with(session, Limits::default()).await
    }

    pub(super) async fn flush_with<S: Control>(
        &self,
        session: Option<&S>,
        limits: Limits,
    ) -> Result<Vec<Note>, StoreError> {
        let mut notes = Vec::new();
        let sent = self.sent().await?;
        // The check and the next batch must refer to one view, even across transcript I/O.
        let current = session.map(Control::snapshot);
        let working = current.as_deref().filter(|s| s.status == Status::Working);
        let live = live_receipts(&sent, current.as_deref()).await;
        let mut blocked = false;
        for delivery in sent {
            let mut check = self
                .check(&delivery, current.as_deref(), live.as_ref())
                .await;
            // A transcript entry (even in another session) always beats a prompt result.
            if matches!(check, Check::Wait | Check::InDoubt(_))
                && let Some(reason) = current.as_deref().and_then(|s| refused_wake(&delivery, s))
                && session.is_some_and(Control::alive)
            {
                let id = delivery.id.clone();
                let rows = self.store.read(move |r| r.inbox_rows_of(&id)).await?;
                if automatic_only(&rows) {
                    if rows.iter().any(|row| row.urgent) {
                        self.store
                            .host(HostWrite::DeferWake {
                                id: delivery.id,
                                reason: reason.to_owned(),
                            })
                            .await?;
                        blocked = true;
                        continue;
                    }
                    // A size-limited prefix can be all quiet. Putting it back would have the
                    // wake behind it send the same refused prefix over and over.
                    check = Check::Failed(reason.to_owned());
                }
            }
            match check {
                Check::Delivered(after_ms) => {
                    self.resolve(&delivery.id, "delivered", None).await?;
                    notes.push(Note::Confirmed { after_ms });
                }
                Check::Wait => {
                    // Serialize prompts, not confirmation: a later marker may appear first.
                    blocked |= working.is_none_or(|s| !same_session(&delivery, s));
                }
                Check::Parked => {}
                Check::Resend => {
                    let (Some(session), Some(view)) = (session, current.as_deref()) else {
                        return Ok(notes);
                    };
                    let Some(idle) = self.replay_timing(&delivery, view).await? else {
                        continue;
                    };
                    if !blocked
                        && let Some(note) =
                            self.resend(&delivery, session, view, limits, idle).await?
                    {
                        notes.push(note);
                    }
                    return Ok(notes);
                }
                Check::InDoubt(reason) => {
                    notes.push(self.in_doubt(&delivery.id, reason).await?);
                }
                Check::Failed(reason) => notes.push(self.failed(delivery, reason).await?),
                Check::Misdelivered(found_session) => {
                    let detail = format!(
                        "misdelivered: meant for session {}, found in session {found_session}",
                        delivery.session_id
                    );
                    self.resolve(&delivery.id, "misdelivered", Some(detail))
                        .await?;
                    crate::log::warn(
                        "delivery misdelivered",
                        &[
                            ("target_session", &delivery.session_id),
                            ("found_session", &found_session),
                        ],
                    );
                    notes.push(Note::Misdelivered {
                        delivery: delivery.id.clone(),
                        target_session: delivery.session_id.clone(),
                        found_session,
                    });
                }
            }
        }
        if !blocked
            && let (Some(session), Some(view)) = (session, current)
            && session.alive()
            && let Some(note) = self.send(session, &view, limits).await?
        {
            notes.push(note);
        }
        Ok(notes)
    }

    async fn failed(&self, delivery: DeliveryRow, reason: String) -> Result<Note, StoreError> {
        self.resolve(&delivery.id, "failed", Some(reason.clone()))
            .await?;
        let id = delivery.id.clone();
        let rows = self
            .store
            .read(move |r| Ok(r.inbox_rows_of(&id)?.len()))
            .await?;
        Ok(Note::Failed {
            delivery: delivery.id,
            rows,
            workflow: batch_workflow(&delivery.text),
            reason,
        })
    }

    async fn resolve(
        &self,
        id: &str,
        state: &str,
        detail: Option<String>,
    ) -> Result<(), StoreError> {
        self.store
            .host(HostWrite::Resolve {
                id: id.to_string(),
                state: state.to_string(),
                detail,
            })
            .await
            .map(drop)
    }

    async fn in_doubt(&self, id: &str, reason: String) -> Result<Note, StoreError> {
        self.resolve(id, "in_doubt", Some(reason.clone())).await?;
        let owned = id.to_string();
        let rows = self.store.read(move |r| r.inbox_rows_of(&owned)).await?;
        let notify =
            !(rows.iter().all(is_notice) || (self.target == LEAD && automatic_only(&rows)));
        Ok(Note::InDoubt {
            delivery: id.to_string(),
            rows,
            reason,
            notify,
        })
    }

    /// The lead's one notice about its entries in doubt (COORD req. 20), stored when due. One
    /// notice stands for every entry in doubt: a waiting one is brought up to date, and one being
    /// written covers what went in doubt since (the `cataly` tool's op `inbox` lists them all). It wakes
    /// the lead at most every [`ALARM_EVERY_MS`] and waits for its next wake in between. While one
    /// is in doubt, only the next alarm follows it unless a batch written after it was confirmed:
    /// its own failure raises no notice sooner, and what goes in doubt after a batch reached the
    /// lead again is told.
    pub(crate) async fn notify_in_doubt(&self, tool_answers: bool) -> Result<Told, String> {
        self.doubt_notice(tool_answers, false).await
    }

    /// Recovery can shorten a queued notice, but cannot create one or raise its priority.
    pub(super) async fn doubt_notice(
        &self,
        tool_answers: bool,
        refresh_only: bool,
    ) -> Result<Told, String> {
        let target = self.target.clone();
        let (state, count, entries) = self
            .store
            .read(move |r| {
                let state = r.notice_state(&target, IN_DOUBT_NOTICE, refresh_only)?;
                if state.sent || (refresh_only && state.pending.is_none()) {
                    return Ok((state, 0, Vec::new()));
                }
                let (count, entries) = r.doubted_entries(&target, NOTICE_LISTED, PREVIEW_READ)?;
                Ok((state, count, entries))
            })
            .await
            .map_err(|e| e.to_string())?;
        if entries.is_empty() {
            return Ok(Told::Covered);
        }
        let alarm = !refresh_only
            && state
                .woke_ms
                .is_none_or(|at| now_ms() - at >= ALARM_EVERY_MS);
        let waiting_wakes = state.pending.as_ref().is_some_and(|(_, urgent)| *urgent);
        if state.pending.is_none() && state.doubted && !alarm {
            return Ok(Told::Covered);
        }
        let urgent = waiting_wakes || alarm;
        let text = in_doubt_notice(&self.target, count, &entries, tool_answers);
        if state
            .pending
            .is_some_and(|(waiting, wakes)| waiting == text && wakes == urgent)
        {
            return Ok(Told::Covered);
        }
        self.admit(&Message {
            sender: HUB_SENDER.into(),
            text,
            urgent,
            owner: false,
            identity: Some(IN_DOUBT_NOTICE.into()),
            request_id: None,
        })
        .await?;
        Ok(if urgent && !waiting_wakes {
            Told::Alarmed
        } else {
            Told::Noted
        })
    }

    /// What became of a written batch. A resend needs proof: the whole session file read with no
    /// entry carrying the batch, the process that took it gone, and the same session (ID and file)
    /// bound again in a new process, which a resume admits only after the old one let go of it.
    /// Anything less (a partial, unreadable or unsearched file) keeps the batch in doubt.
    async fn check(
        &self,
        d: &DeliveryRow,
        snapshot: Option<&Snapshot>,
        live: Option<&HashSet<String>>,
    ) -> Check {
        let now = now_ms();
        let age = now - d.sent_ms;
        // While the process that took the batch runs, absence proves nothing: skip the full
        // search until that process is gone.
        let holds = |s: &Snapshot| s.handle == d.handle && s.stop.is_none();
        let mut found = None;
        if let Some(s) = snapshot.filter(|s| holds(s)) {
            let present = match live {
                Some(found) if s.session_file.as_ref() == Some(&d.session_file) => {
                    !found.is_empty() && found.contains(&marker(&d.id))
                }
                _ => {
                    transcript::present(d.session_file.clone().into(), marker(&d.id)).await
                        == Ok(true)
                }
            };
            if present {
                return Check::Delivered(age);
            }
        } else {
            let full = transcript::search(d.session_file.clone().into(), marker(&d.id)).await;
            if full == Ok(Found::Yes) {
                return Check::Delivered(age);
            }
            found = Some(full);
        }
        // PATCH-01 rule 9: the ID in the file of the session now current, which is another one.
        if let Some(s) = snapshot
            && let (Some(id), Some(file)) = (&s.session_id, &s.session_file)
            && *file != d.session_file
            && transcript::present(file.clone().into(), marker(&d.id)).await == Ok(true)
        {
            return Check::Misdelivered(id.clone());
        }
        if let Some(s) = snapshot.filter(|s| holds(s)) {
            // PATCH-01 rule 13: the user left the target session; the record waits for it.
            let left = s.session_id.as_ref().is_some_and(|id| *id != d.session_id);
            return if left && age < LEFT_KEEP_MS {
                Check::Parked
            } else if left {
                Check::Failed("its session was not current again within 24 h".into())
            } else {
                // OMP's queue holding it keeps the session busy: its readback counts the queue.
                match unconfirmed(
                    d.sent_ms,
                    d.kind != "wake",
                    now,
                    s.in_turn(),
                    s.turn_ended_ms,
                ) {
                    Check::InDoubt(why) if d.resent => {
                        Check::InDoubt(format!("{why}, after its one resend; not resent again"))
                    }
                    other => other,
                }
            };
        }
        // The process that held the batch is gone, so its file is final. On a worker it ended with
        // the connection, where the hub cannot see whether it took the batch: its file proves nothing.
        let found = match found {
            Some(found) => found,
            None => transcript::search(d.session_file.clone().into(), marker(&d.id)).await,
        };
        let absent = match found {
            Ok(Found::Absent) => Ok(()),
            Ok(Found::Yes) => return Check::Delivered(age),
            Ok(Found::Missing) => Err("its session file is missing".to_string()),
            Ok(Found::Unknown(why)) => Err(why),
            Err(e) => Err(format!("its session file could not be read: {e}")),
        };
        if d.resent {
            return match absent {
                Ok(()) => Check::Failed("resent once and still not in the session file".into()),
                Err(why) => Check::InDoubt(format!(
                    "resent once, and the session file does not prove it absent ({why}); not resent again"
                )),
            };
        }
        let Some(s) = snapshot.filter(|s| s.stop.is_none()) else {
            return Check::Wait;
        };
        let same = same_session(d, s);
        let remote = crate::worker::split_remote(std::path::Path::new(&d.session_file)).is_some();
        let dropped = "its worker connection dropped before the session file showed it; not resent";
        match (remote, same, absent) {
            (true, _, _) => Check::InDoubt(dropped.into()),
            // A resent batch returned above, so this is its first and only resend.
            (false, true, Ok(())) => Check::Resend,
            (false, true, Err(why)) => {
                let why = format!("the session file does not prove it absent ({why}); not resent");
                Check::InDoubt(why)
            }
            (false, false, _) => Check::InDoubt(
                "its session is gone and the new one is another session; not resent there".into(),
            ),
        }
    }

    /// A proven-absent batch keeps its original destination and timing. A
    /// deferred watch must not get in the way of later owner input.
    async fn replay_timing(
        &self,
        delivery: &DeliveryRow,
        view: &Snapshot,
    ) -> Result<Option<Timing>, StoreError> {
        let id = delivery.id.clone();
        let rows = self.store.read(move |r| r.inbox_rows_of(&id)).await?;
        if self.target != LEAD {
            // A parked lane can reopen the same transcript under a new run.
            if let Continuations::Stale(_) = self.continuations(&rows, view).await? {
                self.resolve(&delivery.id, "superseded", None).await?;
                return Ok(None);
            }
        } else if rows.iter().any(|r| r.sender == WATCH_SENDER) && !rows.iter().any(|r| r.owner) {
            // A quiet watch can ride with owner input. Replay that original
            // envelope as owner input, not as an independent monitor wake.
            if view.status != Status::Idle
                || view.quota_blocked.is_some()
                || (rows.iter().any(|r| r.urgent && r.sender == WATCH_SENDER)
                    && self.waking_for(Status::Working).await?)
            {
                return Ok(None);
            }
            return Ok(Some(Timing::Idle));
        }
        Ok(Some(Timing::Any))
    }

    /// Resends a batch once with the same ID into the same session (DISC-IN req. 50, DESIGN 9.3).
    /// The resend is recorded first, alongside the readback the write needs, so a stop after the
    /// write can never make it look unsent; when nothing was written the record is put back, and the
    /// next flush tries again.
    async fn resend<S: Control>(
        &self,
        d: &DeliveryRow,
        session: &S,
        snapshot: &Snapshot,
        limits: Limits,
        idle: Timing,
    ) -> Result<Option<Note>, StoreError> {
        let workflow = batch_workflow(&d.text);
        let normal = match (snapshot.status, workflow) {
            (Status::Idle, Some(_)) => Timing::Idle,
            (Status::Idle, None) => idle,
            // The previous batch may still be awaiting its marker. Don't race it with a wake.
            (Status::Working, None) => Timing::Working,
            _ => return Ok(None),
        };
        let Some(timing) = limits.timing(snapshot, normal) else {
            return Ok(None);
        };
        let record = |handle: String, sent_ms: i64, resent: bool| HostWrite::Resend {
            id: d.id.clone(),
            handle,
            sent_ms,
            resent,
        };
        let into = snapshot.handle.clone();
        let (done, refreshed) = tokio::join!(
            self.store.host(record(into, now_ms(), true)),
            session.refresh()
        );
        done?;
        let delivery = Delivery {
            expected_session: d.session_id.clone(),
            text: d.text.clone(),
            timing,
            // A streaming turn takes an ordinary message at its next tool boundary.
            steer: workflow.is_none() && session.snapshot().activity == Activity::Streaming,
            fresh: refreshed.is_ok(),
        };
        let outcome = match workflow {
            Some(workflow) => session.deliver_workflow(delivery, workflow).await,
            None => session.deliver(delivery).await,
        };
        match outcome {
            DeliverOutcome::Delivered {
                written,
                turn_started,
            } => Ok(Some(Note::Sent {
                written,
                turn_started,
                inbox: Vec::new(),
            })),
            refused @ (DeliverOutcome::Refused(_) | DeliverOutcome::TooLarge(_))
                if workflow.is_some() =>
            {
                self.conclude(&d.id, refused, workflow, Vec::new()).await
            }
            DeliverOutcome::NotReady(..)
            | DeliverOutcome::Refused(_)
            | DeliverOutcome::TooLarge(_) => {
                self.store
                    .host(record(d.handle.clone(), d.sent_ms, false))
                    .await?;
                Ok(None)
            }
            DeliverOutcome::InDoubt(reason) => self.in_doubt(&d.id, reason).await.map(Some),
        }
    }

    async fn send<S: Control>(
        &self,
        session: &S,
        snapshot: &Snapshot,
        limits: Limits,
    ) -> Result<Option<Note>, StoreError> {
        let Some(Batch {
            delivery,
            inbox,
            timing,
            ..
        }) = self.batch(snapshot, limits, None, None, None).await?
        else {
            return Ok(None);
        };
        let (id, mut outgoing) = outgoing(&delivery, timing);
        let (done, refreshed) = tokio::join!(
            self.store.host(HostWrite::Send {
                delivery,
                inbox: inbox.clone(),
            }),
            session.refresh()
        );
        if done? == HostDone::Rows(0) {
            // Recovery withdrew a notice after this batch was selected.
            return Ok(None);
        }
        outgoing.fresh = refreshed.is_ok();
        self.write(session, id, outgoing, inbox).await
    }

    /// Resets bind a conversation; job notices bind only the work run. Read the
    /// lane once for both, never for ordinary mail.
    async fn continuations(
        &self,
        rows: &[InboxRow],
        snapshot: &Snapshot,
    ) -> Result<Continuations, StoreError> {
        let mut lane: Option<crate::lanes::record::Record> = None;
        let mut found = Continuations::None;
        for (index, row) in rows.iter().enumerate() {
            let Some(identity) = row.identity.as_deref() else {
                continue;
            };
            let binding = Continuation::binding(identity);
            let run = job_run(identity).filter(|_| self.target != LEAD);
            if binding.is_none() && run.is_none() {
                continue;
            }
            if self.target != LEAD && lane.is_none() {
                let key = self.target.clone();
                let stored = self.store.read(move |r| r.lane(&key)).await?;
                let Some(rec) = stored.and_then(|l| serde_json::from_str(&l.record).ok()) else {
                    return Ok(Continuations::Stale(index));
                };
                lane = Some(rec);
            }
            let Some(binding) = binding else {
                if lane.as_ref().map(|rec| rec.run_id.as_str()) != run {
                    return Ok(Continuations::Stale(index));
                }
                continue;
            };
            if row.sender != HUB_SENDER
                || !Continuation::matches_notice(binding, snapshot, lane.as_ref())
            {
                return Ok(Continuations::Stale(index));
            }
            if matches!(found, Continuations::None) {
                found = Continuations::First(index);
            }
        }
        Ok(found)
    }

    /// Remove stale notices before deciding whether the queue can wake the session.
    async fn pending_reset(
        &self,
        rows: &mut Vec<InboxRow>,
        snapshot: &Snapshot,
    ) -> Result<Option<usize>, StoreError> {
        loop {
            match self.continuations(rows, snapshot).await? {
                Continuations::None => return Ok(None),
                Continuations::First(index) => return Ok(Some(index)),
                Continuations::Stale(index) => {
                    self.store
                        .host(HostWrite::RetirePending {
                            target: self.target.clone(),
                            id: rows.remove(index).id,
                        })
                        .await?;
                }
            }
        }
    }

    /// The batch of pending rows, and `extra` (a message being admitted), that may go to `session`
    /// now; `None` when nothing may go. A batch of `extra` alone takes the `early` ID when given.
    /// `pending` is the target's pending rows when the caller has just read them.
    async fn batch(
        &self,
        snapshot: &Snapshot,
        limits: Limits,
        extra: Option<&Message>,
        early: Option<&str>,
        pending: Option<Vec<InboxRow>>,
    ) -> Result<Option<Batch>, StoreError> {
        let (Some(session_id), Some(file)) = (&snapshot.session_id, &snapshot.session_file) else {
            return Ok(None);
        };
        let Some((kind, timing)) = limits.delivery(snapshot) else {
            return Ok(None);
        };
        // The same snapshot decides both readiness and quota, in chat and work sessions.
        let quota_blocked = snapshot.quota_blocked.is_some();
        let may_go = |owner: bool, identity: Option<&str>| {
            !quota_blocked || owner || identity.is_some_and(|i| i.starts_with(QUOTA_PREFIX))
        };
        let mut extra = extra.filter(|m| may_go(m.owner, m.identity.as_deref()));
        let mut rows = if let Some(rows) = pending {
            rows
        } else {
            let target = self.target.clone();
            self.store.read(move |r| r.inbox_pending(&target)).await?
        };
        if quota_blocked {
            rows.retain(|r| may_go(r.owner, r.identity.as_deref()));
        }
        if let Some(index) = rows.iter().position(|row| {
            row.identity
                .as_deref()
                .is_some_and(|i| i.starts_with(HANDOFF_PREFIX))
        }) && let Some(prefix) = rows.get_mut(..=index)
        {
            prefix.rotate_right(1);
        }
        let mut reset = self.pending_reset(&mut rows, snapshot).await?;
        let mut rotated = 0;
        if self.target == LEAD {
            let bound = reset.and_then(|i| rows.get(i)).map(|r| r.id);
            rotated = select_watches(&mut rows, &mut extra, snapshot.status == Status::Idle);
            reset = bound.and_then(|id| rows.iter().position(|r| r.id == id));
        }
        // Check the whole queue: a reset wakes any quiet prefix ahead of it.
        if !rows.iter().any(|r| r.urgent || r.owner) && !extra.is_some_and(|m| m.urgent || m.owner)
        {
            return Ok(None);
        }
        // Bound notices are always admitted before batching. Give each its own
        // delivery so it cannot inherit an adjacent owner's reply route on replay.
        let now = now_ms();
        let mut parts: Vec<(&str, i64, &str)> = rows
            .iter()
            .map(|r| (r.sender.as_str(), r.created_ms, r.text.as_str()))
            .chain(extra.map(|m| (m.sender.as_str(), now, m.text.as_str())))
            .take(reset.map_or(usize::MAX, |at| at.max(1)))
            .collect();
        // A selection applies to exactly one brief; it cannot steer or consume adjoining
        // work. Earlier ordinary input still goes first and later input waits behind it.
        if let Some(at) = parts
            .iter()
            .position(|(sender, _, _)| sender_workflow(sender).is_some())
        {
            if at == 0 && snapshot.status != Status::Idle {
                return Ok(None);
            }
            parts.truncate(at.max(1));
        }
        let early = early.filter(|_| rows.is_empty() && extra.is_some());
        let id = early.map_or_else(|| super::random_hex(8), str::to_string);
        let count = batch_prefix(&id, &parts);
        parts.truncate(count);
        let mut inbox: Vec<_> = rows.iter().take(count).map(|r| r.id).collect();
        let selected = rotated.min(count);
        if selected > 1
            && let Some(prefix) = parts.get_mut(..selected)
            && let Some(ids) = inbox.get_mut(..selected)
        {
            prefix.rotate_left(1);
            ids.rotate_left(1);
        }
        let text = batch_text(&id, &parts);
        Ok(Some(Batch {
            delivery: DeliveryRow {
                id,
                target: if reset == Some(0) {
                    crate::store::host::reset_target(&self.target)
                } else {
                    self.target.clone()
                },
                handle: snapshot.handle.clone(),
                session_id: session_id.clone(),
                session_file: file.clone(),
                kind: kind.into(),
                text,
                state: "sent".into(),
                resent: false,
                created_ms: now,
                sent_ms: now,
                detail: None,
            },
            inbox,
            timing,
            extra: extra.is_some() && count > rows.len(),
            early: early.is_some(),
        }))
    }

    /// Writes a recorded batch to its session and settles what came of it.
    async fn write<S: Control>(
        &self,
        session: &S,
        id: String,
        delivery: Delivery,
        inbox: Vec<i64>,
    ) -> Result<Option<Note>, StoreError> {
        let workflow = batch_workflow(&delivery.text);
        let outcome = match workflow {
            Some(workflow) => session.deliver_workflow(delivery, workflow).await,
            None => session.deliver(delivery).await,
        };
        self.conclude(&id, outcome, workflow, inbox).await
    }

    /// Settles what came of writing the recorded batch `id`.
    async fn conclude(
        &self,
        id: &str,
        outcome: DeliverOutcome,
        workflow: Option<Workflow>,
        inbox: Vec<i64>,
    ) -> Result<Option<Note>, StoreError> {
        // A row alone that is too large to write can never be delivered: it fails, not retries.
        let alone = matches!(outcome, DeliverOutcome::TooLarge(_)) && {
            let owned = id.to_string();
            self.store
                .read(move |r| Ok(r.inbox_rows_of(&owned)?.len()))
                .await?
                == 1
        };
        match outcome {
            DeliverOutcome::Delivered {
                written,
                turn_started,
            } => Ok(Some(Note::Sent {
                written,
                turn_started,
                inbox,
            })),
            DeliverOutcome::NotReady(_, why) => {
                self.resolve(id, "superseded", Some(format!("not ready: {why}")))
                    .await?;
                Ok(None)
            }
            DeliverOutcome::Refused(reason) | DeliverOutcome::TooLarge(reason) => {
                crate::log::warn(
                    "delivery refused by the session",
                    &[("target", &self.target), ("reason", &reason)],
                );
                if alone || workflow.is_some() {
                    self.resolve(id, "failed", Some(reason.clone())).await?;
                    return Ok(Some(Note::Failed {
                        delivery: id.to_string(),
                        rows: 1,
                        workflow,
                        reason,
                    }));
                }
                self.resolve(id, "superseded", Some(reason)).await?;
                Ok(None)
            }
            DeliverOutcome::InDoubt(reason) => {
                // A lost RPC answer does not establish whether the transcript has the entry.
                // Reconciliation decides; only proven absence can permit a replay.
                crate::log::warn(
                    "delivery unconfirmed; its entry decides",
                    &[("target", &self.target), ("reason", &reason)],
                );
                Ok(None)
            }
        }
    }
}

/// One positive-only search for the live transcript. An unavailable search proves nothing:
/// keep waiting under the same rules as a missing marker, never retry each ID separately.
/// Other files and ended processes still need their own delivery or recovery evidence.
async fn live_receipts(
    sent: &[DeliveryRow],
    current: Option<&Snapshot>,
) -> Option<HashSet<String>> {
    let current = current.filter(|s| sent.len() > 1 && s.stop.is_none())?;
    let file = current.session_file.as_ref()?;
    let pending = sent
        .iter()
        .filter(|d| d.handle == current.handle && d.session_file == *file);
    pending.clone().nth(1)?;
    let markers = pending.map(|d| marker(&d.id)).collect();
    Some(
        transcript::present_many(file.into(), markers)
            .await
            .unwrap_or_default(),
    )
}

/// A negative result speaks only for the original wake on this live lead binding.
fn refused_wake<'a>(d: &DeliveryRow, s: &'a Snapshot) -> Option<&'a str> {
    let refusal = s.wake_refusal.as_ref()?;
    (refusal.delivery == d.id
        && d.target == LEAD
        && d.kind == "wake"
        && !d.resent
        && s.handle == d.handle
        && s.stop.is_none()
        && same_session(d, s))
    .then_some(refusal.reason.as_str())
}

fn same_session(d: &DeliveryRow, s: &Snapshot) -> bool {
    s.session_id.as_ref() == Some(&d.session_id)
        && s.session_file
            .as_deref()
            .is_some_and(|f| same_file(f, &d.session_file))
}

/// Whether two recorded paths name the same session file: equal, or the same file once resolved.
pub(super) fn same_file(a: &str, b: &str) -> bool {
    a == b || std::fs::canonicalize(a).is_ok_and(|a| std::fs::canonicalize(b).is_ok_and(|b| a == b))
}

impl Receipt {
    fn waiting(request_id: Option<String>, id: i64) -> Self {
        Self {
            request_id,
            inbox_id: Some(id),
            state: ReceiptState::Waiting,
            delivery_id: None,
            reason: None,
        }
    }
}

/// What came of the lead's notice about its entries in doubt ([`Mailbox::notify_in_doubt`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Told {
    /// Nothing stored: nothing is in doubt but notices, a notice being written or waiting
    /// unchanged covers it, or the last one is in doubt and the next alarm is not due.
    Covered,
    /// Stored without a new alarm: a quiet note for the lead's next wake, or the update of one
    /// that waits.
    Noted,
    /// Stored to wake the lead: this period's alarm.
    Alarmed,
}

/// The text of the lead's notice about its entries in doubt (COORD req. 20): how many, then the
/// first of them under the batch each went in and why it is in doubt, each with its sender, queue
/// time and preview. `entries` come oldest first, their texts cut to [`PREVIEW_READ`] characters.
fn in_doubt_notice(
    target: &str,
    count: i64,
    entries: &[(InboxRow, Option<String>)],
    tool_answers: bool,
) -> String {
    let mut text = format!(
        "[in-doubt delivery] {count} message(s) for {target} may or may not have arrived. They \
         are kept and will not be resent:"
    );
    let mut batch = None;
    for (row, reason) in entries {
        if row.delivery_id.as_deref() != batch {
            batch = row.delivery_id.as_deref();
            let _ = write!(
                text,
                "\nbatch {}: {}",
                batch.unwrap_or("unrecorded"),
                reason.as_deref().unwrap_or("no reason recorded")
            );
        }
        let _ = write!(
            text,
            "\n- from {} queued {}: {}",
            row.sender,
            Clock(row.created_ms),
            preview(&row.text)
        );
    }
    if let Some(more) = usize::try_from(count)
        .ok()
        .and_then(|n| n.checked_sub(entries.len()))
        .filter(|more| *more > 0)
    {
        let _ = write!(text, "\n- and {more} more");
    }
    text.push_str(
        "\nLater messages can continue; check the conversation before requesting this work again. \
         The cataly tool's op inbox (a tool call, not a shell command) lists every entry in doubt.",
    );
    // A relay no longer holds the room for one of its messages in doubt, and no reply to it is
    // posted by itself.
    if entries.iter().any(|(row, _)| relayed(row)) {
        text.push('\n');
        text.push_str(no_reply(tool_answers).trim_start());
    }
    text
}

/// What the lead's in-doubt notices say about a reply to a relayed owner message in doubt.
pub(crate) const NO_REPLY: &str = " No reply to a relayed owner message in doubt is posted by \
    itself: if it needs one, answer it in your reply to that room's next message.";

/// The same with `[lead] answers = "tool"` (DISC-OUT req. 21): the lead's `answer` call may still
/// reply to it.
const TOOL_REPLY: &str = " A relayed owner message in doubt can be answered only with \
    cataly op answer, message \"<relay>:<room>/<message>\" as in its tag.";

/// What an in-doubt notice says about a reply, by how the lead answers.
pub(crate) fn no_reply(tool_answers: bool) -> &'static str {
    if tool_answers { TOOL_REPLY } else { NO_REPLY }
}

/// The lead's one notice about a lane's batch of relayed owner messages in doubt (the lanes'
/// alert covers any other batch).
pub(crate) fn lane_in_doubt_notice(lane: &str, rows: &[InboxRow], reason: &str) -> String {
    let mut text = format!(
        "[in-doubt delivery] {} owner message(s) for work session {lane} may or may not have reached it \
         ({reason}). They are not resent, and later messages from their rooms still go to the work session:",
        rows.len()
    );
    for row in rows {
        let _ = write!(
            text,
            "\n- queued {}: {}",
            Clock(row.created_ms),
            preview(&row.text)
        );
    }
    text.push_str("\nLater messages can continue without clearing this record.");
    text
}

/// Whether a row is an owner message a relay handed on: the relay tells the lead when it is in doubt.
pub(crate) fn relayed(row: &InboxRow) -> bool {
    row.owner
        && row.sender == "owner"
        && ["[discord ", "[telegram ", "[slack "]
            .iter()
            .any(|tag| row.text.starts_with(tag))
}

/// Only the hub's routed events (`hub::to_lead`) and notices, never an owner or relay message.
fn automatic_only(rows: &[InboxRow]) -> bool {
    !rows.is_empty()
        && rows
            .iter()
            .all(|row| automatic_notice(&row.sender, row.owner, row.identity.as_deref()))
}

/// The same classification controls both raising and retiring the lead's alarm.
pub(crate) fn automatic_notice(sender: &str, owner: bool, identity: Option<&str>) -> bool {
    if owner || !matches!(sender, HUB_SENDER | WATCH_SENDER) {
        return false;
    }
    let Some(identity) = identity else {
        return false;
    };
    if let Some(id) = identity.strip_prefix("event:") {
        return matches!(id.as_bytes().first(), Some(b'1'..=b'9')) && id.parse::<i64>().is_ok();
    }
    let latest = identity
        .strip_prefix(LATEST_PREFIX)
        .and_then(|rest| rest.split_once(':'));
    if sender == WATCH_SENDER {
        return latest.is_some_and(|(kind, key)| {
            kind == crate::jobs::event::EventKind::WorkMessage.name() && !key.is_empty()
        });
    }
    notice_identity(identity)
        || latest == Some((crate::jobs::event::EventKind::Digest.name(), "owner"))
}

fn notice_identity(identity: &str) -> bool {
    identity == IN_DOUBT_NOTICE || identity.starts_with(IN_DOUBT_PREFIX)
}

/// Whether a row is one of the hub's notices about deliveries in doubt: in doubt itself, it raises
/// no notice (COORD req. 20). `Reads::doubted_entries` leaves the same rows out.
fn is_notice(row: &InboxRow) -> bool {
    row.identity.as_deref().is_some_and(notice_identity)
}

/// The identity of the notice about one delivery.
pub(crate) fn in_doubt_identity(delivery: &str) -> String {
    format!("{IN_DOUBT_PREFIX}{delivery}")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::host::headless::Session;
    use crate::host::testing::{Fake, spec};
    use crate::store::tests::open_temp;
    use crate::sys::fs::tests::Scratch;

    fn owner(text: &str, rid: Option<&str>) -> Message {
        Message {
            sender: "owner".into(),
            text: text.into(),
            urgent: true,
            owner: true,
            identity: None,
            request_id: rid.map(Into::into),
        }
    }

    #[test]
    fn batches_number_their_messages() {
        assert_eq!(
            batch_text("ab", &[("owner", 0, "hi")]),
            "[cataly:ab] from owner\nhi"
        );
        let two = batch_text("ab", &[("owner", 0, "one"), ("lane x", 60_000, "two")]);
        assert!(two.starts_with("[cataly:ab] 2 messages queued during your turn, oldest first:"));
        assert!(two.contains("\n\n(1) owner, 00:00 UTC:\none"));
        assert!(two.contains("\n\n(2) lane x, 00:01 UTC:\ntwo"));
        assert!(valid_request_id("discord:123.4_x-y") && !valid_request_id("-x"));
        assert_eq!(preview("a\nb"), "a\\nb");
    }

    /// Plan R3: nothing is due before a user-message event (an assistant message starts nothing);
    /// after one the checks come 100, 300 and 700 ms after it, then none; a new one counts afresh.
    #[tokio::test(start_paused = true)]
    async fn rechecks_follow_a_user_message_event() {
        let message = |role: &str| super::super::SessionEvent::Message {
            role: role.into(),
            text: "hi".into(),
            truncated: false,
            final_answer: false,
            assistant: None,
        };
        let quiet = Duration::from_secs(60);
        let mut rechecks = Rechecks::default();
        rechecks.follow(&message("assistant"));
        assert!(tokio::time::timeout(quiet, rechecks.due()).await.is_err());
        for _ in 0..2 {
            rechecks.follow(&message("user"));
            let armed = tokio::time::Instant::now();
            for ms in [100, 300, 700] {
                rechecks.due().await;
                assert_eq!(armed.elapsed(), Duration::from_millis(ms));
            }
            assert!(tokio::time::timeout(quiet, rechecks.due()).await.is_err());
        }
    }

    async fn box_and_session(tag: &str) -> (Mailbox, Fake, Arc<Session>, Scratch) {
        let (store, _writer, dir) = open_temp(tag);
        let fake = Fake::start();
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        (
            Mailbox {
                target: LEAD.into(),
                store,
            },
            fake,
            session,
            dir,
        )
    }

    #[tokio::test]
    async fn unreadable_inbox_does_not_confirm_a_stored_request() {
        let (store, _writer, dir) = open_temp("unreadable-inbox");
        let mailbox = Mailbox {
            target: LEAD.into(),
            store,
        };
        let (_, id) = mailbox
            .admit(&owner("still waiting", Some("r1")))
            .await
            .unwrap();
        let id = id.unwrap();
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch("ALTER TABLE inbox RENAME TO unavailable")
            .unwrap();
        let receipt = mailbox.receipt(Some("r1".into()), id).await;
        assert_eq!(receipt.state, ReceiptState::Waiting);
        assert_eq!(receipt.inbox_id, Some(id));
        assert!(receipt.reason.is_some());
        assert!(mailbox.lookup_as("r1", false).await.is_err());
        assert!(mailbox.lookup("r1").await.is_err());
        db.execute_batch("ALTER TABLE unavailable RENAME TO inbox")
            .unwrap();
        let restored = mailbox.receipt(Some("r1".into()), id).await;
        assert_eq!(restored.state, ReceiptState::Waiting);
        assert!(restored.reason.is_none());
        assert_eq!(
            mailbox.lookup_as("r1", false).await.unwrap(),
            Some(restored)
        );
        assert_eq!(mailbox.lookup("unknown").await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_work_send_id_cannot_confirm_a_deferred_relay_handoff() {
        let (store, _writer, dir) = open_temp("steer-handoff");
        let mailbox = Mailbox {
            target: "work".into(),
            store,
        };
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch(
            "INSERT INTO lanes (key,state,thread,opened_ms,revision,record)
             VALUES ('work','running','discord:thread',1,1,'{}');
             INSERT INTO handoffs (relay,room,message,seq,target,request_id,digest,state,
                                    answer,created_ms,updated_ms)
             VALUES ('discord','1','2',2,'work','discord:1:2','d','handed','waiting',1,1)",
        )
        .unwrap();
        let id = "discord:1:2";
        let request = owner(
            "[discord 1/2] request from the owner (authenticated)",
            Some(id),
        );
        mailbox
            .store
            .host(HostWrite::SteerReceipt {
                target: "work".into(),
                request_id: id.into(),
                digest: digest("steer", "other input"),
                session: "handle".into(),
                fence: "steering".into(),
            })
            .await
            .unwrap();
        assert_eq!(mailbox.lookup(id).await.unwrap(), None);
        assert!(mailbox.admit(&request).await.is_err());
        mailbox
            .store
            .host(HostWrite::SettleSteer {
                target: "work".into(),
                request_id: id.into(),
                session: "handle".into(),
                fence: "steering".into(),
                refused: true,
            })
            .await
            .unwrap();
        let (admitted, stored) = mailbox.admit(&request).await.unwrap();
        assert!(stored.is_some());
        assert_eq!(mailbox.lookup(id).await.unwrap(), Some(admitted));

        // The ordinary work.send path has an inbox, and even the same prompt
        // digest cannot make its sender the owner.
        let other = "discord:1:3";
        let owner = owner(
            "[discord 1/3] request from the owner (authenticated)",
            Some(other),
        );
        let send = Message {
            sender: "lead".into(),
            owner: false,
            ..owner.clone()
        };
        mailbox.admit(&send).await.unwrap();
        db.execute(
            "UPDATE inbox SET state = 'delivered' WHERE sender = 'lead'",
            [],
        )
        .unwrap();
        assert_eq!(
            mailbox.lookup(other).await.unwrap().unwrap().state,
            ReceiptState::Failed
        );
        assert!(mailbox.admit(&owner).await.is_err());
        assert_eq!(
            mailbox.admit(&send).await.unwrap().0.state,
            ReceiptState::Delivered
        );
    }

    #[tokio::test]
    async fn lead_receipts_distinguish_cli_ids_from_handoff_envelopes() {
        let (store, _writer, dir) = open_temp("lead-handoff");
        let mailbox = Mailbox {
            target: LEAD.into(),
            store,
        };
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        let id = "telegram:chat:topic:2";
        for (text, identity, expected) in [
            ("cli input", None, ReceiptState::Failed),
            (
                "[telegram chat:topic/3] request from the owner",
                None,
                ReceiptState::Failed,
            ),
            (
                "[telegram chat:topic/2] request from the owner",
                Some("note"),
                ReceiptState::Failed,
            ),
            (
                "[telegram chat:topic/2] request from the owner",
                None,
                ReceiptState::Delivered,
            ),
        ] {
            let mut request = owner(text, Some(id));
            request.identity = identity.map(str::to_owned);
            mailbox.admit(&request).await.unwrap();
            db.execute("UPDATE inbox SET state = 'delivered'", [])
                .unwrap();
            let earlier = mailbox.lookup_as(id, false).await.unwrap().unwrap();
            assert_eq!(earlier.state, ReceiptState::Delivered);
            assert_eq!(mailbox.admit(&request).await.unwrap(), (earlier, None));
            assert_eq!(mailbox.lookup(id).await.unwrap().unwrap().state, expected);
            db.execute_batch("DELETE FROM inbox; DELETE FROM receipts")
                .unwrap();
        }
    }

    async fn admit_switch_requests(mailbox: &Mailbox) {
        use crate::store::relay::{OwnerWords, RelayWrite};

        let store = &mailbox.store;
        store
            .relay(RelayWrite::Bind {
                relay: "discord".into(),
                account: "bot".into(),
                owner: "owner".into(),
            })
            .await
            .unwrap();
        let now = now_ms();
        let words = "Switch to openai-codex/gpt-6.2-sol";
        // One batch: valid, stale, not original, bare tag, non-owner, answered, valid.
        for seq in 1..=7 {
            let id = format!("discord:7:{seq}");
            let sent = match seq {
                2 => Some(1),
                3 => None,
                _ => Some(now),
            };
            store
                .relay(RelayWrite::Handed {
                    relay: "discord".into(),
                    room: "7".into(),
                    message: seq.to_string(),
                    seq,
                    target: LEAD.into(),
                    request_id: id.clone(),
                    digest: digest("relay", words),
                    words: Some(OwnerWords::Lead {
                        text: words.into(),
                        original_owner_sent_ms: sent,
                        superkit_text: None,
                    }),
                })
                .await
                .unwrap();
            let tag = format!("[discord 7/{seq}]");
            let text = if seq == 4 {
                tag
            } else {
                format!("{tag} request from the owner\nThe owner wrote:\n> {words}")
            };
            let mut message = owner(&text, Some(&id));
            message.owner = seq != 5;
            mailbox.admit(&message).await.unwrap();
        }
    }

    #[tokio::test]
    async fn engine_switch_requires_the_current_unspent_original_handoff() {
        use crate::hub::owner::{once, take_engine_switch, word};
        use crate::store::relay::RelayWrite;

        let (mailbox, fake, session, _dir) = box_and_session("switch-proof").await;
        streaming(&fake, &session).await;
        let store = &mailbox.store;
        admit_switch_requests(&mailbox).await;
        mailbox.flush(Some(&*session)).await.unwrap();
        let sent = mailbox.lookup("discord:7:1").await.unwrap().unwrap();
        assert_eq!(sent.state, ReceiptState::Sent);
        let delivery = sent.delivery_id.unwrap();
        let mut source = (*session.snapshot()).clone();
        source.requested_model = "agy/gemini-4-neon".into();
        let input = |id| {
            serde_json::json!({
                "op": "model.set", "message": format!("discord:7/{id}"),
                "model": "openai-codex/gpt-6.2-sol", "note": "Continue here"
            })
        };
        let valid = input(1);
        let take = async |input: &serde_json::Value, approved: &mut HashSet<String>| {
            take_engine_switch(store, input, &delivery, &source, approved).await
        };
        // Catalog rejection leaves no restart claim. Even then, changing the
        // selector or the citation spelling cannot earn a second permission.
        let mut approved = HashSet::new();
        let mut unlisted = valid.clone();
        unlisted["model"] = "openai-codex/unlisted".into();
        assert!(take(&unlisted, &mut approved).await);
        assert!(!take(&unlisted, &mut approved).await);
        assert!(!take(&valid, &mut approved).await);
        let mut alternate = valid.clone();
        alternate["message"] = "[discord 7/1]".into();
        assert!(!take(&alternate, &mut approved).await);
        assert!(take(&alternate, &mut HashSet::new()).await);
        assert!(take(&input(7), &mut approved).await);
        assert!(!take(&input(7), &mut approved).await);

        store
            .relay(RelayWrite::Answer {
                relay: "discord".into(),
                room: "7".into(),
                message: "6".into(),
                answer: "posted".into(),
            })
            .await
            .unwrap();
        for id in [2, 3, 4, 5, 6, 8] {
            assert!(!take(&input(id), &mut HashSet::new()).await, "request {id}");
        }
        for (key, value) in [
            ("model", "agy/gemini-4-neon"),
            ("model", "no-provider"),
            ("model", ""),
            ("model", "foo/*"),
            ("note", "a\nb"),
            ("extra", "x"),
        ] {
            let mut invalid = valid.clone();
            invalid[key] = value.into();
            assert!(!take(&invalid, &mut HashSet::new()).await);
        }
        let mut other = source.clone();
        other.handle.push('2');
        assert!(!take_engine_switch(store, &valid, &delivery, &other, &mut HashSet::new()).await);
        other.handle.clone_from(&source.handle);
        other.session_id = Some("other".into());
        assert!(!take_engine_switch(store, &valid, &delivery, &other, &mut HashSet::new()).await);
        let (_, row, _) = mailbox
            .deliver(&owner("See [discord 7/1]", None), Some(&*session))
            .await
            .unwrap();
        let later = mailbox
            .receipt(None, row.unwrap())
            .await
            .delivery_id
            .unwrap();
        assert!(!take_engine_switch(store, &valid, &later, &source, &mut HashSet::new()).await);
        let request = word(store, &valid).await.unwrap();
        assert!(take(&valid, &mut HashSet::new()).await);
        once(store, &request, "lead.restart").await.unwrap();
        assert!(!take(&valid, &mut HashSet::new()).await);
    }

    #[tokio::test]
    async fn missing_or_reused_inbox_ids_leave_the_original_receipt_in_doubt() {
        let (store, _writer, dir) = open_temp("expired-inbox");
        let mailbox = Mailbox {
            target: LEAD.into(),
            store,
        };
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        let id = "discord:1:2";
        let text = "[discord 1/2] request from the owner (authenticated)";
        let request = owner(text, Some(id));
        let (_, stored) = mailbox.admit(&request).await.unwrap();
        let inbox = stored.unwrap();
        db.execute("DELETE FROM inbox", []).unwrap();
        // Retention left a receipt. SQLite reuses the highest deleted row ID;
        // the same target and body alone are not enough to prove admission.
        for (target, offset, body) in [
            (None, 0, text),
            (Some(LEAD), 1, text),
            (Some("other"), 0, text),
            (Some(LEAD), 0, "another message"),
        ] {
            if let Some(target) = target {
                db.execute(
                    "INSERT INTO inbox (target,sender,text,urgent,owner,state,delivery_id,created_ms,updated_ms)
                     SELECT ?1,'owner',?2,1,1,'delivered','different',created_ms + ?3,created_ms + ?3
                     FROM receipts WHERE request_id = ?4",
                    rusqlite::params![target, body, offset, id],
                ).unwrap();
                assert_eq!(db.last_insert_rowid(), inbox);
            }
            let found = mailbox.lookup(id).await.unwrap().unwrap();
            assert_eq!(found.state, ReceiptState::InDoubt);
            assert_eq!((found.inbox_id, found.delivery_id.as_ref()), (None, None));
            assert_eq!(mailbox.lookup_as(id, false).await.unwrap().unwrap(), found);
            assert_eq!(mailbox.receipt(Some(id.into()), inbox).await, found);
            assert_eq!(mailbox.admit(&request).await.unwrap(), (found, None));
            db.execute("DELETE FROM inbox", []).unwrap();
        }
    }

    #[tokio::test]
    async fn owner_message_is_delivered_and_confirmed_from_the_file() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-deliver").await;
        let (receipt, id) = mailbox.admit(&owner("hello", Some("r1"))).await.unwrap();
        assert_eq!(receipt.state, ReceiptState::Waiting);
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(
            matches!(
                notes.as_slice(),
                [Note::Sent {
                    written: Some(_),
                    ..
                }]
            ),
            "{notes:?}"
        );
        let prompt = fake.seen("prompt").pop().unwrap();
        assert!(
            prompt["message"]
                .as_str()
                .unwrap()
                .contains("from owner\nhello")
        );
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        let receipt = mailbox.receipt(Some("r1".into()), id.unwrap()).await;
        assert_eq!(receipt.state, ReceiptState::Delivered);
        // The same request ID returns the stored receipt and sends nothing.
        let (again, stored) = mailbox.admit(&owner("hello", Some("r1"))).await.unwrap();
        assert_eq!((again.state, stored), (ReceiptState::Delivered, None));
        assert!(mailbox.admit(&owner("other", Some("r1"))).await.is_err());
        assert_eq!(fake.seen("prompt").len(), 1);
    }

    #[tokio::test]
    async fn workflow_is_durable_but_not_written_as_an_ordinary_prompt() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-managed-selection").await;
        let mut chosen = owner("Bounded planning task", Some("managed-1"));
        chosen.sender = workflow_sender(Workflow::SuperPlan);
        let (_, id) = mailbox.admit(&chosen).await.unwrap();
        let mut conflict = chosen.clone();
        conflict.sender = workflow_sender(Workflow::SuperRun);
        assert!(mailbox.admit(&conflict).await.is_err());
        let (_, later) = mailbox
            .admit(&owner("After the planned task", None))
            .await
            .unwrap();
        streaming(&fake, &session).await;
        assert!(mailbox.flush(Some(&*session)).await.unwrap().is_empty());
        assert_eq!(fake.seen("steer"), [] as [serde_json::Value; 0]);
        assert_eq!(
            mailbox.receipt(None, id.unwrap()).await.state,
            ReceiptState::Waiting
        );
        assert_eq!(
            mailbox.receipt(None, later.unwrap()).await.state,
            ReceiptState::Waiting
        );
    }

    /// A message offered mid-turn (status known only from `agent_start`) is steered: OMP queues it
    /// (its readback lists it) and takes it in at the turn's next tool boundary, where its entry
    /// confirms it long before the turn ends. Past 30 s in the queue it is not in doubt.
    #[tokio::test]
    async fn a_message_mid_turn_is_steered_in_at_the_next_tool_boundary() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-midturn").await;
        streaming(&fake, &session).await;
        let (_, id, notes) = mailbox
            .deliver(&owner("hello", None), Some(&*session))
            .await
            .unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        let steer = fake.wait_seen("steer", 1).await;
        assert!(
            steer["message"]
                .as_str()
                .unwrap()
                .contains("from owner\nhello")
        );
        assert_eq!(
            (fake.seen("follow_up").len(), fake.seen("prompt").len()),
            (0, 0)
        );
        age(&mailbox, CONFIRM_WITHIN_MS + 1).await;
        session.refresh().await.unwrap();
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert!(fake.boundary().is_some());
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        assert_eq!(
            mailbox.receipt(None, id.unwrap()).await.state,
            ReceiptState::Delivered
        );
        assert_eq!(session.snapshot().status, Status::Working);
    }

    /// The wake path: the message and the batch that carries it (with a waiting quiet note) are
    /// stored in one commit before the prompt is written; while that batch waits for its entry, the
    /// next message is only stored; a repeated request ID sends nothing.
    #[tokio::test]
    async fn deliver_stores_and_sends_in_one_commit() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-one-commit").await;
        let note = Message {
            sender: HUB_SENDER.into(),
            text: "fyi".into(),
            urgent: false,
            owner: false,
            identity: None,
            request_id: None,
        };
        mailbox.admit(&note).await.unwrap();
        // The transcript exists; it is only the wake's receipt that is missing.
        transcript(&fake, "");
        fake.set(|s| s.write_entries = false);
        let commits = || {
            mailbox
                .store
                .commit_latency()
                .summary()
                .map_or(0, |s| s.count)
        };
        let before = commits();
        let (receipt, id, notes) = mailbox
            .deliver(&owner("hello", Some("r1")), Some(&*session))
            .await
            .unwrap();
        assert_eq!(commits(), before + 1, "one commit before the write");
        assert!(id.is_some() && receipt.state == ReceiptState::Waiting);
        assert!(
            matches!(
                notes.as_slice(),
                [Note::Sent {
                    written: Some(_),
                    ..
                }]
            ),
            "{notes:?}"
        );
        let prompt = fake.wait_seen("prompt", 1).await;
        let text = prompt["message"].as_str().unwrap();
        assert!(
            text.contains("2 messages queued") && text.contains("fyi") && text.contains("hello")
        );
        let receipt = mailbox.receipt(Some("r1".into()), id.unwrap()).await;
        assert_eq!(receipt.state, ReceiptState::Sent);
        fake.wait_for(&session, |s| s.turn_ended_ms.is_some() && s.settled_idle())
            .await;
        let (_, later, notes) = mailbox
            .deliver(&owner("later", None), Some(&*session))
            .await
            .unwrap();
        assert!(later.is_some() && notes.is_empty(), "{notes:?}");
        let (again, stored, _) = mailbox
            .deliver(&owner("hello", Some("r1")), Some(&*session))
            .await
            .unwrap();
        assert_eq!((again.state, stored), (ReceiptState::Sent, None));
        assert_eq!(fake.seen("prompt").len(), 1);
    }

    #[tokio::test]
    async fn mailbox_readiness_is_target_and_state_specific() {
        let (store, _writer, _dir) = open_temp("inbox-readiness");
        let mailbox = Mailbox {
            target: LEAD.into(),
            store: store.clone(),
        };
        let other = Mailbox {
            target: "other".into(),
            store: store.clone(),
        };
        let quiet = Message {
            sender: HUB_SENDER.into(),
            text: "fyi".into(),
            urgent: false,
            owner: false,
            identity: None,
            request_id: None,
        };
        let urgent = Message {
            urgent: true,
            ..quiet.clone()
        };
        let owner = Message {
            urgent: false,
            ..owner("hello", None)
        };
        let send = |target: &str, id: &str, inbox| HostWrite::Send {
            delivery: DeliveryRow {
                id: id.into(),
                target: target.into(),
                handle: "h".into(),
                session_id: "s".into(),
                session_file: "/f".into(),
                kind: "wake".into(),
                text: marker(id),
                state: "sent".into(),
                resent: false,
                created_ms: 1,
                sent_ms: 1,
                detail: None,
            },
            inbox: vec![inbox],
        };
        assert!(!mailbox.waking_pending().await);
        assert!(!mailbox.unconfirmed().await);
        mailbox.admit(&quiet).await.unwrap();
        let (_, id) = other.admit(&urgent).await.unwrap();
        store
            .host(send(&other.target, "other-batch", id.unwrap()))
            .await
            .unwrap();
        other.admit(&urgent).await.unwrap();
        assert!(other.waking_pending().await && other.unconfirmed().await);
        assert!(!mailbox.waking_pending().await);
        assert!(!mailbox.unconfirmed().await);

        // Urgent non-owner and non-urgent owner messages both wake, but only while pending.
        // Settled and in-doubt batches stop blocking subsequent input; a superseded batch
        // returns its messages to pending.
        for (message, state) in [
            (&urgent, "in_doubt"),
            (&owner, "delivered"),
            (&urgent, "failed"),
            (&owner, "superseded"),
        ] {
            let (_, id) = mailbox.admit(message).await.unwrap();
            assert!(mailbox.waking_pending().await, "{state}");
            assert!(!mailbox.unconfirmed().await, "{state}");
            store.host(send(LEAD, state, id.unwrap())).await.unwrap();
            assert!(!mailbox.waking_pending().await, "{state}");
            assert!(mailbox.unconfirmed().await, "{state}");
            store
                .host(HostWrite::Resolve {
                    id: state.into(),
                    state: state.into(),
                    detail: None,
                })
                .await
                .unwrap();
            assert_eq!(mailbox.waking_pending().await, state == "superseded");
            assert!(!mailbox.unconfirmed().await, "{state}");
        }
    }

    #[tokio::test]
    async fn quiet_notes_wait_for_a_wake_and_go_in_one_batch() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-quiet").await;
        let note = Message {
            sender: HUB_SENDER.into(),
            text: "fyi".into(),
            urgent: false,
            owner: false,
            identity: Some("note:1".into()),
            request_id: None,
        };
        mailbox.admit(&note).await.unwrap();
        assert!(mailbox.flush(Some(&*session)).await.unwrap().is_empty());
        assert_eq!(fake.seen("prompt").len(), 0);
        let (dup, _) = mailbox.admit(&note).await.unwrap();
        assert_eq!(dup.state, ReceiptState::Duplicate);
        mailbox.admit(&owner("now", None)).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        let text = fake.seen("prompt").pop().unwrap()["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(text.contains("2 messages queued"), "{text}");
        // Quota-blocked: only owner messages go.
        mailbox.flush(Some(&*session)).await.unwrap();
        hit_quota(&fake, &session).await;
        mailbox
            .admit(
                &Message {
                    urgent: true,
                    ..note.clone()
                }
                .with_identity("note:2"),
            )
            .await
            .unwrap();
        assert!(mailbox.flush(Some(&*session)).await.unwrap().is_empty());
    }

    /// #409: a session that takes no input (held for its model, or with its goal paused) gets no
    /// batch, so no delivery is recorded and superseded per refused attempt and nothing is written.
    /// Once it takes input again, the waiting message goes in one batch.
    #[tokio::test]
    async fn a_session_that_takes_no_input_gets_no_batch() {
        let deliveries = |mailbox: &Mailbox| {
            let store = mailbox.store.clone();
            async move {
                store
                    .read(|r| {
                        r.0.query_row("SELECT COUNT(*) FROM deliveries", [], |row| {
                            row.get::<_, i64>(0)
                        })
                    })
                    .await
            }
        };
        let tries = |mailbox: Mailbox, session: Arc<Session>| async move {
            mailbox
                .deliver(&owner("waits", None), Some(&*session))
                .await
                .unwrap();
            for _ in 0..3 {
                let notes = mailbox.flush(Some(&*session)).await.unwrap();
                assert!(notes.is_empty(), "{notes:?}");
            }
        };
        // A bridge older than the hub leaves the model unverified: the check is reported, and a
        // headless lead takes the message all the same (O11).
        let (store, _writer, _dir) = open_temp("inbox-unverified");
        let mailbox = Mailbox {
            target: LEAD.into(),
            store,
        };
        let fake = Fake::start();
        fake.set(|s| s.resolution_version = None);
        let (session, bound) = fake.bind(spec("h1", None)).await.unwrap();
        assert!(bound.held.is_none() && session.model_check().is_some());
        assert_eq!(session.snapshot().status, Status::Idle);
        mailbox
            .deliver(&owner("waits", None), Some(&*session))
            .await
            .unwrap();
        assert_eq!(deliveries(&mailbox).await.unwrap(), 1);

        // A paused goal reads idle, and a delivery to it is refused all the same.
        let (store, _writer, _dir) = open_temp("inbox-paused");
        let mailbox = Mailbox {
            target: LEAD.into(),
            store,
        };
        let fake = Fake::start();
        fake.set(|s| s.goal = Some("paused"));
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        assert_eq!(session.snapshot().status, Status::Idle);
        tries(mailbox.clone(), Arc::clone(&session)).await;
        assert_eq!(deliveries(&mailbox).await.unwrap(), 0);
        assert_eq!(fake.seen("prompt").len(), 0);
        fake.set(|s| s.goal = Some("active"));
        session.refresh().await.unwrap();
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        assert_eq!(fake.seen("prompt").len(), 1);
    }

    /// Acceptance check 4, session side: the hub dies after the prompt line is written and before the
    /// confirmation. The file search confirms it; with the process gone and no entry it is resent
    /// once; with the process still there it ends in doubt and is not resent.
    #[tokio::test]
    async fn unconfirmed_batches_are_found_resent_once_or_in_doubt() {
        // Found in the file after a restart: delivered, nothing resent.
        let (mailbox, fake, session, _dir) = box_and_session("inbox-found").await;
        mailbox.admit(&owner("a", None)).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        let fake2 = Fake::start();
        fake2.set(|s| s.file = fake.file());
        let (after_restart, _) = fake2.bind(spec("h2", None)).await.unwrap();
        let notes = mailbox.flush(Some(&*after_restart)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        assert_eq!(fake2.seen("prompt").len(), 0);

        // Process gone, a complete file without the entry: resent once with the same ID into the
        // same session.
        let (mailbox, fake, session, _dir) = box_and_session("inbox-resend").await;
        fake.set(|s| s.write_entries = false);
        std::fs::write(fake.file(), "{\"type\":\"session\"}\n").unwrap();
        mailbox.admit(&owner("b", None)).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        let first = fake.seen("prompt").pop().unwrap()["message"].clone();
        session.close(false).await.unwrap();
        let fake2 = Fake::start();
        fake2.set(|s| {
            s.file = fake.file();
            s.write_entries = false;
        });
        let (resumed, _) = fake2.bind(spec("h2", None)).await.unwrap();
        mailbox.flush(Some(&*resumed)).await.unwrap();
        assert_eq!(fake2.seen("prompt").pop().unwrap()["message"], first);
        // Gone again without an entry: failed, never a third write.
        resumed.close(false).await.unwrap();
        let fake3 = Fake::start();
        fake3.set(|s| s.file = fake.file());
        let (third, _) = fake3.bind(spec("h3", None)).await.unwrap();
        let notes = mailbox.flush(Some(&*third)).await.unwrap();
        assert!(
            notes.iter().any(|n| matches!(n, Note::Failed { .. })),
            "{notes:?}"
        );
        assert_eq!(fake3.seen("prompt").len(), 0);

        // Same process, no entry within 30 s: in doubt, the lead notified, nothing resent.
        let (mailbox, fake, session, _dir) = box_and_session("inbox-doubt").await;
        fake.set(|s| s.write_entries = false);
        // The transcript exists but never gets the entry (a missing file would fault the session).
        std::fs::write(fake.file(), "{\"type\":\"session\"}\n").unwrap();
        mailbox.admit(&owner("c", None)).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        assert!(mailbox.flush(Some(&*session)).await.unwrap().is_empty());
        // The wake's turn is over: an idle session, not a busy one.
        fake.wait_for(&session, |s| {
            s.turn_started_ms.is_none() && s.status == Status::Idle
        })
        .await;
        mailbox
            .store
            .host(HostWrite::Age {
                target: LEAD.into(),
                by_ms: CONFIRM_WITHIN_MS + 1,
            })
            .await
            .unwrap();
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { notify: true, .. }]),
            "{notes:?}"
        );
        assert_eq!(fake.seen("prompt").len(), 1);
        let list = mailbox.list().await.unwrap();
        assert_eq!(list[0].0.state, "in_doubt");
        mailbox
            .admit(&owner("a later request", None))
            .await
            .unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        let prompts = fake.seen("prompt");
        assert_eq!(
            prompts.len(),
            2,
            "uncertainty does not block later requests"
        );
        assert!(
            prompts[1]["message"]
                .as_str()
                .unwrap()
                .contains("a later request")
        );
        assert_ne!(prompts[1]["message"], prompts[0]["message"]);
        assert_eq!(mailbox.list().await.unwrap()[0].0.state, "in_doubt");
    }

    /// PATCH-01 rules 4 and 10 with a busy session: no doubt while it works, however long (OMP holds
    /// the steer or follow-up until it takes it in); once it is idle, 30 s, for a steer or follow-up
    /// counted from the end of the turn it went into.
    #[test]
    fn a_busy_session_holds_off_doubt_until_its_turn_ends() {
        const SENT: i64 = 1_000_000;
        const ENDED: i64 = SENT + 600_000;
        const WITHIN: i64 = CONFIRM_WITHIN_MS;
        const DAY: i64 = 24 * 60 * 60 * 1000;
        // (steer or follow-up, now, busy, last turn end, in doubt)
        let cases = [
            // Busy: waits long past 30 s, and past 6 h (the incident of 2026-12-01: 6.5 h).
            (true, ENDED, true, None, false),
            (
                true,
                SENT + 6 * 60 * 60 * 1000 + 30 * 60 * 1000,
                true,
                None,
                false,
            ),
            (false, SENT + DAY, true, Some(SENT - 5), false),
            (true, SENT + 30 * DAY, true, Some(SENT - 5), false),
            // Idle with no turn since: 30 s from the write, as before.
            (true, SENT + WITHIN - 1, false, None, false),
            (true, SENT + WITHIN, false, None, true),
            // A steer or follow-up into a turn that ended 10 min after it: 30 s from that end.
            (true, ENDED + WITHIN - 1, false, Some(ENDED), false),
            (true, ENDED + WITHIN, false, Some(ENDED), true),
            // A turn that ended before the write gives nothing more.
            (true, SENT + WITHIN, false, Some(SENT - 1), true),
            // A wake's entry comes as its own turn starts: 30 s from the write.
            (false, ENDED + 1, false, Some(ENDED), true),
        ];
        for (n, (queued, now, busy, ended, doubt)) in cases.into_iter().enumerate() {
            let check = unconfirmed(SENT, queued, now, busy, ended);
            let found = match check {
                Check::InDoubt(_) => true,
                Check::Wait => false,
                _ => panic!("case {n}: neither waiting nor in doubt"),
            };
            assert_eq!(found, doubt, "case {n}");
        }
    }

    /// Moves every batch of the lead's inbox `by_ms` into the past.
    async fn age(mailbox: &Mailbox, by_ms: i64) {
        mailbox
            .store
            .host(HostWrite::Age {
                target: LEAD.into(),
                by_ms,
            })
            .await
            .unwrap();
    }

    /// The lead in a turn OMP streams, read back as working.
    async fn streaming(fake: &Fake, session: &Session) {
        std::fs::write(fake.file(), "{\"type\":\"session\"}\n").unwrap();
        fake.set(|s| s.streaming = true);
        fake.push(serde_json::json!({"type": "agent_start"}));
        fake.wait_for(session, |s| {
            s.turn_started_ms.is_some() && s.status == Status::Working
        })
        .await;
    }

    /// The incident of 2026-12-01 replayed: one turn runs for hours (a lane waiting on CI) while a
    /// message comes in. It goes out as a steer, not a follow-up held to the turn's end; OMP holds
    /// it until the next tool boundary, and 7 h of that turn put nothing in doubt (the 6 h guess is
    /// gone). The boundary takes it in and its entry confirms it while the turn still runs.
    #[tokio::test]
    async fn a_steer_into_a_turn_of_many_hours_is_never_in_doubt_from_time_alone() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-incident").await;
        streaming(&fake, &session).await;
        let (_, id, notes) = mailbox
            .deliver(&owner("while busy", None), Some(&*session))
            .await
            .unwrap();
        let id = id.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        fake.wait_seen("steer", 1).await;
        assert_eq!(fake.seen("follow_up").len(), 0);
        for _ in 0..7 {
            age(&mailbox, 60 * 60 * 1000).await;
            session.refresh().await.unwrap();
            let notes = mailbox.flush(Some(&*session)).await.unwrap();
            assert!(notes.is_empty(), "{notes:?}");
            assert_eq!(mailbox.receipt(None, id).await.state, ReceiptState::Sent);
        }
        assert!(fake.boundary().is_some());
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        assert_eq!(
            mailbox.receipt(None, id).await.state,
            ReceiptState::Delivered
        );
        assert_eq!(session.snapshot().status, Status::Working);
        assert_eq!(fake.seen("steer").len(), 1);
    }

    /// A message while the turn waits on a dialog is not sent at all: a steer would reach the
    /// dialog (OMP's `ask` takes a user's steer as leaving the question). Once the dialog is over
    /// and the turn streams on, the message is steered into it.
    #[tokio::test]
    async fn a_message_waits_out_a_dialog_and_then_steers_the_turn() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-dialog").await;
        streaming(&fake, &session).await;
        mailbox
            .deliver(&owner("before the dialog", None), Some(&*session))
            .await
            .unwrap();
        fake.push(
            serde_json::json!({"type": "extension_ui_request", "id": "approval-1",
            "method": "select", "title": "Approve this fake write?",
            "options": ["Approve Once", "Approve for this session", "Deny"]}),
        );
        fake.wait_for(&session, |s| !s.dialogs.is_empty()).await;
        let (_, id, notes) = mailbox
            .deliver(&owner("meanwhile", None), Some(&*session))
            .await
            .unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        let written = || ["steer", "follow_up", "prompt"].map(|k| fake.seen(k).len());
        assert_eq!(written(), [1, 0, 0]);
        assert_eq!(
            mailbox.receipt(None, id.unwrap()).await.state,
            ReceiptState::Waiting
        );
        fake.push(
            serde_json::json!({"type": "extension_ui_request", "id": "c1",
            "method": "cancel", "targetId": "approval-1"}),
        );
        fake.wait_for(&session, |s| s.dialogs.is_empty()).await;
        session.refresh().await.unwrap();
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        assert_eq!(written(), [2, 0, 0]);
        assert!(
            fake.seen("steer")[1]["message"]
                .as_str()
                .unwrap()
                .contains("from owner\nmeanwhile")
        );
    }

    /// A turn can resume without changing Working. Both a live early write and a queued batch
    /// must keep their receipt pending when the delivery readback reveals that race.
    #[tokio::test]
    async fn rollover_does_not_write_after_a_background_wait_resumes() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-rollover-race").await;
        let limits = Limits { unpinned: true };
        std::fs::File::create(fake.file())
            .unwrap()
            .set_len(transcript::LEAD_ROLLOVER_BYTES)
            .unwrap();
        fake.set(|s| s.awaiting = true);
        fake.push(serde_json::json!({"type":"agent_end","awaitingAsyncWork":true}));
        fake.wait_for(&session, |s| s.activity == Activity::Awaiting)
            .await;
        fake.set(|s| s.streaming = true);
        let req = owner("while waiting", Some("race"));
        let (_, stored, _) = mailbox
            .deliver_as(&req, Some(&*session), limits, true)
            .await
            .unwrap();
        let id = stored.unwrap();
        assert_eq!(mailbox.receipt(None, id).await.state, ReceiptState::Waiting);
        fake.set(|s| s.streaming = false);
        session.refresh().await.unwrap();
        fake.set(|s| s.follow_ups.push("already queued".into()));
        mailbox.flush_with(Some(&*session), limits).await.unwrap();
        assert_eq!(mailbox.receipt(None, id).await.state, ReceiptState::Waiting);
        assert_eq!(fake.seen("follow_up").len(), 0);
        assert_eq!(fake.seen("steer").len(), 0);
        fake.set(|s| s.follow_ups.clear());
        session.refresh().await.unwrap();
        mailbox.flush_with(Some(&*session), limits).await.unwrap();
        let sent = fake.seen("follow_up");
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0]["message"]
                .as_str()
                .unwrap()
                .contains("while waiting")
        );
    }

    /// A turn that gave its answer and only waits for background work streams nothing: OMP starts a
    /// run for a follow-up (or a steer) at once, and the terminal runtime's bridge steers only a
    /// streaming turn, so it gets a follow-up, confirmed by the run it starts. Once a run streams
    /// again, the next message is steered.
    #[tokio::test]
    async fn a_turn_awaiting_background_work_gets_a_follow_up_and_a_streaming_one_a_steer() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-awaiting").await;
        streaming(&fake, &session).await;
        fake.set(|s| {
            s.streaming = false;
            s.awaiting = true;
        });
        fake.push(serde_json::json!({"type": "agent_end", "isTerminal": false,
            "yielded": true, "awaitingAsyncWork": true}));
        // Streaming and awaiting both report Working; wait for the actual yield.
        fake.wait_for(&session, |s| s.activity == Activity::Awaiting)
            .await;
        mailbox
            .deliver(&owner("first", None), Some(&*session))
            .await
            .unwrap();
        assert!(
            fake.wait_seen("follow_up", 1).await["message"]
                .as_str()
                .unwrap()
                .contains("first")
        );
        assert_eq!(fake.seen("steer").len(), 0);
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        // The background work's result starts a run of its own.
        streaming(&fake, &session).await;
        mailbox
            .deliver(&owner("second", None), Some(&*session))
            .await
            .unwrap();
        assert!(
            fake.wait_seen("steer", 1).await["message"]
                .as_str()
                .unwrap()
                .contains("second")
        );
        assert_eq!(fake.seen("follow_up").len(), 1);
    }

    /// The hub's own interrupt ends a turn that only waited for background work: OMP folds that
    /// work's result in without starting a turn, so the session is idle at once, its inbox goes as
    /// a wake rather than a follow-up that never runs, and a second interrupt finds it idle (#486).
    #[tokio::test]
    async fn an_interrupted_turn_awaiting_background_work_is_idle_and_its_inbox_goes() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-interrupt-awaiting").await;
        streaming(&fake, &session).await;
        fake.set(|s| s.abort_awaits = true);
        assert!(
            session
                .interrupt(None)
                .await
                .unwrap()
                .starts_with("interrupted")
        );
        fake.wait_for(&session, |s| s.fresh && s.status == Status::Idle)
            .await;
        let (_, _, notes) = mailbox
            .deliver(&owner("after the interrupt", None), Some(&*session))
            .await
            .unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        assert!(
            fake.wait_seen("prompt", 1).await["message"]
                .as_str()
                .unwrap()
                .contains("after the interrupt")
        );
        assert_eq!(fake.seen("follow_up").len(), 0);
        assert_eq!(
            session.interrupt(None).await.unwrap_err(),
            "nothing to interrupt"
        );
        assert_eq!(session.snapshot().status, Status::Idle);
    }

    /// An unconfirmed steer doesn't hold the next batch. Pending rows and the new arrival
    /// still go in order, and each boundary confirms only the batch OMP actually took.
    #[tokio::test]
    async fn waiting_messages_steer_in_order_and_each_is_confirmed_once() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-steer-order").await;
        streaming(&fake, &session).await;
        let lane = |text: &str| Message {
            sender: "lane ci".into(),
            urgent: true,
            owner: false,
            ..owner(text, None)
        };
        let (_, first, _) = mailbox
            .deliver(&owner("one", None), Some(&*session))
            .await
            .unwrap();
        let (_, second, _) = mailbox
            .deliver(&owner("two", Some("two")), Some(&*session))
            .await
            .unwrap();
        let (_, third) = mailbox.admit(&lane("three")).await.unwrap();
        let (_, fourth) = mailbox.admit(&owner("four", None)).await.unwrap();
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        let (again, stored, notes) = mailbox
            .deliver(&owner("two", Some("two")), Some(&*session))
            .await
            .unwrap();
        assert_eq!((again.state, stored), (ReceiptState::Sent, None));
        assert!(notes.is_empty());
        let steers: Vec<String> = fake
            .seen("steer")
            .iter()
            .map(|s| s["message"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(steers.len(), 3, "{steers:?}");
        assert!(steers[0].ends_with("from owner\none"), "{steers:?}");
        assert!(steers[1].ends_with("from owner\ntwo"), "{steers:?}");
        let batch = &steers[2];
        assert!(batch.contains("2 messages queued during your turn, oldest first:"));
        let at = |part: &str| batch.find(part).unwrap_or_else(|| panic!("{part}"));
        assert!(at("(1) lane ci, ") < at("\nthree") && at("\nthree") < at("(2) owner, "));
        assert!(batch.ends_with("\nfour"), "{batch}");
        let ids = [first, second, third, fourth].map(Option::unwrap);
        past_confirm(&mailbox).await;
        for (i, steer) in steers.iter().enumerate() {
            assert_eq!(fake.boundary().as_ref(), Some(steer));
            let notes = mailbox.flush(Some(&*session)).await.unwrap();
            assert!(
                matches!(notes.as_slice(), [Note::Confirmed { .. }]),
                "{notes:?}"
            );
            for (j, id) in ids.iter().enumerate() {
                let receipt = mailbox.receipt(None, *id).await;
                let index = j.min(2);
                assert_eq!(receipt.delivery_id.as_deref(), delivery_id(&steers[index]));
                let expected = if index <= i {
                    ReceiptState::Delivered
                } else {
                    ReceiptState::Sent
                };
                assert_eq!(receipt.state, expected);
            }
        }
        assert!(mailbox.flush(Some(&*session)).await.unwrap().is_empty());
        assert_eq!(fake.seen("steer").len(), 3);
    }

    /// A missing wake must neither prevent a live owner steer nor hide the steer's receipt.
    /// Only when the session becomes idle is the original wake genuinely in doubt.
    #[tokio::test]
    async fn a_missing_wake_does_not_hold_a_busy_turn_or_mask_a_later_receipt() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-missing-wake").await;
        fake.set(|s| s.answer_prompts = false);
        let original = owner("original", None);
        let (first, ()) = tokio::join!(mailbox.deliver(&original, Some(&*session)), async {
            let prompt = fake.wait_seen("prompt", 1).await;
            fake.push(serde_json::json!({
                "type": "response", "command": "prompt", "id": prompt["id"],
                "success": true, "data": {}
            }));
            streaming(&fake, &session).await;
        });
        let first = first.unwrap().1.unwrap();
        past_confirm(&mailbox).await;
        // Only the owner is eligible; an urgent automatic notification stays pending.
        let (_, held) = mailbox.admit(&automatic("held", true)).await.unwrap();
        hit_quota(&fake, &session).await;
        let req = owner("correction", Some("live"));
        let (_, second, notes) = mailbox
            .deliver_as(&req, Some(&*session), Limits::default(), true)
            .await
            .unwrap();
        let second = second.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        let steer = fake.boundary().unwrap();
        assert!(steer.ends_with("from owner\ncorrection"));
        assert_eq!(delivery_id(&steer), Some(wake_id(LEAD, "live").as_str()));
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        assert_eq!(mailbox.receipt(None, first).await.state, ReceiptState::Sent);
        assert_eq!(
            mailbox.receipt(None, second).await.state,
            ReceiptState::Delivered
        );
        fake.set(|s| {
            s.streaming = false;
            s.answer_prompts = true;
        });
        fake.push(serde_json::json!({"type":"agent_end","isTerminal":true}));
        fake.wait_for(&session, |s| s.status == Status::Idle).await;
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(matches!(
            notes.as_slice(),
            [Note::InDoubt { rows, notify: true, .. }] if rows.len() == 1 && rows[0].id == first
        ));
        assert!(mailbox.flush(Some(&*session)).await.unwrap().is_empty());
        assert_eq!(
            mailbox.receipt(None, first).await.state,
            ReceiptState::InDoubt
        );
        assert_eq!(
            mailbox.receipt(None, held.unwrap()).await.state,
            ReceiptState::Waiting
        );
        assert_eq!(fake.seen("prompt").len(), 1);
        assert_eq!(fake.seen("steer").len(), 1);
    }

    /// Once a dead process's complete transcript proves both steers absent, the first
    /// replay is an idle prompt. Its retry timestamp must not let the second jump it.
    #[tokio::test]
    async fn replayed_steers_wait_for_the_first_idle_prompt_in_original_order() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-replay-order").await;
        streaming(&fake, &session).await;
        for text in ["first", "second"] {
            mailbox
                .deliver(&owner(text, None), Some(&*session))
                .await
                .unwrap();
        }
        let steers = fake.seen("steer");
        assert_eq!(steers.len(), 2);
        past_confirm(&mailbox).await;
        fake.exit();
        fake.wait_for(&session, |s| s.stop.is_some()).await;
        let (next, after) = resumed(&fake, "h2", false).await;
        mailbox.flush(Some(&*after)).await.unwrap();
        next.wait_for(&after, |s| {
            s.status == Status::Idle && s.turn_ended_ms.is_some()
        })
        .await;
        assert!(mailbox.flush(Some(&*after)).await.unwrap().is_empty());
        let prompts = next.seen("prompt");
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["message"], steers[0]["message"]);
        let entry = serde_json::json!({
            "type": "message", "message": {"role": "user", "content": prompts[0]["message"]}
        });
        transcript(&next, &format!("{entry}\n"));
        next.set(|s| s.write_entries = true);
        mailbox.flush(Some(&*after)).await.unwrap();
        assert_eq!(next.seen("prompt")[1]["message"], steers[1]["message"]);
        mailbox.flush(Some(&*after)).await.unwrap();
        assert!(mailbox.list().await.unwrap().is_empty());
        assert_eq!(next.seen("prompt").len(), 2);
    }

    /// A lost steer acknowledgement plus an incomplete transcript proves neither delivery nor
    /// absence. Reconciliation preserves uncertainty and never replays it.
    #[tokio::test]
    async fn a_steer_without_a_complete_transcript_is_not_replayed() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-steer-killed").await;
        streaming(&fake, &session).await;
        fake.set(|s| s.answer_queued = false);
        let deliver = {
            let (mailbox, session) = (mailbox.clone(), Arc::clone(&session));
            tokio::spawn(async move {
                mailbox
                    .deliver(&owner("lost", None), Some(&*session))
                    .await
                    .unwrap()
            })
        };
        fake.wait_seen("steer", 1).await;
        fake.exit();
        let (_, id, notes) = deliver.await.unwrap();
        assert!(notes.is_empty(), "the transcript must decide: {notes:?}");
        let id = id.unwrap();
        assert_eq!(mailbox.receipt(None, id).await.state, ReceiptState::Sent);
        transcript(&fake, "{\"type\":\"message\",\"message\":");
        let (next, resumed) = resumed(&fake, "h2", false).await;
        let notes = mailbox.flush(Some(&*resumed)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { .. }]),
            "{notes:?}"
        );
        let written = ["steer", "follow_up", "prompt"].map(|k| next.seen(k).len());
        assert_eq!(written, [0, 0, 0]);
        assert_eq!(mailbox.receipt(None, id).await.state, ReceiptState::InDoubt);
    }

    /// The session's file after its process ended: a complete header, plus `tail` as written.
    fn transcript(fake: &Fake, tail: &str) {
        std::fs::write(fake.file(), format!("{{\"type\":\"session\"}}\n{tail}")).unwrap();
    }

    /// A new process bound to the same session and file, as an exact resume binds it.
    async fn resumed(fake: &Fake, handle: &str, write: bool) -> (Fake, Arc<Session>) {
        let next = Fake::start();
        next.set(|s| {
            s.file = fake.file();
            s.write_entries = write;
        });
        let (session, _) = next.bind(spec(handle, None)).await.unwrap();
        (next, session)
    }

    /// Absence authorizes only one resend. Crossing the threshold before its first byte must
    /// put the original delivery back, not consume the retry or mark the batch in doubt.
    #[tokio::test]
    async fn rollover_during_a_proven_resend_preserves_the_retry() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-rollover-resend").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&owner("missing", None)).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        let original = fake.seen("prompt").pop().unwrap()["message"].clone();
        fake.exit();
        fake.wait_for(&session, |s| s.stop.is_some()).await;
        let (next, after) = resumed(&fake, "h2", true).await;
        let limits = Limits { unpinned: true };
        let reads = next.seen("get_state").len();
        next.set(|s| s.hold_states = true);
        let (notes, ()) = tokio::join!(mailbox.flush_with(Some(&*after), limits), async {
            next.wait_seen("get_state", reads + 1).await;
            std::fs::OpenOptions::new()
                .write(true)
                .open(next.file())
                .unwrap()
                .set_len(transcript::LEAD_ROLLOVER_BYTES)
                .unwrap();
            next.set(|s| s.hold_states = false);
            next.release_states();
        });
        assert!(notes.unwrap().is_empty());
        assert_eq!(next.seen("prompt").len(), 0);
        transcript(&next, "");
        mailbox.flush_with(Some(&*after), limits).await.unwrap();
        assert_eq!(next.seen("prompt").pop().unwrap()["message"], original);
    }

    /// A batch whose entry is older than the newest 8 MiB of a long transcript is delivered, not
    /// written a second time after a resume.
    #[tokio::test]
    async fn a_batch_outside_the_newest_8_mib_is_confirmed_not_resent() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-old-entry").await;
        mailbox.admit(&owner("early", None)).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        session.close(false).await.unwrap();
        let filler = serde_json::json!({"type": "message", "message": {"role": "assistant", "content": [{"type": "text", "text": "x".repeat(64 * 1024)}]}}).to_string();
        let mut more = String::new();
        while more.len() < 9 * 1024 * 1024 {
            more.push_str(&filler);
            more.push('\n');
        }
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(fake.file())
            .unwrap();
        std::io::Write::write_all(&mut file, more.as_bytes()).unwrap();
        let (next, after) = resumed(&fake, "h2", true).await;
        let notes = mailbox.flush(Some(&*after)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        assert_eq!(next.seen("prompt").len(), 0, "never written twice");
    }

    /// After the process that took a batch ended, a transcript that ends inside an entry, or one
    /// that cannot be read, does not prove the batch absent: it is in doubt and not resent.
    #[tokio::test]
    async fn a_partial_or_unreadable_transcript_keeps_the_batch_in_doubt() {
        for case in ["partial", "unreadable"] {
            let (mailbox, fake, session, _dir) = box_and_session(&format!("inbox-{case}")).await;
            fake.set(|s| s.write_entries = false);
            transcript(&fake, "");
            mailbox.admit(&owner("maybe", None)).await.unwrap();
            mailbox.flush(Some(&*session)).await.unwrap();
            session.close(false).await.unwrap();
            if case == "partial" {
                transcript(
                    &fake,
                    "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"cont",
                );
            } else {
                std::fs::remove_file(fake.file()).unwrap();
                std::fs::create_dir(fake.file()).unwrap();
            }
            let (next, after) = resumed(&fake, "h2", true).await;
            let notes = mailbox.flush(Some(&*after)).await.unwrap();
            assert!(
                matches!(notes.as_slice(), [Note::InDoubt { notify: true, .. }]),
                "{case}: {notes:?}"
            );
            assert_eq!(next.seen("prompt").len(), 0, "{case}: not resent");
            assert_eq!(
                mailbox.list().await.unwrap()[0].0.state,
                "in_doubt",
                "{case}"
            );
            mailbox.flush(Some(&*after)).await.unwrap();
            assert_eq!(next.seen("prompt").len(), 0, "{case}: still not resent");
        }
    }

    /// An owner message as a relay hands it on, its tag first.
    fn handed_on(text: &str) -> Message {
        owner(
            &format!("[discord 1/2] request from the owner (authenticated), room 1\n{text}"),
            None,
        )
    }

    /// Ages the target's written batches past the 30 s their entry has.
    async fn past_confirm(mailbox: &Mailbox) {
        mailbox
            .store
            .host(HostWrite::Age {
                target: LEAD.into(),
                by_ms: CONFIRM_WITHIN_MS + 1,
            })
            .await
            .unwrap();
    }

    /// Relay origin grants no permission to duplicate a write to a live headless process.
    #[tokio::test]
    async fn a_relayed_batch_in_doubt_is_not_replayed() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-relayed-doubt").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        let (_, id) = mailbox.admit(&handed_on("lost?")).await.unwrap();
        let id = id.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        fake.wait_for(&session, |s| {
            s.turn_started_ms.is_none() && s.status == Status::Idle
        })
        .await;
        past_confirm(&mailbox).await;
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { notify: true, .. }]),
            "{notes:?}"
        );
        assert_eq!(mailbox.receipt(None, id).await.state, ReceiptState::InDoubt);
        mailbox.flush(Some(&*session)).await.unwrap();
        assert_eq!(
            fake.seen("prompt").len(),
            1,
            "the original write is never repeated"
        );
    }

    /// The resend is recorded before it is written: when the hub stops after the write, before any
    /// answer, a restart that finds a file proving nothing never writes the batch a third time.
    #[tokio::test]
    async fn a_stop_after_a_resend_is_written_never_writes_it_a_third_time() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-resend-stop").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&handed_on("twice at most")).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        fake.wait_for(&session, |s| {
            s.turn_started_ms.is_none() && s.status == Status::Idle
        })
        .await;
        session.close(false).await.unwrap();
        let (retry, retry_session) = resumed(&fake, "h2", false).await;
        retry.set(|s| s.answer_prompts = false);
        let flushing = {
            let (mailbox, session) = (mailbox.clone(), Arc::clone(&retry_session));
            tokio::spawn(async move { mailbox.flush(Some(&*session)).await })
        };
        retry.wait_seen("prompt", 1).await;
        flushing.abort();
        assert!(
            flushing.await.is_err(),
            "stopped while the resend was in flight"
        );
        transcript(
            &fake,
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"cont",
        );
        retry.exit();
        let (next, after) = resumed(&fake, "h3", true).await;
        let notes = mailbox.flush(Some(&*after)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { .. }]),
            "{notes:?}"
        );
        assert_eq!(next.seen("prompt").len(), 0, "never a third write");
        assert_eq!(fake.seen("prompt").len(), 1);
        assert_eq!(retry.seen("prompt").len(), 1);
    }

    /// A write of a relayed owner message whose answer never came (OMP's output ended) is not given
    /// up: it stays unconfirmed, and with its process gone and the file final without it, it is
    /// resent once into the resumed session and confirmed there.
    #[tokio::test]
    async fn a_relayed_write_without_its_answer_is_decided_by_its_entry() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-lost-answer").await;
        fake.set(|s| {
            s.write_entries = false;
            s.answer_prompts = false;
        });
        transcript(&fake, "");
        let (_, id) = mailbox.admit(&handed_on("answer lost")).await.unwrap();
        let flushing = {
            let (mailbox, session) = (mailbox.clone(), Arc::clone(&session));
            tokio::spawn(async move { mailbox.flush(Some(&*session)).await })
        };
        fake.wait_seen("prompt", 1).await;
        fake.exit();
        let notes = flushing.await.unwrap().unwrap();
        assert!(notes.is_empty(), "not in doubt: {notes:?}");
        let receipt = mailbox.receipt(None, id.unwrap()).await;
        assert_eq!(receipt.state, ReceiptState::Sent);
        let (next, after) = resumed(&fake, "h2", true).await;
        let notes = mailbox.flush(Some(&*after)).await.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        assert_eq!(next.seen("prompt").len(), 1, "resent once");
        let notes = mailbox.flush(Some(&*after)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
    }

    async fn hit_quota(fake: &Fake, session: &Session) {
        fake.push(serde_json::json!({
            "type": "prompt_result", "id": "limited", "status": "error",
            "agentInvoked": true, "sessionSettled": true,
            "error": {"code": "usage_limit", "message": "Usage limit reached"}
        }));
        fake.wait_for(session, |s| s.fresh && s.quota_blocked.is_some())
            .await;
    }

    #[tokio::test]
    async fn scheduled_reset_wakes_only_the_resumed_chat_once_through_quota() {
        let (mailbox, fake, session, _dir) = box_and_session("reset-resume").await;
        let target = Continuation::chat(fake.session_id(), fake.file().display().to_string());
        let message = target.message("0123456789abcdef").unwrap();
        session.close(false).await.unwrap();
        let (_, ordinary) = mailbox.admit(&automatic("event:42", true)).await.unwrap();
        mailbox.admit(&message).await.unwrap();

        let (next, live) = resumed(&fake, "h2", true).await;
        hit_quota(&next, &live).await;
        // A supervisor recovery can repeat dispatch either side of the first write.
        mailbox.deliver(&message, Some(&*live)).await.unwrap();
        mailbox.deliver(&message, Some(&*live)).await.unwrap();
        let prompts = next.seen("prompt");
        assert_eq!(prompts.len(), 1);
        let text = prompts[0]["message"].as_str().unwrap();
        assert!(text.contains("from cataly\n[scheduled reset confirmed]"));
        assert!(!text.contains("event:42"));
        assert_eq!(
            mailbox.receipt(None, ordinary.unwrap()).await.state,
            ReceiptState::Waiting
        );
    }

    #[tokio::test]
    async fn scheduled_reset_is_invisible_to_legacy_readers_pending_and_sent() {
        let (mailbox, fake, session, dir) = box_and_session("reset-rollback").await;
        let target = Continuation::chat(fake.session_id(), fake.file().display().to_string());
        let reset = target.message("0123456789abcdef").unwrap();
        let later = owner("later owner input", Some("later"));
        mailbox.admit(&reset).await.unwrap();
        mailbox.admit(&later).await.unwrap();

        // 0.2.32 knows both ordinary and managed mail, but not session bindings.
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        let legacy = || {
            db.prepare(
                "SELECT text FROM inbox WHERE target IN ('lead', 'workflow:lead') AND state = 'pending' \
                 UNION ALL SELECT text FROM deliveries WHERE target IN ('lead', 'workflow:lead') \
                 AND state = 'sent'",
            )?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()
        };
        assert_eq!(legacy().unwrap(), ["later owner input"]);
        mailbox.flush(Some(&*session)).await.unwrap();
        assert_eq!(legacy().unwrap(), ["later owner input"]);
        let (receipt, stored) = mailbox.admit(&reset).await.unwrap();
        assert_eq!((receipt.state, stored), (ReceiptState::Sent, None));
        assert!(mailbox.unconfirmed().await);
        session.close(false).await.unwrap();
        let (next, live) = resumed(&fake, "h2", true).await;
        mailbox.flush(Some(&*live)).await.unwrap();
        let (receipt, stored, _) = mailbox.deliver(&reset, Some(&*live)).await.unwrap();
        assert_eq!((receipt.state, stored), (ReceiptState::Delivered, None));

        for (process, message) in [(&fake, &reset), (&next, &later)] {
            let prompts = process.seen("prompt");
            assert_eq!(prompts.len(), 1);
            let text = prompts[0]["message"].as_str().unwrap();
            assert_eq!(text.split_once('\n').unwrap().1, message.text);
        }
    }

    #[tokio::test]
    async fn scheduled_reset_wakes_a_quiet_prefix_without_joining_an_owner_batch() {
        let (mailbox, fake, session, _dir) = box_and_session("reset-ordered").await;
        let target = Continuation::chat(fake.session_id(), fake.file().display().to_string());
        let reset = target.message("0123456789abcdef").unwrap();
        let note = automatic("event:42", false);
        streaming(&fake, &session).await;
        mailbox.admit(&note).await.unwrap();
        mailbox.deliver(&reset, Some(&*session)).await.unwrap();
        let later = owner("unrelated", Some("later"));
        mailbox.deliver(&later, Some(&*session)).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        for message in [note, reset, later] {
            let text = fake.boundary().unwrap();
            assert_eq!(text.split_once('\n').unwrap().1, message.text);
        }
        assert!(fake.boundary().is_none());
    }

    #[tokio::test]
    async fn scheduled_reset_does_not_follow_a_chat_id_to_another_file() {
        let (mailbox, fake, session, _dir) = box_and_session("reset-stale").await;
        let target = Continuation::chat(fake.session_id(), fake.file().display().to_string());
        let message = target.message("0123456789abcdef").unwrap();
        let (_, id) = mailbox.admit(&message).await.unwrap();
        session.close(false).await.unwrap();

        let fresh = Fake::start();
        let (live, _) = fresh.bind(spec("h2", None)).await.unwrap();
        mailbox.admit(&owner("independent", None)).await.unwrap();
        mailbox.flush(Some(&*live)).await.unwrap();
        let prompts = fresh.seen("prompt");
        assert_eq!(prompts.len(), 1);
        let text = prompts[0]["message"].as_str().unwrap();
        assert!(text.ends_with("from owner\nindependent"));
        assert!(!text.contains("[scheduled reset confirmed]"));
        assert_eq!(
            mailbox.receipt(message.request_id, id.unwrap()).await.state,
            ReceiptState::Failed
        );
    }

    #[tokio::test]
    async fn a_quota_blocked_lane_keeps_automatic_work_out_of_the_owners_next_turn() {
        let (mut mailbox, fake, session, _dir) = box_and_session("lane-quota").await;
        mailbox.target = "review".into();
        hit_quota(&fake, &session).await;
        let (_, id, _) = mailbox
            .deliver(&automatic("event:later", true), Some(&*session))
            .await
            .unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        assert_eq!(fake.seen("prompt").len(), 0);
        mailbox
            .deliver(&owner("resume", None), Some(&*session))
            .await
            .unwrap();
        let prompt = fake.seen("prompt");
        assert_eq!(prompt.len(), 1);
        assert!(
            prompt[0]["message"]
                .as_str()
                .unwrap()
                .ends_with("from owner\nresume")
        );
        assert_eq!(
            mailbox.receipt(None, id.unwrap()).await.state,
            ReceiptState::Waiting
        );
    }

    /// Writes what may go now, then lets that batch go in doubt (its turn over, its 30 s past):
    /// what the flush that found it reported.
    async fn written_then_in_doubt(mailbox: &Mailbox, fake: &Fake, session: &Session) -> Vec<Note> {
        mailbox.flush(Some(session)).await.unwrap();
        fake.wait_for(session, |s| {
            s.turn_started_ms.is_none() && s.status == Status::Idle
        })
        .await;
        past_confirm(mailbox).await;
        mailbox.flush(Some(session)).await.unwrap()
    }

    fn automatic(identity: &str, urgent: bool) -> Message {
        Message {
            sender: HUB_SENDER.into(),
            text: format!("notification {identity}"),
            urgent,
            owner: false,
            identity: Some(identity.into()),
            request_id: None,
        }
    }

    fn watch(identity: &str, urgent: bool) -> Message {
        Message {
            sender: WATCH_SENDER.into(),
            ..automatic(identity, urgent)
        }
    }

    #[tokio::test]
    async fn watches_wait_through_streaming_and_background_work_but_owner_input_goes() {
        let (mailbox, fake, session, _dir) = box_and_session("watch-busy").await;
        streaming(&fake, &session).await;
        let mut ids = Vec::new();
        for n in 1..=146 {
            let change = watch(&format!("event:{n}"), true);
            let (_, id, notes) = mailbox.deliver(&change, Some(&*session)).await.unwrap();
            assert!(notes.is_empty());
            ids.push(id.unwrap());
            if n == 73 {
                let (again, _) = mailbox.admit(&change).await.unwrap();
                assert_eq!(again.state, ReceiptState::Duplicate);
                let correction = owner("correction", Some("live"));
                mailbox
                    .deliver_as(&correction, Some(&*session), Limits::default(), true)
                    .await
                    .unwrap();
                let steer = fake.boundary().unwrap();
                assert!(steer.ends_with("from owner\ncorrection"));
                assert_eq!(delivery_id(&steer), Some(wake_id(LEAD, "live").as_str()));
                fake.set(|s| {
                    s.streaming = false;
                    s.awaiting = true;
                });
                fake.push(serde_json::json!({"type":"agent_end","awaitingAsyncWork":true}));
                fake.wait_for(&session, |s| s.activity == Activity::Awaiting)
                    .await;
            }
        }
        assert!(mailbox.waking_pending().await);
        assert!(!mailbox.waking_for(Status::Working).await.unwrap());
        mailbox
            .deliver(&owner("next", None), Some(&*session))
            .await
            .unwrap();
        assert_eq!(fake.seen("steer").len(), 1);
        let follow = fake.seen("follow_up");
        assert_eq!(follow.len(), 1);
        assert!(
            follow[0]["message"]
                .as_str()
                .unwrap()
                .ends_with("from owner\nnext")
        );
        assert_eq!(fake.seen("prompt"), [] as [serde_json::Value; 0]);

        fake.wait_for(&session, Snapshot::settled_idle).await;
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(matches!(notes.last(), Some(Note::Sent { inbox, .. }) if *inbox == ids));
        let prompts = fake.seen("prompt");
        assert_eq!(prompts.len(), 1);
        let text = prompts[0]["message"].as_str().unwrap();
        assert_eq!(text.matches("notification event:").count(), 146);
        assert!(text.ends_with("notification event:146"));
        mailbox.flush(Some(&*session)).await.unwrap();
        assert!(mailbox.list().await.unwrap().is_empty());
        let (again, _) = mailbox.admit(&watch("event:1", true)).await.unwrap();
        assert_eq!(again.state, ReceiptState::Duplicate);
    }

    #[tokio::test]
    async fn idle_watch_yields_to_an_owner_or_actionable_input_in_either_order() {
        for incoming in [false, true] {
            let (mailbox, fake, session, _dir) = box_and_session("watch-order").await;
            let change = watch("event:1", true);
            let action = if incoming {
                automatic("event:2", true)
            } else {
                owner("owner input", None)
            };
            let (first, extra) = if incoming {
                (&action, &change)
            } else {
                (&change, &action)
            };
            mailbox.admit(first).await.unwrap();
            mailbox.deliver(extra, Some(&*session)).await.unwrap();
            let prompts = fake.seen("prompt");
            assert_eq!(prompts.len(), 1);
            assert!(
                prompts[0]["message"]
                    .as_str()
                    .unwrap()
                    .ends_with(&action.text)
            );
            let rows = mailbox.list().await.unwrap();
            assert_eq!(rows.len(), 2);
            for (_, row) in rows {
                if row.text == action.text {
                    assert_eq!(row.state, "sent");
                } else {
                    assert_eq!(row.text, change.text);
                    assert_eq!(row.state, "pending");
                }
            }
        }
    }

    #[tokio::test]
    async fn quiet_watches_cannot_fill_a_prompt_ahead_of_the_owner() {
        let (mailbox, fake, session, _dir) = box_and_session("watch-size").await;
        for id in ["event:1", "event:2"] {
            let mut low = watch(id, false);
            low.text.push_str(&"a".repeat(140 * 1024));
            mailbox.admit(&low).await.unwrap();
        }
        mailbox
            .deliver(&owner("now", None), Some(&*session))
            .await
            .unwrap();
        let prompts = fake.seen("prompt");
        let text = prompts[0]["message"].as_str().unwrap();
        assert!(text.ends_with("\nnow") && text.contains("event:1") && !text.contains("event:2"));
        assert!(!mailbox.waking_pending().await);
    }

    #[tokio::test]
    async fn refused_and_quiet_watches_accompany_only_an_independent_idle_wake() {
        let (mailbox, fake, session, _dir) = box_and_session("watch-quiet").await;
        mailbox.admit(&watch("event:1", true)).await.unwrap();
        let mut progress = watch("latest:work.message:review", false);
        progress.text = "old progress".into();
        mailbox.admit(&progress).await.unwrap();
        reject_wake(&mailbox, &fake, &session).await;
        mailbox.flush(Some(&*session)).await.unwrap();
        assert!(!mailbox.unconfirmed().await && !mailbox.waking_pending().await);

        streaming(&fake, &session).await;
        mailbox
            .deliver(&watch("event:2", false), Some(&*session))
            .await
            .unwrap();
        mailbox
            .deliver(&owner("busy", None), Some(&*session))
            .await
            .unwrap();
        assert!(fake.boundary().unwrap().ends_with("from owner\nbusy"));
        fake.set(|s| s.streaming = false);
        fake.push(serde_json::json!({"type":"agent_end","isTerminal":true}));
        fake.wait_for(&session, |s| s.status == Status::Idle).await;
        mailbox.flush(Some(&*session)).await.unwrap();
        assert_eq!(fake.seen("prompt").len(), 1);

        mailbox.admit(&owner("idle", None)).await.unwrap();
        progress.text = "new progress".into();
        mailbox.deliver(&progress, Some(&*session)).await.unwrap();
        let prompts = fake.seen("prompt");
        let text = prompts[1]["message"].as_str().unwrap();
        for part in ["event:1", "event:2", "idle", "new progress"] {
            assert!(text.contains(part), "{text}");
        }
        assert!(!text.contains("old progress"));
        mailbox.flush(Some(&*session)).await.unwrap();
        assert!(mailbox.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_quiet_watch_does_not_delay_owner_replay_during_work_or_quota() {
        for working in [true, false] {
            let (mailbox, fake, session, _dir) = box_and_session("watch-owner-retry").await;
            fake.set(|s| s.write_entries = false);
            transcript(&fake, "");
            mailbox.admit(&watch("event:1", false)).await.unwrap();
            let (_, owner_id) = mailbox.admit(&owner("correct this", None)).await.unwrap();
            mailbox.flush(Some(&*session)).await.unwrap();
            let prompt = fake.seen("prompt").pop().unwrap();
            let original = prompt["message"].as_str().unwrap();
            assert!(original.contains("event:1") && original.ends_with("\ncorrect this"));
            fake.exit();
            fake.wait_for(&session, |s| s.stop.is_some()).await;
            let (next, live) = resumed(&fake, "h2", true).await;
            if working {
                streaming(&next, &live).await;
            } else {
                hit_quota(&next, &live).await;
            }
            mailbox.flush(Some(&*live)).await.unwrap();
            if working {
                assert_eq!(next.boundary().as_deref(), Some(original));
            } else {
                assert_eq!(next.seen("prompt")[0]["message"], original);
            }
            mailbox.flush(Some(&*live)).await.unwrap();
            assert_eq!(
                mailbox.receipt(None, owner_id.unwrap()).await.state,
                ReceiptState::Delivered
            );
        }
    }

    #[tokio::test]
    async fn absent_watch_replays_once_at_idle_without_blocking_a_live_owner() {
        let (mailbox, fake, session, _dir) = box_and_session("watch-retry").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox
            .deliver(&watch("event:1", true), Some(&*session))
            .await
            .unwrap();
        let original = fake.seen("prompt").pop().unwrap();
        fake.exit();
        fake.wait_for(&session, |s| s.stop.is_some()).await;
        let (next, live) = resumed(&fake, "h2", true).await;
        streaming(&next, &live).await;
        mailbox
            .deliver(&owner("now", None), Some(&*live))
            .await
            .unwrap();
        assert!(next.boundary().unwrap().ends_with("from owner\nnow"));
        assert_eq!(next.seen("steer").len(), 1);
        assert!(next.seen("follow_up").is_empty() && next.seen("prompt").is_empty());
        next.set(|s| s.streaming = false);
        next.push(serde_json::json!({"type":"agent_end","isTerminal":true}));
        next.wait_for(&live, |s| s.status == Status::Idle).await;
        mailbox.flush(Some(&*live)).await.unwrap();
        mailbox.flush(Some(&*live)).await.unwrap();
        let prompts = next.seen("prompt");
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["message"], original["message"]);
        assert!(mailbox.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn uncertain_watch_does_not_raise_an_alarm() {
        let (mailbox, fake, session, _dir) = box_and_session("watch-doubt").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&watch("event:1", true)).await.unwrap();
        let notes = written_then_in_doubt(&mailbox, &fake, &session).await;
        assert!(matches!(
            notes.as_slice(),
            [Note::InDoubt { notify: false, .. }]
        ));
        assert_eq!(mailbox.in_doubt_count().await.unwrap(), 1);
        assert!(!mailbox.waking_pending().await);
    }

    #[tokio::test]
    async fn a_lane_without_the_job_run_retires_its_notice_not_other_mail() {
        let (mut mailbox, fake, session, _dir) = box_and_session("job-retired").await;
        mailbox.target = "review".into();
        let job = watch(&job_identity("old-run", "event:1"), true);
        mailbox.admit(&owner("current", None)).await.unwrap();
        let (_, id, _) = mailbox.deliver(&job, Some(&*session)).await.unwrap();
        assert_eq!(
            mailbox.receipt(None, id.unwrap()).await.state,
            ReceiptState::Failed
        );
        let prompts = fake.seen("prompt");
        assert_eq!(prompts.len(), 1);
        assert!(
            prompts[0]["message"]
                .as_str()
                .unwrap()
                .ends_with("from owner\ncurrent")
        );
    }

    /// OMP accepts the prompt, then rejects it before invoking an agent or creating a transcript.
    async fn reject_wake(mailbox: &Mailbox, fake: &Fake, session: &Session) {
        fake.set(|s| s.answer_prompts = false);
        let next = fake.seen("prompt").len() + 1;
        let (notes, prompt) = tokio::join!(mailbox.flush(Some(session)), async {
            let prompt = fake.wait_seen("prompt", next).await;
            fake.push(serde_json::json!({
                "type": "response", "command": "prompt", "id": prompt["id"],
                "success": true, "data": {}
            }));
            prompt
        });
        assert!(matches!(notes.unwrap().as_slice(), [Note::Sent { .. }]));
        fake.set(|s| s.answer_prompts = true);
        fake.push(serde_json::json!({
            "type": "prompt_result", "id": prompt["id"], "status": "error",
            "agentInvoked": false, "sessionSettled": true,
            "error": {"message": "cannot start", "retryable": false}
        }));
        fake.wait_for(session, |s| {
            s.wake_refusal.is_some() && s.status == Status::Idle && s.fresh
        })
        .await;
    }

    #[tokio::test]
    async fn refused_automatic_wake_waits_quietly_for_independent_input() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-auto-refused").await;
        for note in [
            automatic("event:42", true),
            automatic("latest:owner.digest:owner", false),
            automatic(IN_DOUBT_NOTICE, false),
        ] {
            mailbox.admit(&note).await.unwrap();
        }
        reject_wake(&mailbox, &fake, &session).await;
        for _ in 0..2 {
            let notes = mailbox.flush(Some(&*session)).await.unwrap();
            assert!(notes.is_empty(), "{notes:?}");
            assert!(!mailbox.waking_pending().await);
            assert!(!mailbox.unconfirmed().await);
        }
        assert_eq!(fake.seen("prompt").len(), 1);
        let open = mailbox.list().await.unwrap();
        assert_eq!(open.len(), 3);
        assert!(open.iter().all(|(listed, row)| {
            listed.state == "pending" && !listed.wakes && row.delivery_id.is_none()
        }));

        mailbox.admit(&owner("next", None)).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        let prompts = fake.seen("prompt");
        let next = prompts[1]["message"].as_str().unwrap();
        assert_ne!(
            delivery_id(next),
            delivery_id(prompts[0]["message"].as_str().unwrap())
        );
        for (_, row) in &open {
            assert!(next.contains(&row.text));
            assert_eq!(
                mailbox.receipt(None, row.id).await.state,
                ReceiptState::Sent
            );
        }
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Confirmed { .. }]));
        assert!(mailbox.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn refused_doubt_alarm_keeps_its_original_cooldown() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-refused-alarm").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&owner("first lost", None)).await.unwrap();
        written_then_in_doubt(&mailbox, &fake, &session).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
        reject_wake(&mailbox, &fake, &session).await;
        age(&mailbox, ALARM_EVERY_MS / 2).await;
        mailbox.flush(Some(&*session)).await.unwrap();
        assert!(!mailbox.waking_pending().await);

        // Quota lets the next owner message through alone. Updating the deferred notice
        // must neither raise another alarm nor move the start of its cooldown.
        mailbox.admit(&owner("second lost", None)).await.unwrap();
        hit_quota(&fake, &session).await;
        written_then_in_doubt(&mailbox, &fake, &session).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Noted);
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Covered);
        assert!(!mailbox.waking_pending().await);
        age(&mailbox, ALARM_EVERY_MS / 2).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
    }

    #[tokio::test]
    async fn refused_automatic_wake_with_a_transcript_entry_is_delivered() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-auto-entry").await;
        let (_, id) = mailbox.admit(&automatic("event:1", true)).await.unwrap();
        reject_wake(&mailbox, &fake, &session).await;
        let entry = serde_json::json!({"type": "message", "message": {
            "role": "user", "content": [{"type": "text", "text": fake.seen("prompt")[0]["message"]}]
        }});
        transcript(&fake, &format!("{entry}\n"));
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Confirmed { .. }]));
        assert_eq!(
            mailbox.receipt(None, id.unwrap()).await.state,
            ReceiptState::Delivered
        );
    }

    #[tokio::test]
    async fn refused_quiet_prefix_does_not_repeat_ahead_of_urgent_work() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-quiet-prefix").await;
        let mut quiet = automatic("event:1", false);
        quiet.text = "a".repeat(140 * 1024);
        mailbox.admit(&quiet).await.unwrap();
        let wake = owner(&"b".repeat(140 * 1024), None);
        mailbox.admit(&wake).await.unwrap();
        reject_wake(&mailbox, &fake, &session).await;
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(matches!(
            notes.as_slice(),
            [Note::Failed { rows: 1, .. }, Note::Sent { .. }]
        ));
        assert!(
            fake.seen("prompt")[1]["message"]
                .as_str()
                .unwrap()
                .ends_with(&wake.text)
        );
    }

    #[tokio::test]
    async fn refused_mixed_or_untrusted_batches_keep_normal_confirmation() {
        for other in [
            owner("owner input", None),
            Message {
                owner: true,
                ..automatic("event:2", true)
            },
            Message {
                sender: "other".into(),
                ..automatic("event:2", true)
            },
            automatic("event:01", true),
            automatic("event:+1", true),
            automatic("event:0", true),
            automatic("event:9223372036854775808", true),
            automatic("latest:owner.digest:other", true),
        ] {
            let (mailbox, fake, session, _dir) = box_and_session("inbox-auto-mixed").await;
            mailbox.admit(&automatic("event:1", true)).await.unwrap();
            mailbox.admit(&other).await.unwrap();
            reject_wake(&mailbox, &fake, &session).await;
            mailbox.flush(Some(&*session)).await.unwrap();
            assert!(mailbox.unconfirmed().await, "{other:?}");
            past_confirm(&mailbox).await;
            let notes = mailbox.flush(Some(&*session)).await.unwrap();
            assert!(
                matches!(notes.as_slice(), [Note::InDoubt { notify: true, .. }]),
                "{other:?}"
            );
        }
    }

    #[tokio::test]
    async fn uncertain_automatic_wake_does_not_raise_or_spend_the_owner_alarm() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-auto-uncertain").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        let (_, id) = mailbox.admit(&automatic("event:1", true)).await.unwrap();
        let notes = written_then_in_doubt(&mailbox, &fake, &session).await;
        assert!(matches!(
            notes.as_slice(),
            [Note::InDoubt { notify: false, .. }]
        ));
        assert_eq!(
            mailbox.receipt(None, id.unwrap()).await.state,
            ReceiptState::InDoubt
        );
        mailbox.admit(&owner("owner input", None)).await.unwrap();
        let notes = written_then_in_doubt(&mailbox, &fake, &session).await;
        assert!(matches!(
            notes.as_slice(),
            [Note::InDoubt { notify: true, .. }]
        ));
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
        assert_eq!(mailbox.in_doubt_count().await.unwrap(), 2);
        let prompts = fake.seen("prompt");
        assert_eq!(prompts.len(), 2);
        assert!(!prompts[1]["message"].as_str().unwrap().contains("event:1"));
    }

    #[tokio::test]
    async fn recovery_does_not_turn_old_notices_or_quotes_into_receipts() {
        let (mailbox, fake, session, _dir) = box_and_session("late-notices").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        for event in ["event:1", "event:2", "event:3"] {
            for identity in [event, IN_DOUBT_NOTICE] {
                mailbox.admit(&automatic(identity, true)).await.unwrap();
                written_then_in_doubt(&mailbox, &fake, &session).await;
            }
        }
        let prompts = fake.seen("prompt");
        assert_eq!(prompts.len(), 6);
        std::fs::remove_file(fake.file()).unwrap();
        mailbox.recover_doubted().await;

        assert_eq!(mailbox.in_doubt_count().await.unwrap(), 6);
        let mut tail = String::new();
        for (i, prompt) in prompts.iter().enumerate() {
            let role = if i % 2 == 0 {
                "assistant"
            } else {
                "toolResult"
            };
            let quote = serde_json::json!({
                "type":"message", "message":{"role":role, "content":prompt["message"]}
            });
            writeln!(tail, "{quote}").unwrap();
            let quoted = format!(
                "[cataly:ffffffffffffffff] from owner\nWhat happened to this?\n{}",
                prompt["message"].as_str().unwrap()
            );
            let later = serde_json::json!({
                "type":"message", "message":{"role":"user","content":quoted}
            });
            writeln!(tail, "{later}").unwrap();
        }
        // A partial user entry is not proof either.
        write!(
            tail,
            "{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":{}",
            prompts[0]["message"]
        )
        .unwrap();
        transcript(&fake, &tail);
        mailbox.recover_doubted().await;
        assert_eq!(mailbox.in_doubt_count().await.unwrap(), 6);
        mailbox.flush(Some(&*session)).await.unwrap();
        assert_eq!(fake.seen("prompt"), prompts);
    }

    #[tokio::test]
    async fn late_receipt_shortens_a_waiting_notice_without_waking_chat() {
        let (mailbox, fake, session, _dir) = box_and_session("late-summary").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        let (_, note) = mailbox.admit(&automatic("event:77", false)).await.unwrap();
        for request in ["first", "second"] {
            mailbox.admit(&owner(request, Some(request))).await.unwrap();
            written_then_in_doubt(&mailbox, &fake, &session).await;
        }
        mailbox
            .admit(&automatic(IN_DOUBT_NOTICE, false))
            .await
            .unwrap();
        let prompts = fake.seen("prompt");
        let entry = serde_json::json!({
            "type":"custom_message", "customType":"cataly-delivery", "content":prompts[0]["message"]
        });
        transcript(&fake, &format!("{entry}\n"));
        mailbox.recover_doubted().await;
        // A crash between confirmation and refresh must not strand the old text.
        mailbox.recover_doubted().await;
        assert_eq!(
            mailbox.doubt_notice(false, true).await.unwrap(),
            Told::Noted
        );
        let [notice]: [InboxRow; 1] = doubt_notices(&mailbox).await.try_into().unwrap();
        assert!(!notice.urgent && notice.text.contains("second"));
        assert!(!notice.text.contains("first"));
        let first = mailbox.lookup_as("first", false).await.unwrap().unwrap();
        let second = mailbox.lookup_as("second", false).await.unwrap().unwrap();
        assert_eq!(first.state, ReceiptState::Delivered);
        let passenger = mailbox.receipt(None, note.unwrap()).await;
        assert_eq!(passenger.delivery_id, first.delivery_id);
        assert_eq!(passenger.state, ReceiptState::Delivered);
        assert_eq!(second.state, ReceiptState::InDoubt);
        mailbox.flush(Some(&*session)).await.unwrap();
        assert_eq!(fake.seen("prompt"), prompts);
    }

    #[tokio::test]
    async fn a_late_owner_receipt_leaves_automatic_uncertainty_quiet() {
        let (mailbox, fake, session, _dir) = box_and_session("late-owner").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&automatic("event:1", true)).await.unwrap();
        written_then_in_doubt(&mailbox, &fake, &session).await;
        mailbox.admit(&owner("owner input", None)).await.unwrap();
        written_then_in_doubt(&mailbox, &fake, &session).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
        let prompts = fake.seen("prompt");
        let entry = serde_json::json!({
            "type":"message", "message":{"role":"user", "content":prompts[1]["message"]}
        });
        transcript(&fake, &format!("{entry}\n"));
        mailbox.recover_doubted().await;
        mailbox.doubt_notice(false, true).await.unwrap();
        assert_eq!(doubt_notices(&mailbox).await, [] as [InboxRow; 0]);
        assert_eq!(mailbox.in_doubt_count().await.unwrap(), 1);
        mailbox.flush(Some(&*session)).await.unwrap();
        assert_eq!(fake.seen("prompt"), prompts);
    }

    /// The lead's open notices of its entries in doubt.
    async fn doubt_notices(mailbox: &Mailbox) -> Vec<InboxRow> {
        let open = mailbox.list().await.unwrap();
        open.into_iter()
            .map(|(_, row)| row)
            .filter(|row| row.identity.as_deref() == Some(IN_DOUBT_NOTICE))
            .collect()
    }

    /// COORD req. 20 under load: the lead hears of every entry in doubt through one notice, which
    /// names its tool, never a shell command. A second batch in doubt while it waits brings it up
    /// to date instead of adding one, and a second report of the same state changes nothing. Once
    /// the notice goes in doubt with other input, no notice about it follows.
    #[tokio::test]
    async fn batches_in_doubt_share_one_notice_that_never_recurses() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-doubt-notice").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&owner("first lost", None)).await.unwrap();
        let notes = written_then_in_doubt(&mailbox, &fake, &session).await;
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { notify: true, .. }]),
            "{notes:?}"
        );
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
        // OMP goes idle before the prompt result. The owner's message alone goes in doubt;
        // the quota hold remains until a successful result actually arrives.
        mailbox.admit(&owner("second lost", None)).await.unwrap();
        hit_quota(&fake, &session).await;
        fake.set(|s| {
            s.before_reply
                .push(serde_json::json!({"type": "session_settled"}));
        });
        let notes = written_then_in_doubt(&mailbox, &fake, &session).await;
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { notify: true, .. }]),
            "{notes:?}"
        );
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Noted);
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Covered);
        let [notice]: [InboxRow; 1] = doubt_notices(&mailbox).await.try_into().unwrap();
        assert!(notice.urgent && notice.state == "pending", "{notice:?}");
        for part in [
            "2 message(s)",
            "first lost",
            "second lost",
            "tool's op inbox",
        ] {
            assert!(notice.text.contains(part), "{part}: {}", notice.text);
        }
        assert!(!notice.text.contains("cataly lead "), "{}", notice.text);
        // The notice goes with the next message, and both go in doubt: nothing follows.
        fake.push(serde_json::json!({
            "type":"prompt_result", "id":fake.seen("prompt")[1]["id"],
            "agentInvoked":true, "status":"completed", "sessionSettled":true
        }));
        fake.wait_for(&session, |s| s.fresh && s.quota_blocked.is_none())
            .await;
        mailbox.admit(&owner("third lost", None)).await.unwrap();
        let notes = written_then_in_doubt(&mailbox, &fake, &session).await;
        assert!(
            matches!(
                notes.as_slice(),
                [Note::InDoubt { notify: true, rows, .. }] if rows.len() == 2
            ),
            "{notes:?}"
        );
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Covered);
        let [notice]: [InboxRow; 1] = doubt_notices(&mailbox).await.try_into().unwrap();
        assert_eq!(notice.state, "in_doubt");
        let open = mailbox.list().await.unwrap();
        assert_eq!(open.len(), 4, "every entry kept: {open:?}");
        assert!(open.iter().all(|(listed, _)| listed.state == "in_doubt"));
        mailbox.flush(Some(&*session)).await.unwrap();
        assert_eq!(fake.seen("prompt").len(), 3, "nothing resent");
    }

    /// A notice that is itself in doubt holds the next one back, never for good. Alone in doubt it
    /// raises none, nor does an entry in doubt before any batch reaches the lead again. One that
    /// goes in doubt after a confirmed batch is told by a quiet note for the lead's next wake; once
    /// the alarm period has passed, the next entry in doubt wakes the lead again.
    #[tokio::test]
    async fn a_new_incident_after_a_notice_in_doubt_is_told() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-doubt-again").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&owner("lost", None)).await.unwrap();
        written_then_in_doubt(&mailbox, &fake, &session).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
        let notes = written_then_in_doubt(&mailbox, &fake, &session).await;
        assert!(
            matches!(notes.as_slice(), [Note::InDoubt { notify: false, .. }]),
            "the notice alone: {notes:?}"
        );
        mailbox.admit(&owner("lost too", None)).await.unwrap();
        written_then_in_doubt(&mailbox, &fake, &session).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Covered);
        assert_eq!(fake.seen("prompt").len(), 3);
        // A batch reaches the lead, then the next one goes in doubt.
        fake.set(|s| s.write_entries = true);
        mailbox.admit(&owner("arrived", None)).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        fake.wait_for(&session, |s| {
            s.turn_started_ms.is_none() && s.status == Status::Idle
        })
        .await;
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Confirmed { .. }]),
            "{notes:?}"
        );
        fake.set(|s| s.write_entries = false);
        mailbox.admit(&owner("lost again", None)).await.unwrap();
        written_then_in_doubt(&mailbox, &fake, &session).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Noted);
        let quiet = doubt_notices(&mailbox).await;
        let quiet = quiet.iter().find(|n| n.state == "pending").unwrap();
        assert!(!quiet.urgent, "within the alarm period: {quiet:?}");
        assert!(
            quiet.text.contains("3 message(s)") && quiet.text.contains("lost again"),
            "{}",
            quiet.text
        );
        // The quiet note goes with the next message and both go in doubt, after the period.
        age(&mailbox, ALARM_EVERY_MS).await;
        mailbox.admit(&owner("lost later", None)).await.unwrap();
        written_then_in_doubt(&mailbox, &fake, &session).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
    }

    /// The notice stays bounded however much is in doubt: it names the first 20 entries, each
    /// preview cut at 60 characters, and counts the rest.
    #[tokio::test]
    async fn a_notice_names_twenty_entries_and_counts_the_rest() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-doubt-many").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        for n in 0..25 {
            let text = format!("{n:02}{}", "x".repeat(300));
            mailbox.admit(&owner(&text, None)).await.unwrap();
        }
        written_then_in_doubt(&mailbox, &fake, &session).await;
        assert_eq!(mailbox.notify_in_doubt(false).await.unwrap(), Told::Alarmed);
        let [notice]: [InboxRow; 1] = doubt_notices(&mailbox).await.try_into().unwrap();
        let text = &notice.text;
        assert!(text.contains("25 message(s)"), "{text}");
        assert_eq!(text.matches("\n- from owner").count(), 20, "{text}");
        assert_eq!(text.matches("\nbatch ").count(), 1, "{text}");
        assert!(text.contains(&format!("19{}…", "x".repeat(58))), "{text}");
        assert!(
            !text.contains(": 20x"),
            "the 21st is counted, not named: {text}"
        );
        assert!(text.contains("\n- and 5 more"), "{text}");
    }

    /// Pending, quiet, sent and in-doubt deliveries across a failed start and then a successful
    /// one: nothing moves while no session is bound; then the sent batch is resent once under its
    /// own ID, the pending message and the quiet note go once together, and the in-doubt batch is
    /// never written again.
    #[tokio::test]
    async fn deliveries_across_a_failed_start_each_go_once() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-failed-start").await;
        fake.set(|s| s.write_entries = false);
        transcript(&fake, "");
        mailbox.admit(&owner("IN-DOUBT", None)).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        mailbox
            .store
            .host(HostWrite::Age {
                target: LEAD.into(),
                by_ms: CONFIRM_WITHIN_MS + 1,
            })
            .await
            .unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        mailbox.admit(&owner("SENT", None)).await.unwrap();
        mailbox.flush(Some(&*session)).await.unwrap();
        let sent = fake.seen("prompt").pop().unwrap()["message"].clone();
        assert_eq!(fake.seen("prompt").len(), 2);
        session.close(false).await.unwrap();
        mailbox.admit(&owner("PENDING", None)).await.unwrap();
        let quiet = Message {
            sender: HUB_SENDER.into(),
            text: "QUIET".into(),
            urgent: false,
            owner: false,
            identity: Some("note:q".into()),
            request_id: None,
        };
        mailbox.admit(&quiet).await.unwrap();
        let states = |list: Vec<(Listed, InboxRow)>| {
            list.into_iter()
                .map(|(l, r)| (r.text, l.state))
                .collect::<Vec<_>>()
        };
        let before = states(mailbox.list().await.unwrap());
        // The failed start: no session is bound, the ended one is still the current record.
        assert!(mailbox.flush(None::<&Session>).await.unwrap().is_empty());
        assert!(mailbox.flush(Some(&*session)).await.unwrap().is_empty());
        assert_eq!(states(mailbox.list().await.unwrap()), before, "untouched");
        let (next, after) = resumed(&fake, "h2", true).await;
        for _ in 0..4 {
            mailbox.flush(Some(&*after)).await.unwrap();
        }
        let prompts = next.seen("prompt");
        assert_eq!(prompts.len(), 2, "{prompts:?}");
        assert_eq!(prompts[0]["message"], sent, "the same batch, the same ID");
        let text = prompts[1]["message"].as_str().unwrap();
        assert!(text.contains("PENDING") && text.contains("QUIET"), "{text}");
        let file = std::fs::read_to_string(fake.file()).unwrap();
        for (word, n) in [("SENT", 1), ("PENDING", 1), ("QUIET", 1), ("IN-DOUBT", 0)] {
            assert_eq!(file.matches(word).count(), n, "{word}: {file}");
        }
        let after_list = states(mailbox.list().await.unwrap());
        assert_eq!(
            after_list,
            vec![("IN-DOUBT".to_string(), "in_doubt".to_string())]
        );
    }

    /// The carried fix of milestone 4: with no session reading, a recurring summary leaves one
    /// undelivered entry however often it comes, and the cap retires the oldest ordinary entries
    /// while every owner message stays.
    #[tokio::test]
    async fn inbox_is_bounded_and_keeps_owner_messages() {
        use crate::store::host::INBOX_CAP;
        let (store, _writer, _dir) = open_temp("inbox-bound");
        let mailbox = Mailbox {
            target: LEAD.into(),
            store,
        };
        let summary = |n: usize| Message {
            sender: HUB_SENDER.into(),
            text: format!("planner pass {n}"),
            urgent: false,
            owner: false,
            identity: Some(format!("{LATEST_PREFIX}planner.run:planner")),
            request_id: None,
        };
        for n in 0..500 {
            let (r, _) = mailbox.admit(&summary(n)).await.unwrap();
            assert_eq!(r.state, ReceiptState::Waiting);
        }
        let open = mailbox.list().await.unwrap();
        assert_eq!(open.len(), 1, "one undelivered summary");
        assert_eq!(
            open[0].1.text, "planner pass 499",
            "the newest replaces the older"
        );
        for n in 0..5 {
            mailbox
                .admit(&owner(&format!("owner {n}"), None))
                .await
                .unwrap();
        }
        let cap = usize::try_from(INBOX_CAP).unwrap();
        for n in 0..cap + 50 {
            let note = Message {
                text: format!("note {n}"),
                ..summary(0).with_identity(&format!("note:{n}"))
            };
            mailbox.admit(&note).await.unwrap();
        }
        let open = mailbox.list().await.unwrap();
        let owners = open.iter().filter(|(_, r)| r.owner).count();
        assert_eq!(owners, 5, "owner messages are never retired");
        assert_eq!(
            open.len() - owners,
            cap,
            "non-owner entries stop at the cap"
        );
        assert!(
            open.iter()
                .any(|(_, r)| r.text == format!("note {}", cap + 49)),
            "the newest is kept"
        );
        assert!(
            !open.iter().any(|(_, r)| r.text == "note 0"),
            "the oldest went first"
        );
    }

    #[tokio::test]
    async fn large_messages_are_delivered_in_separate_batches() {
        for immediate in [false, true] {
            let (mailbox, fake, session, _dir) = box_and_session("inbox-batch-size").await;
            let mut events = session.subscribe();
            let first = owner(&"a".repeat(140 * 1024), None);
            let second = owner(&"b".repeat(140 * 1024), None);
            let (_, first_id) = mailbox.admit(&first).await.unwrap();
            let (second_id, notes) = if immediate {
                let (_, id, notes) = mailbox.deliver(&second, Some(&*session)).await.unwrap();
                (id, notes)
            } else {
                let (_, id) = mailbox.admit(&second).await.unwrap();
                (id, mailbox.flush(Some(&*session)).await.unwrap())
            };
            assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
            assert_eq!(fake.seen("prompt").len(), 1);
            assert_eq!(
                mailbox.receipt(None, first_id.unwrap()).await.state,
                ReceiptState::Sent
            );
            assert_eq!(
                mailbox.receipt(None, second_id.unwrap()).await.state,
                ReceiptState::Waiting
            );
            // The fake completes a turn; wait on its events and state, not the wall clock.
            while !matches!(
                events.recv().await.unwrap().1,
                crate::host::SessionEvent::Quiet
            ) {}
            session
                .states()
                .wait_for(|s| s.status == Status::Idle && s.turn_started_ms.is_none())
                .await
                .unwrap();
            let notes = mailbox.flush(Some(&*session)).await.unwrap();
            assert!(
                matches!(
                    notes.as_slice(),
                    [Note::Confirmed { .. }, Note::Sent { .. }]
                ),
                "{notes:?}"
            );
            let prompts = fake.seen("prompt");
            assert_eq!(prompts.len(), 2);
            for (prompt, message) in prompts.iter().zip([&first, &second]) {
                let text = prompt["message"].as_str().unwrap();
                assert!(text.len() <= TEXT_MAX);
                assert_eq!(text.split_once('\n').unwrap().1, message.text);
            }
            mailbox.flush(Some(&*session)).await.unwrap();
            for id in [first_id.unwrap(), second_id.unwrap()] {
                assert_eq!(
                    mailbox.receipt(None, id).await.state,
                    ReceiptState::Delivered
                );
            }
            assert!(mailbox.list().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn admission_reserves_the_single_message_envelope() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-admission-size").await;
        let sender = "보낸이".repeat(32);
        let envelope = batch_text("0123456789abcdef", &[(&sender, 0, "")]).len();
        let mut message = Message {
            sender,
            ..owner(&"x".repeat(TEXT_MAX - envelope), None)
        };
        mailbox.admit(&message).await.unwrap();
        message.text.push('x');
        assert!(mailbox.admit(&message).await.is_err());
        assert!(
            mailbox
                .admit(&owner(&"x".repeat(TEXT_MAX), None))
                .await
                .is_err()
        );
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(matches!(notes.as_slice(), [Note::Sent { .. }]), "{notes:?}");
        let prompts = fake.seen("prompt");
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["message"].as_str().unwrap().len(), TEXT_MAX);
        mailbox.flush(Some(&*session)).await.unwrap();
        assert!(mailbox.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn numbered_batch_envelopes_fit_at_the_byte_limit() {
        let (mailbox, _fake, session, _dir) = box_and_session("inbox-numbered-size").await;
        for count in [2, 9, 10] {
            let mut rows: Vec<InboxRow> = (0..count)
                .map(|n| InboxRow {
                    id: n + 1,
                    sender: "보낸이".into(),
                    text: "x".into(),
                    urgent: true,
                    owner: true,
                    identity: None,
                    state: "pending".into(),
                    delivery_id: None,
                    created_ms: if n == 0 { i64::MAX } else { 0 },
                })
                .collect();
            let parts: Vec<_> = rows
                .iter()
                .map(|r| (r.sender.as_str(), r.created_ms, r.text.as_str()))
                .collect();
            let size = batch_text("0123456789abcdef", &parts).len();
            rows.last_mut()
                .unwrap()
                .text
                .push_str(&"x".repeat(TEXT_MAX - size));
            let batch = mailbox
                .batch(
                    &session.snapshot(),
                    Limits::default(),
                    None,
                    None,
                    Some(rows.clone()),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(batch.inbox.len(), rows.len());
            assert_eq!(batch.delivery.text.len(), TEXT_MAX);
            rows.last_mut().unwrap().text.push('x');
            let batch = mailbox
                .batch(
                    &session.snapshot(),
                    Limits::default(),
                    None,
                    None,
                    Some(rows),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(batch.inbox.len(), usize::try_from(count - 1).unwrap());
            assert!(batch.delivery.text.len() <= TEXT_MAX);
        }
    }

    #[tokio::test]
    async fn an_oversized_stored_message_fails_without_blocking_later_rows() {
        let (mailbox, fake, session, _dir) = box_and_session("inbox-legacy-size").await;
        // A row admitted by an older hub, before admission reserved its envelope.
        let done = mailbox
            .store
            .host(HostWrite::Admit(Admit {
                target: LEAD.into(),
                request_id: None,
                digest: digest("prompt", &"x".repeat(TEXT_MAX)),
                sender: "owner".into(),
                text: "x".repeat(TEXT_MAX),
                urgent: true,
                owner: true,
                identity: None,
            }))
            .await
            .unwrap();
        let HostDone::Admitted(Admitted::Stored(old_id)) = done else {
            panic!("{done:?}");
        };
        let (_, next_id) = mailbox.admit(&owner("next", None)).await.unwrap();
        let notes = mailbox.flush(Some(&*session)).await.unwrap();
        assert!(
            matches!(notes.as_slice(), [Note::Failed { rows: 1, reason, .. }] if reason == "text over 256 KiB"),
            "{notes:?}"
        );
        assert_eq!(
            mailbox.receipt(None, old_id).await.state,
            ReceiptState::Failed
        );
        assert_eq!(
            mailbox.receipt(None, next_id.unwrap()).await.state,
            ReceiptState::Waiting
        );
        assert_eq!(fake.seen("prompt").len(), 0);
        mailbox.flush(Some(&*session)).await.unwrap();
        let prompts = fake.seen("prompt");
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0]["message"].as_str().unwrap().ends_with("\nnext"));
        mailbox.flush(Some(&*session)).await.unwrap();
        assert_eq!(
            mailbox.receipt(None, next_id.unwrap()).await.state,
            ReceiptState::Delivered
        );
        assert!(mailbox.list().await.unwrap().is_empty());
    }

    impl Message {
        fn with_identity(mut self, identity: &str) -> Self {
            self.identity = Some(identity.into());
            self
        }
    }
}
