//! Deliver stored answers and reports in conversation order. Retry timing is transient;
//! the durable parts decide whether to send again and which room they belong to.

mod part;
mod tool;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::{Core, Key, follow_up_outbox};
use crate::host::{Runtime, inbox};
use crate::log;
use crate::relay::intake::TICK;
use crate::relay::text::{self, SplitPart};
use crate::relay::{PartOutcome, discord, guidance, telegram};
use crate::store::relay::{
    HandoffRow, PartRow, RESTART_RESULT_SUFFIX, RelayWrite, Report, STOP_TARGET, SUPERKIT_TARGET,
};
use crate::sys::backoff::Backoff;
use crate::sys::secrets;

/// Where one answer goes (DISC-OUT req. 25).
#[derive(Debug, Clone, Default)]
struct Target {
    /// The room bound to the request that takes the whole answer ([`crate::relay::Relay::answer_room`]); `None`
    /// for the linked reply in the request's room.
    room: Option<String>,
    /// The rest moved to the request's room from this room after a part was out there: the next
    /// part posted in the request's room is the reply to the request, after a note pointing back
    /// here ([`crate::relay::Relay::moved_note`]).
    moved_from: Option<String>,
    /// The note for `moved_from` was tried (once per delivery, whatever came of it).
    noted: bool,
}

/// Transient state of one outbox delivery. Its identity is the same (room, source) as
/// the stored parts; Telegram can issue the same message ID in unrelated chats.
#[derive(Default)]
pub(super) struct Delivery {
    target: Option<Target>,
    stuck: bool,
    stored: Option<Instant>,
    retry: Option<(Instant, Backoff)>,
}

impl Delivery {
    fn warn_retry(&mut self, message: &str, part: Option<i64>, why: &str) {
        if self.stuck {
            return;
        }
        self.stuck = true;
        match part {
            None => log::warn(
                "where the answer goes is not known yet; retrying",
                &[("message", &message), ("reason", &why)],
            ),
            Some(idx) => log::warn(
                "answer part not posted; retrying with the same nonce",
                &[("message", &message), ("part", &idx), ("reason", &why)],
            ),
        }
    }

    // Timing only paces attempts. The durable part states decide whether a retry is safe.
    fn defer_follow_up(&mut self, now: Instant) -> Instant {
        let (due, backoff) = self
            .retry
            .get_or_insert_with(|| (now, Backoff::new(TICK, Duration::from_mins(5))));
        *due = now + backoff.next_delay();
        *due
    }
}

/// What changed during this posting pass. The destination pin is overwritten on the next
/// attempt, and tells us neither why it moved nor whether the new post was a linked reply.
struct RoomMove {
    reason: String,
    first: i64,
    linked: Option<bool>,
}

impl RoomMove {
    fn new(room: &str, what: &str, why: &str, first: i64) -> Self {
        // Keep Telegram's API description in diagnostics, not in the lead's tool result.
        let why = match why.split_once(": ") {
            Some((status, _)) if status.starts_with("HTTP ") => status,
            _ => why,
        };
        // Telegram accepts leading zeros. Even a very long spelling must leave room for why.
        let display = if room.len() > 64 {
            telegram::room_of(room).map(|(chat, topic)| match topic {
                Some(topic) => format!("{chat}:{topic}"),
                None => chat.to_string(),
            })
        } else {
            None
        };
        let room = display.as_deref().unwrap_or(room);
        let reason = format!("answer room {room} {what} ({why})");
        Self {
            reason: text::one_line(&secrets::mask_all(&reason), 400),
            first,
            linked: None,
        }
    }

    fn report(
        moved: Option<Self>,
        room: &str,
        mut result: Result<String, String>,
    ) -> Result<String, String> {
        let Some(change) = moved else {
            return result;
        };
        let (Ok(text) | Err(text)) = &mut result;
        let n = change.first + 1;
        let _ = write!(text, "; {} from part {n}; ", change.reason);
        if let Some(linked) = change.linked {
            let how = if linked { " as a reply" } else { "" };
            let _ = write!(text, "part {n} posted{how} in the request's room {room}");
        } else {
            let _ = write!(text, "switched to the request's room {room}");
        }
        result
    }
}

impl<T: Runtime> Core<T> {
    /// Reads finished answers from the lead's session file and posts them (DISC-OUT req. 21-28),
    /// and after each answer the final text of every later turn OMP started by itself.
    /// `turn_over` is true when the lead's last turn ended and nothing started since, which the
    /// idle readback may not show yet ([`Core::store_answers`]). Returns the next
    /// retry due at the head of any conversation, so intake need not read the outbox again.
    pub(in crate::relay) async fn answers(
        self: &Arc<Self>,
        turn_over: bool,
    ) -> Result<Option<Instant>, String> {
        let relay = self.name;
        let warnings = relay == crate::relay::discord::intake::NAME
            && !self.marking_failed.load(Ordering::Acquire);
        let (controls, failed) = self
            .store
            .read(move |r| {
                let failed = if warnings {
                    r.failed_marks(relay)?
                } else {
                    Vec::new()
                };
                Ok((r.controls_posting(relay)?, failed))
            })
            .await
            .map_err(|e| e.to_string())?;
        if !failed.is_empty() {
            self.marking_failed.store(true, Ordering::Release);
            let me = Arc::clone(self);
            crate::sys::spawn_detached(async move {
                for (room, message) in failed {
                    if *me.stop.borrow() {
                        break;
                    }
                    me.lanes.mark_failed(room, message).await;
                }
                me.marking_failed.store(false, Ordering::Release);
            });
        }
        for control in &controls {
            // Both intakes already use the fast tick while controls_posting is nonempty.
            // A definite refusal ends the receipt; it never repeats the command.
            let _ = self
                .post_parts(control, &control.message, false, None)
                .await?;
        }
        // A transcript read can fail after other replies were stored. Drain the
        // durable queue even then; the failed read still needs another round.
        let stored = self.store_answers(turn_over).await;
        let posted = self.post_answers(!matches!(stored, Ok(false))).await;
        stored.and(posted)
    }

    /// Posts the answers being posted, one delivery at a time in request order (DISC-OUT req. 28).
    /// A pending delivery holds later retries in its conversation, including restart results.
    /// Use the request room: a thread fallback or a moved reply does not change that order.
    async fn post_answers(self: &Arc<Self>, posting: bool) -> Result<Option<Instant>, String> {
        let relay = self.name;
        let (answers, reports) = self
            .store
            .read(move |r| {
                let answers = if posting {
                    r.answers_posting(relay)?
                } else {
                    Vec::new()
                };
                Ok((answers, r.report_pending(relay)?))
            })
            .await
            .map_err(|e| e.to_string())?;
        let legacy = self.legacy_progress.get();
        let mut deliveries: Vec<_> = answers
            .iter()
            .map(|h| (h, &h.message, Report::Answer))
            .chain(reports.iter().map(|(h, s, kind)| (h, s, *kind)))
            .filter(|(h, source, kind)| {
                *kind != Report::FollowUp
                    || legacy.is_some_and(|keys| {
                        keys.is_empty() || !keys.contains(&(h.room.clone(), (*source).clone()))
                    })
            })
            .collect();
        {
            let mut cached = self.deliveries();
            if !cached.is_empty() {
                let still = deliveries.iter().map(|(h, s, _)| (&h.room, *s)).collect();
                keep_only(&mut cached, &still);
            }
        }
        // Both queries use the original hand-off's clock and sequence. A stable
        // sort keeps its answer first, then its reports in outbox insertion order.
        deliveries.sort_by_key(|(h, _, _)| (h.created_ms, h.seq));
        let mut held = HashSet::new();
        let mut next = None;
        for (h, source, report) in deliveries {
            if *self.stop.borrow() {
                break;
            }
            // A continuation temporarily sets an abandoned answer to posting.
            // It supersedes progress, not the pending replacement for turn zero.
            if h.answer == "dropped"
                || (report == Report::Progress && h.answer == "posting")
                || (matches!(report, Report::Progress | Report::Final) && h.answer == "posted")
            {
                self.drop_answer(&h.room, source).await?;
                continue;
            }
            let conversation = (&h.target, &h.room);
            if held.contains(&conversation) {
                continue;
            }
            let settles = matches!(report, Report::Answer | Report::Final);
            if let Some(due) = self.post_parts(h, source, settles, None).await? {
                held.insert(conversation);
                next = Some(next.map_or(due, |at: Instant| at.min(due)));
            }
        }
        Ok(next)
    }

    /// Tool and automatic answers use the same outbox entry, nonces and history key.
    pub(super) async fn store_first_answer(
        &self,
        h: &HandoffRow,
        parts: Vec<SplitPart>,
        text: &str,
        to: Option<&str>,
        files: Option<String>,
    ) -> Result<(), String> {
        let parts = parts
            .into_iter()
            .enumerate()
            .map(|(i, p)| {
                (
                    self.relay.nonce(&h.room, &h.message, i),
                    p.text,
                    p.newline_after,
                )
            })
            .collect();
        let stored = Instant::now();
        self.store
            .relay(RelayWrite::Outbox {
                // Recall stores only owner and lead roles. Keep the work session's
                // attribution in its masked reply, in the same transaction as the parts.
                recall: if h.target == inbox::LEAD {
                    self.recall(format!("{}:answer", h.message), text)
                } else {
                    self.recall(
                        format!("{}:answer", h.message),
                        &format!("[work {}] {text}", h.target),
                    )
                },
                relay: self.name.into(),
                room: h.room.clone(),
                source: h.message.clone(),
                parts,
                to: to.map(str::to_string),
                files,
            })
            .await
            .map_err(|e| e.to_string())?;
        self.deliveries()
            .entry((h.room.clone(), h.message.clone()))
            .or_default()
            .stored = Some(stored);
        Ok(())
    }

    fn deliveries(&self) -> MutexGuard<'_, HashMap<Key, Delivery>> {
        self.deliveries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Posts the pending parts of one answer to `h` in order: the answer itself (`source` is its
    /// message) or a follow-up (its own source). Returns the next retry time if still pending.
    /// An immediate tool call takes the move even if a later outbox write fails. The
    /// answer's last part confirmed adds the done mark, when it `answers` the request (a timer
    /// occurrence's follow-up does not).
    async fn post_parts(
        self: &Arc<Self>,
        h: &HandoffRow,
        source: &str,
        answers: bool,
        tool: Option<&mut Option<RoomMove>>,
    ) -> Result<Option<Instant>, String> {
        // Posting is serial. Take the state out while posting; completed deliveries (including
        // tool-only replies that never need a handling round) leave no cached destination.
        let key = (h.room.clone(), source.to_string());
        let mut delivery = self.deliveries().remove(&key).unwrap_or_default();
        let follow_up = source
            .strip_prefix(&h.message)
            .is_some_and(follow_up_outbox);
        if follow_up && tool.is_none() {
            // On restart leave one tick for an immediate repeat of the tool call.
            let now = Instant::now();
            let due = match &delivery.retry {
                Some((due, _)) => *due,
                None => delivery.defer_follow_up(now),
            };
            if now < due {
                self.deliveries().insert(key, delivery);
                return Ok(Some(due));
            }
        }
        let result = self
            .post_delivery(h, source, answers, tool, &mut delivery)
            .await;
        if matches!(result, Ok(true)) {
            return Ok(None);
        }
        let now = Instant::now();
        let due = if follow_up {
            delivery.defer_follow_up(now)
        } else {
            now + TICK
        };
        self.deliveries().insert(key, delivery);
        result.map(|_| Some(due))
    }

    // Decorate only the outgoing copy. Retry matching and recall use the original text.
    fn discord_footers(&self, target: &str, parts: &mut [PartRow]) {
        let session = if target == inbox::LEAD {
            self.lead.snapshot()
        } else {
            self.lanes.snapshot(target)
        };
        let Some(session) = session else { return };
        let Some(footer) = discord::session_footer(&session, &self.config.borrow().outgoing) else {
            return;
        };
        let units = text::utf16_len(&footer);
        for turn in parts.chunk_by_mut(|a, b| a.turn == b.turn) {
            // The approval line stays last, including on recovery from the outbox.
            if turn.first().is_some_and(|p| guidance::exact(&p.text)) {
                continue;
            }
            // File captions are separate posts. Never split a stored part or add a nonce.
            if let Some(last) = turn.iter_mut().rfind(|p| p.files.is_none())
                && last.state == "pending"
                && text::utf16_len(&last.text) + units <= text::DISCORD_LIMIT
            {
                last.text.push_str(&footer);
            }
        }
    }

    /// Resume the same delivery after a temporary lookup failure without moving
    /// a destination already used or pinned by the caller.
    async fn delivery_target(
        &self,
        h: &HandoffRow,
        parts: &[PartRow],
        delivery: &mut Delivery,
    ) -> Option<Target> {
        if let Some(saved) = delivery.target.take() {
            return Some(saved);
        }
        match self.target(h, parts).await {
            Ok(target) => Some(target),
            Err(why) => {
                delivery.warn_retry(&h.message, None, &why);
                None
            }
        }
    }

    async fn post_delivery(
        self: &Arc<Self>,
        h: &HandoffRow,
        source: &str,
        answers: bool,
        tool: Option<&mut Option<RoomMove>>,
        delivery: &mut Delivery,
    ) -> Result<bool, String> {
        let mut parts = self.parts_of(&h.room, source).await?;
        if !parts.iter().any(|p| p.state == "pending") {
            return Ok(true);
        }
        // Only the live proposal call can register its approval after confirmation.
        // Never finish a preview left by an interrupted call, even as a first answer.
        let proposal = h.target == inbox::LEAD
            && parts
                .first()
                .is_some_and(|p| p.text.starts_with(guidance::HEADER))
            && parts.iter().any(|p| p.turn == 0 && p.state == "pending");
        if proposal && tool.is_none() {
            self.abandon_delivery(h, source).await?;
            return Ok(true);
        }
        let mut ignored = None;
        let moved = tool.unwrap_or(&mut ignored);
        let Some(target) = self.delivery_target(h, &parts, delivery).await else {
            return Ok(false);
        };
        let target = delivery.target.insert(target);
        let mut in_doubt = unresolved(&parts);
        let control = h.target == SUPERKIT_TARGET;
        if self.name == discord::intake::NAME && !control && h.target != STOP_TARGET {
            self.discord_footers(&h.target, &mut parts);
        }
        for part in parts.iter().filter(|p| p.state == "pending") {
            // The hub's stop waits for this try and the store of its outcome.
            let _try = self.tries.read().await;
            let outcome = self.post_part(h, source, part, target, moved).await?;
            if proposal
                && matches!(
                    outcome,
                    None | Some(PartOutcome::Rejected(_) | PartOutcome::Closed(_))
                )
            {
                self.abandon_delivery(h, source).await?;
                return Err("proposal not confirmed as shown; no approval will work for it".into());
            }
            let Some(outcome) = outcome else {
                return Ok(false);
            };
            match outcome {
                PartOutcome::Posted { id, linked } => {
                    if let Some(change) = moved.as_mut().filter(|m| m.first == part.idx) {
                        change.linked = Some(linked);
                    }
                    let room = target.room.as_deref().unwrap_or(&h.room);
                    self.record_posted_part(h, source, part, id, linked, (room, parts.len()))
                        .await?;
                    if part.idx == 0
                        && let Some(at) = delivery.stored.take()
                    {
                        self.answer_latency.first_part.record(at.elapsed());
                    }
                    if answers
                        && !source.ends_with(RESTART_RESULT_SUFFIX)
                        && !in_doubt
                        && answered(&parts, part.idx)
                    {
                        self.mark_done(&h.room, &h.message);
                    }
                }
                PartOutcome::SourceGone => {
                    log::info(
                        "answer dropped: its request was deleted or is no longer available",
                        &[("message", &h.message)],
                    );
                    self.drop_answer(&h.room, source).await?;
                    return Ok(true);
                }
                PartOutcome::Rejected(why) | PartOutcome::Closed(why) if control => {
                    self.warn_part(h, part, "control receipt not posted; dropped", &why);
                    self.drop_answer(&h.room, source).await?;
                    return Ok(true);
                }
                PartOutcome::Uncertain(why)
                    if proposal || part.uncertain || !self.post.repeatable =>
                {
                    self.warn_part(h, part, "answer part uncertain; not posted again", &why);
                    in_doubt |= part.turn == 0;
                    // The pre-send pin records the doubt. Only the live call may
                    // finish untried parts of a first proposal before retiring it.
                    if !proposal {
                        self.abandon_delivery(h, source).await?;
                    }
                    if source != h.message {
                        break;
                    }
                }
                PartOutcome::Rejected(why)
                | PartOutcome::Closed(why)
                | PartOutcome::Uncertain(why) => {
                    delivery.warn_retry(&h.message, Some(part.idx), &why);
                    return Ok(false);
                }
            }
        }
        if proposal && in_doubt {
            self.abandon_delivery(h, source).await?;
        }
        Ok(true)
    }

    /// Where the parts of `source` (the answer to `h`, or a follow-up) go: resume from the last
    /// attempted or confirmed destination, never a fresh lookup after a post. Parts stored for
    /// another room go there (DISC-OUT req. 21a).
    async fn target(&self, h: &HandoffRow, parts: &[PartRow]) -> Result<Target, String> {
        // Local receipts and work replies stay in their admitted room.
        if h.target != inbox::LEAD {
            return Ok(Target::default());
        }
        let saved = last_tried(parts).and_then(|part| part.destination.as_deref());
        let room = match saved {
            Some(room) => (room != h.room).then(|| room.to_string()),
            None => self.answer_room(&h.room, &h.message).await?,
        };
        // A pending part pinned to the channel after a confirmed thread part is the first moved
        // reply. The note was attempted before its destination was committed.
        let moved_from = if room.is_none() {
            parts
                .iter()
                .rev()
                .find(|part| part.state == "confirmed")
                .and_then(|part| part.destination.as_ref())
                .filter(|previous| previous.as_str() != h.room)
                .cloned()
        } else {
            None
        };
        let target = Target {
            room,
            noted: moved_from.is_some(),
            moved_from,
        };
        if let Some(room) = &target.room {
            log::info(
                "the answer goes to the room bound to its request",
                &[("message", &h.message), ("room", room)],
            );
        }
        Ok(target)
    }

    fn warn_part(&self, h: &HandoffRow, part: &PartRow, message: &str, why: &str) {
        log::warn(
            message,
            &[
                ("relay", &self.name),
                ("room", &h.room),
                ("message", &h.message),
                ("part", &part.idx),
                ("reason", &why),
            ],
        );
    }

    /// A follow-up has no hand-off of its own. End its parts so neither a handling
    /// round nor a repeated call can replay them. Only ordinary answers keep a tail.
    async fn abandon_delivery(&self, h: &HandoffRow, source: &str) -> Result<(), String> {
        if source != h.message {
            return self.drop_answer(&h.room, source).await;
        }
        self.store
            .relay(RelayWrite::Answer {
                relay: self.name.into(),
                room: h.room.clone(),
                message: source.to_string(),
                answer: "abandoned".into(),
            })
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }

    async fn drop_answer(&self, room: &str, source: &str) -> Result<(), String> {
        self.store
            .relay(RelayWrite::Answer {
                relay: self.name.into(),
                room: room.into(),
                message: source.into(),
                answer: "dropped".into(),
            })
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

/// The last of `parts` with a destination (tried there, or stored for it): where the rest of them
/// go, as `target` reads it after a restart. A part moved from a closed thread changes it.
fn last_tried(parts: &[PartRow]) -> Option<&PartRow> {
    parts.iter().rev().find(|p| p.destination.is_some())
}

/// Answers and follow-ups both keep their state only while their own source is pending.
fn keep_only(deliveries: &mut HashMap<Key, Delivery>, still: &HashSet<(&String, &String)>) {
    deliveries.retain(|(room, source), _| still.contains(&(room, source)));
}

/// Posting a continuation cannot confirm a dropped part of the original answer.
fn unresolved(parts: &[PartRow]) -> bool {
    parts.iter().any(|p| p.turn == 0 && p.state == "dropped")
}

/// Whether the answer is posted once its parts up to `idx` are: none of the answer's parts after it
/// is still pending. A later turn's parts follow the answer and never hold up its done mark.
fn answered(parts: &[PartRow], idx: i64) -> bool {
    !parts
        .iter()
        .any(|p| p.idx > idx && p.state == "pending" && p.turn == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::pipeline::key;

    #[test]
    fn refused_follow_ups_back_off_across_ordinary_posting_rounds() {
        let mut deliveries = HashMap::new();
        let key = key("101~012345abcdef");
        let pending = HashSet::from([(&key.0, &key.1)]);
        deliveries.insert(key.clone(), Delivery::default());
        let now = Instant::now();
        for seconds in [3, 6, 12, 24, 48, 96, 192, 300, 300] {
            deliveries.get_mut(&key).unwrap().defer_follow_up(now);
            keep_only(&mut deliveries, &pending);
            let (due, _) = deliveries[&key].retry.as_ref().unwrap();
            assert_eq!(*due - now, Duration::from_secs(seconds));
        }
        keep_only(&mut deliveries, &HashSet::new());
        assert!(deliveries.is_empty());
    }

    #[test]
    fn stuck_deliveries_are_forgotten_once_settled() {
        let mut deliveries = HashMap::new();
        let (room, message) = key("101");
        deliveries.insert((room.clone(), message.clone()), Delivery::default());
        for n in 0..1000 {
            deliveries.insert((format!("chat{n}"), message.clone()), Delivery::default());
            keep_only(&mut deliveries, &HashSet::from([(&room, &message)]));
        }
        assert_eq!(deliveries.len(), 1);
        assert!(deliveries.contains_key(&(room, message)));
        keep_only(&mut deliveries, &HashSet::new());
        assert!(deliveries.is_empty());
    }

    fn part(idx: i64, turn: i64) -> PartRow {
        PartRow {
            idx,
            text: String::new(),
            nonce: format!("n{idx}"),
            destination: None,
            state: "pending".into(),
            uncertain: false,
            retry_done: false,
            attempted_ms: None,
            turn,
            files: None,
        }
    }

    #[test]
    fn the_done_mark_never_waits_behind_a_later_turn() {
        let parts = [part(0, 0), part(1, 0), part(2, 1), part(3, 2)];
        assert!(!answered(&parts, 0), "the answer's second part is pending");
        assert!(answered(&parts, 1), "only later turns are still to post");
        assert!(answered(&parts, 2));
    }
}
