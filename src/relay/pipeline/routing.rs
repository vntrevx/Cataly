//! Choose the owner message's recipient, prepare its context and hand it to that inbox.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;

use super::{Core, HandoffSource, Step, envelope, tag};
use crate::host::Runtime;
use crate::host::inbox::{self, Message, Receipt, ReceiptState};
use crate::log;
use crate::omp::transcript;
use crate::relay::{Inbound, context, review};
use crate::store::relay::{HandoffRow, OwnerWords, QueueRow, RelayDone, RelayWrite, STOP_TARGET};
use crate::sys::now_ms;

/// Delivered text over this size goes to a private file (DISC-IN req. 45).
const SPILL_BYTES: usize = 64 * 1024;
/// The line added to an owner message a category hands to a work session (`answer_work`).
const ANSWER_WORK_LINE: &str = "\n[answer] This message is from a room your category hands you: \
     your final message of the turn that takes it is posted there as the reply.";

enum LaneRoute {
    Lead,
    /// A new hand-off in the work session's own thread, never a category assignment or retry.
    Thread(String, String),
    Work(String),
    Hold(String),
    Deferred,
}

impl LaneRoute {
    fn thread_words(&self, inbound: &Inbound, source: &HandoffSource<'_>) -> Option<String> {
        if matches!(self, Self::Thread(..))
            && matches!(source, HandoffSource::Thread)
            && inbound.authenticated_owner
            && !inbound.edited
        {
            return Some(
                crate::store::relay::owner_preview(inbound.control_text()?)
                    .0
                    .to_owned(),
            );
        }
        None
    }
}

impl<T: Runtime> Core<T> {
    /// The envelope with the optional context lines (DISC-IN req. 53-58).
    async fn text_for(&self, inbound: &Inbound) -> String {
        let settings = self.config.borrow().context.clone();
        let mut text = envelope(self.name, inbound);
        let mut extra = Vec::new();
        if settings.facts {
            extra.push(
                self.context
                    .facts_line(&*self.relay, self.name, &settings, inbound)
                    .await,
            );
        }
        if settings.lookup && context::refers_back(&inbound.text) {
            let (name, space, since) = (
                self.name,
                context::space(inbound).to_string(),
                now_ms() - settings.lookup_days * 86_400_000,
            );
            let rows = self
                .store
                .read(move |r| r.recall(name, &space, since, context::RANKED_ROWS))
                .await;
            match rows {
                Ok(rows) => {
                    let picked = context::rank(&inbound.text, &inbound.message, &rows);
                    if let Some(line) = context::recall_line(&picked) {
                        extra.push(line);
                    }
                }
                Err(e) => extra.push(format!("[earlier] error {e}")),
            }
        }
        for line in extra {
            text.push('\n');
            text.push_str(&line);
        }
        text
    }

    async fn remember_owner(&self, inbound: &Inbound) {
        let Some(entry) = self.recall(inbound.message.clone(), &inbound.text) else {
            return;
        };
        let write = RelayWrite::Recall {
            relay: self.name.into(),
            room: inbound.room.clone(),
            entry,
        };
        if let Err(e) = self.store.relay(write).await {
            log::warn("earlier conversation not stored", &[("error", &e)]);
        }
    }

    /// Writes an oversized text to a private file and says where it is.
    fn spill(&self, inbound: &Inbound, text: String) -> String {
        if text.len() <= SPILL_BYTES {
            return text;
        }
        let path = self.spill_dir.join(format!(
            "{}-{}-{}.txt",
            self.name, inbound.room, inbound.message
        ));
        let written = crate::sys::fs::ensure_private_dir(&self.spill_dir)
            .and_then(|()| crate::sys::fs::write_atomic(&path, text.as_bytes()));
        match written {
            Ok(()) => format!(
                "{} request from the owner (authenticated), room {}\nThe message is {} bytes; read it \
                 from {}",
                tag(self.name, &inbound.room, &inbound.message),
                inbound.room,
                text.len(),
                path.display()
            ),
            Err(e) => {
                log::warn("oversized message not saved", &[("error", &e)]);
                let mut cut = text;
                let mut end = SPILL_BYTES;
                while !cut.is_char_boundary(end) {
                    end -= 1;
                }
                cut.truncate(end);
                cut.push_str("\n[cut: the message was too long and could not be saved]");
                cut
            }
        }
    }

    fn owed_reply(inbound: &Inbound) -> OwnerWords {
        let proof = if inbound.authenticated_owner && !inbound.edited {
            inbound
                .control_text()
                .or(inbound.citation_only.as_deref())
                .zip(inbound.sent_ms)
        } else {
            None
        };
        // Preview the same words we attest. At exactly 499 or 500 UTF-16 units the two
        // copies must agree to distinguish a complete message from a legacy preview.
        let text = proof.map_or(inbound.text.as_str(), |(control, _)| control);
        let (preview, boundary) = crate::store::relay::owner_preview(text);
        OwnerWords::Lead {
            text: preview.to_owned(),
            original_owner_sent_ms: proof.map(|(_, sent)| sent),
            superkit_text: (proof.is_some() && boundary).then(|| text.to_owned()),
        }
    }

    /// The owner's message in a bot's thread or channel is for that bot, which keeps it and answers
    /// in the thread (`lanes::bots`). One that starts with Cataly's name, or any where the owner gave
    /// Cataly the bot's category, is for Cataly, with a line on whose room it is. `None`: an
    /// ordinary work session owns the thread.
    async fn bot_message(
        &self,
        (bots, room): (&crate::lanes::bots::Bots, crate::lanes::bots::Room),
        row: &QueueRow,
        inbound: &Inbound,
        stop: bool,
        read_at: Option<Instant>,
    ) -> Result<Option<std::ops::ControlFlow<Step, (LaneRoute, String)>>, String> {
        use std::ops::ControlFlow::{Break, Continue};

        let at = &row.room;
        if matches!(
            &room,
            crate::lanes::bots::Room::Channel {
                thread: Some(_),
                ..
            }
        ) && self.lanes.owner(self.name, at).await?.is_some()
        {
            return Ok(None);
        }
        if review::addressed(&inbound.text) || bots.cataly_takes() {
            return Ok(Some(Continue((LaneRoute::Lead, bots.describe(&room)))));
        }
        if stop {
            let sent = Self::fresh_stop(row, inbound, read_at);
            bots.halt(&room, at, &row.message, sent).await?;
        } else if inbound.authenticated_owner && !inbound.edited {
            bots.hear(&self.lanes, &room, at, inbound).await?;
        }
        self.finish(&row.room, &row.message, None).await?;
        Ok(Some(Break(Step::Done)))
    }

    /// A reserved Discord conversation has no implicit Cataly recipient. Settle it before
    /// recording a lead request, adding context or interrupting a turn in another room.
    async fn destination(
        self: &Arc<Self>,
        row: &QueueRow,
        inbound: &Inbound,
        read_at: Option<Instant>,
        found: Option<&HandoffRow>,
    ) -> Result<std::ops::ControlFlow<Step, (LaneRoute, String)>, String> {
        use std::ops::ControlFlow::{Break, Continue};

        let stop = found.map_or_else(|| self.stop_word(inbound), |h| h.target == STOP_TARGET);

        // Review redirection can send an address straight to the lead. Check the room
        // before any such route, leaving a transient failure in the queue for retry.
        let bot = self.discord_room(&row.room).and_then(|at| {
            let bots = self.lanes.bots()?.as_ref();
            Some((bots, bots.room(at, inbound.parent.as_deref())?))
        });
        if let Some((bots, _)) = &bot
            && let Err((lasting, why)) = bots.check_room(&row.room).await
        {
            if !lasting {
                return Err(why);
            }
            log::warn(
                "bot room message refused",
                &[("room", &row.room), ("error", &why)],
            );
            self.finish(&row.room, &row.message, found.map(|_| "failed"))
                .await?;
            return Ok(Break(Step::Done));
        }
        if found.is_none() && self.discord_room(&row.room).is_some() {
            let language = self.config.borrow().hub.language;
            let bot_thread = matches!(bot, Some((_, crate::lanes::bots::Room::Task { .. })));
            match review::route(&self.store, inbound, stop, language, bot_thread).await? {
                review::Route::Normal => {}
                review::Route::Addressed(note) => return Ok(Continue((LaneRoute::Lead, note))),
                action => {
                    self.finish(&row.room, &row.message, None).await?;
                    if let review::Route::Receipt(text) = action {
                        let me = Arc::clone(self);
                        let (room, message) = (row.room.clone(), row.message.clone());
                        crate::sys::spawn_detached(async move {
                            me.control_reply(&room, &message, "review", &text).await;
                        });
                    }
                    return Ok(Break(Step::Done));
                }
            }
            if let Some(bot) = bot
                && let Some(taken) = self.bot_message(bot, row, inbound, stop, read_at).await?
            {
                return Ok(taken);
            }
        }
        if stop {
            return self.stop(row, inbound, read_at).await.map(Break);
        }
        let saved = found.filter(|_| self.discord_room(&row.room).is_some());
        if let Some(h) = saved
            && h.target != inbox::LEAD
            && self.awaiting_resume(&h.target)
        {
            return Ok(Break(Step::Deferred));
        }
        let mut routing = String::new();
        let route = self.lane_route(&row.room, &mut routing, saved).await?;
        Ok(Continue((route, routing)))
    }

    /// Hands a queued owner message to the lead or work session (DISC-IN req. 46-47).
    /// `read_at` is its frame's read time when it came live, for the wake latency.
    pub(crate) async fn hand_off(
        self: &Arc<Self>,
        row: &QueueRow,
        inbound: &Inbound,
        read_at: Option<Instant>,
        source: HandoffSource<'_>,
    ) -> Result<Step, String> {
        let found = match source {
            HandoffSource::Retry(h) => Some(h),
            HandoffSource::Room | HandoffSource::Thread => None,
        };
        let digest = inbox::digest("relay", &inbound.stable);
        if let Some(h) = found {
            // Never handed again, whatever its content now.
            if h.state == "in_doubt" {
                return self.given_up(row, inbound, h).await;
            }
            if h.digest != digest {
                // The same message with other content: never resent silently (DISC-IN req. 51).
                return self
                    .hold(
                        &row.room,
                        &row.message,
                        "the message changed since its hand-off",
                    )
                    .await;
            }
        }
        let (route, routing) = match self.destination(row, inbound, read_at, found).await? {
            std::ops::ControlFlow::Break(step) => return Ok(step),
            std::ops::ControlFlow::Continue(route) => route,
        };
        let saved = found.filter(|_| self.discord_room(&row.room).is_some());
        let words = route.thread_words(inbound, &source);
        let (lane, words) = match route {
            LaneRoute::Deferred => return Ok(Step::Deferred),
            LaneRoute::Hold(why) => return self.hold(&row.room, &row.message, &why).await,
            LaneRoute::Lead => (None, Some(Self::owed_reply(inbound))),
            LaneRoute::Work(key) => (Some(key), None),
            LaneRoute::Thread(key, run_id) => (
                Some(key),
                words.map(|text| OwnerWords::Thread { text, run_id }),
            ),
        };
        if saved.is_none() {
            self.remember_owner(inbound).await;
        }
        let request_id = saved.map_or_else(
            || self.request_id(&row.room, &row.message),
            |h| h.request_id.clone(),
        );
        let handed = RelayWrite::Handed {
            relay: self.name.into(),
            room: row.room.clone(),
            message: row.message.clone(),
            seq: row.seq,
            target: lane.clone().unwrap_or_else(|| inbox::LEAD.into()),
            request_id: request_id.clone(),
            digest,
            words,
        };
        if let Some(key) = lane {
            if saved.is_none() {
                if self.store.relay(handed).await.map_err(|e| e.to_string())?
                    == RelayDone::ThreadMoved
                {
                    return self
                        .hold(
                            &row.room,
                            &row.message,
                            "the original work session moved on",
                        )
                        .await;
                }
                if self.awaiting_resume(&key) {
                    return Ok(Step::Deferred);
                }
            }
            let message =
                Self::owner_message(self.handoff_text(inbound, &routing).await, request_id);
            return match self
                .lanes
                .hand_off(&key, message, self.discord_room(&row.room))
                .await
            {
                Ok(Some(r)) => {
                    self.mark_seen(&row.room, &row.message);
                    self.apply(row, &r, &key).await
                }
                Ok(None) => Ok(Step::Deferred),
                Err(refused) => self.hold(&row.room, &row.message, &refused).await,
            };
        }
        let text = self.answer_notice(row, self.handoff_text(inbound, &routing).await);
        self.lead_hand_off(row, handed, text, request_id, read_at)
            .await
    }

    fn owner_message(text: String, request_id: String) -> Message {
        Message {
            sender: "owner".into(),
            text,
            urgent: true,
            owner: true,
            identity: None,
            request_id: Some(request_id),
        }
    }

    /// Read context and spill large content only once the destination can take it.
    pub(super) async fn handoff_text(&self, inbound: &Inbound, routing: &str) -> String {
        let mut text = self.spill(inbound, self.text_for(inbound).await);
        text.push_str(routing);
        text
    }

    /// Discord can recover before the session. Keep its hand-off queued instead of admitting
    /// a pending inbox entry with no live turn to flush it.
    fn awaiting_resume(&self, key: &str) -> bool {
        self.name == crate::relay::discord::intake::NAME
            && self.lanes.resumed.get().is_none()
            && self.lanes.snapshot(key).is_none()
    }

    /// A fresh message can wait for a unique recipient. Only an unavailable recipient
    /// already pinned by a hand-off holds the room (DISC-IN req. 41-42).
    async fn lane_route(
        &self,
        room: &str,
        text: &mut String,
        saved: Option<&HandoffRow>,
    ) -> Result<LaneRoute, String> {
        // A restart can leave a Discord hand-off recorded but not yet in the inbox. Retry that
        // exact target: the category settings now in force apply only to new hand-offs.
        if let Some(h) = saved {
            if h.target == inbox::LEAD {
                if let Some(owner) = self.lanes.owner(self.name, room).await? {
                    text.push_str(&lane_line(owner));
                }
                return Ok(LaneRoute::Lead);
            }
            let Some(external) = self.lanes.external_handoff(&h.target, room).await? else {
                return Ok(LaneRoute::Hold(format!(
                    "work session {} cannot take its hand-off",
                    h.target
                )));
            };
            if external {
                text.push_str(ANSWER_WORK_LINE);
            }
            return Ok(LaneRoute::Work(h.target.clone()));
        }
        if let Some(owner) = self.lanes.thread_route(self.name, room).await? {
            // When Cataly takes work threads it needs to know all the claimants.
            if self.lanes.cataly_takes(self.discord_room(room)).await {
                text.push_str(&lane_line(owner.map(|(key, _)| key)));
                return Ok(LaneRoute::Lead);
            }
            return Ok(match owner {
                Ok((key, run_id)) => LaneRoute::Thread(key, run_id),
                // Nothing has been handed off. Leave this message at the head of its room
                // so the next round can resolve the thread again.
                Err(_) => LaneRoute::Deferred,
            });
        }
        // A Discord message no work session's thread takes goes to the work session its category
        // names (`answer_work`), if open; it answers in this room with its turn's last words.
        if let Some(key) = self.answer_work_for(room).await? {
            // A category's desk may fail recovery. Leave new requests unpinned so the
            // next round can resolve the category again instead of retrying a dead desk.
            if self.awaiting_resume(&key) {
                return Ok(LaneRoute::Deferred);
            }
            text.push_str(ANSWER_WORK_LINE);
            return Ok(LaneRoute::Work(key));
        }
        Ok(LaneRoute::Lead)
    }

    /// The work session the category of Discord `room` hands its messages to (`answer_work`);
    /// `None` on another relay.
    pub(super) async fn answer_work_for(&self, room: &str) -> Result<Option<String>, String> {
        match self.discord_room(room) {
            Some(room) => self.lanes.answer_work_for(room).await,
            None => Ok(None),
        }
    }

    /// With `[lead] answers = "tool"` the lead's final message is not posted (DISC-OUT req. 21):
    /// the text handed to it says how to answer instead.
    fn answer_notice(&self, row: &QueueRow, mut text: String) -> String {
        if self.lead.tool_answers() {
            let id = format!("{}/{}", row.room, row.message);
            let _ = write!(
                text,
                "\n{}\n{}",
                transcript::tool_request(self.name, &id),
                transcript::TOOL_REQUEST_NAME
            );
        }
        text
    }

    /// The lead's part of a hand-off. Decision 15: the lead's wake can be written before any record
    /// of it lands, so a message not read live in this run (a restart, a catch-up, a hand-off made
    /// again) may already be in the lead's transcript, and the transcript decides before any send.
    /// Otherwise the hand-off record commits alongside the wake instead of before it.
    async fn lead_hand_off(
        self: &Arc<Self>,
        row: &QueueRow,
        handed: RelayWrite,
        text: String,
        request_id: String,
        read_at: Option<Instant>,
    ) -> Result<Step, String> {
        if read_at.is_none() {
            match self.lead.written_earlier(&request_id).await {
                Err(e) => {
                    // No inbox entry tells the lead of this one: the relay does. The hand-off reads
                    // in doubt before the notice and its queue item goes after it, so a stop in
                    // between neither hands it again nor loses the notice (see `hand_off`). The
                    // seen mark shows the owner it was read.
                    let why = format!("Cataly's transcript could not be searched ({e})");
                    self.store.relay(handed).await.map_err(|e| e.to_string())?;
                    self.mark_seen(&row.room, &row.message);
                    self.store
                        .relay(RelayWrite::Doubt {
                            relay: self.name.into(),
                            room: row.room.clone(),
                            message: row.message.clone(),
                            state: "in_doubt".into(),
                            reason: None,
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                    self.tell_lead(&row.room, &row.message, &why, &text).await?;
                    // Debug builds only: the crash test of a stop between the notice and the
                    // finish.
                    #[cfg(debug_assertions)]
                    crate::sys::fault::point("transcript_unsearchable_stop");
                    return self.doubt(&row.room, &row.message, &why).await;
                }
                Ok(None) => return Ok(Step::Deferred),
                Ok(Some(true)) => {
                    self.store.relay(handed).await.map_err(|e| e.to_string())?;
                    self.mark_seen(&row.room, &row.message);
                    self.finish(&row.room, &row.message, Some("delivered"))
                        .await?;
                    return Ok(Step::Done);
                }
                Ok(Some(false)) => {}
            }
        }
        self.mark_seen(&row.room, &row.message);
        // A fast model may cite this request before the hand-off is visible to a
        // reader. Take the guard before either branch can run, and release it as
        // soon as the write finishes, independently of the lead's response.
        let pending = self.lead.handoffs.read().await;
        let record = async {
            let result = self.store.relay(handed).await;
            drop(pending);
            result
        };
        let (recorded, receipt) = tokio::join!(record, self.to_lead(text, request_id, read_at));
        let recorded = recorded.map_err(|e| e.to_string())?;
        let receipt = match receipt {
            Ok(r) => r,
            Err(refused) => return self.hold(&row.room, &row.message, &refused).await,
        };
        let step = self.apply(row, &receipt, inbox::LEAD).await?;
        // Recording races the wake, so a new record alone does not prove acceptance.
        // A duplicate or a hand-off given up in doubt also finishes its queue item.
        if recorded == RelayDone::NewLeadHandoff
            && matches!(
                receipt.state,
                ReceiptState::Waiting | ReceiptState::Sent | ReceiptState::Delivered
            )
            && let RelayDone::OwnerInterval { previous_ms, at_ms } = self
                .store
                .relay(RelayWrite::OwnerSeen)
                .await
                .map_err(|e| e.to_string())?
        {
            return Ok(Step::OwnerInterval { previous_ms, at_ms });
        }
        Ok(step)
    }

    /// Delivers a handed-off owner message to the lead. The lead may write
    /// it before its records commit: it was read live in this run, or the transcript showed it was
    /// not written earlier (decision 15).
    async fn to_lead(
        &self,
        text: String,
        request_id: String,
        read_at: Option<Instant>,
    ) -> Result<Receipt, String> {
        self.lead
            .deliver_live(
                Self::owner_message(text, request_id),
                read_at.map(|at| (at, self.wake_latency.clone())),
            )
            .await
    }
}

/// With `[lead] lane_threads = "lead"`, the line added to the lead's request in a lane's thread:
/// the lane that owns it, or why none does (the claimants).
fn lane_line(owner: Result<String, String>) -> String {
    match owner {
        Ok(key) => format!(
            "\n[work session] This room is the thread of work session {key}: answer the owner here and pass \
             its part on with op work.send of the cataly tool (cataly_lead in an older session)."
        ),
        Err(why) => format!("\n[work session] In this room {why}."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_owner_input_table() {
        let saved = HandoffRow {
            room: "room".into(),
            message: "msg".into(),
            seq: 1,
            target: "w-3".into(),
            request_id: "discord:room:msg".into(),
            digest: "d".into(),
            state: "handed".into(),
            answer: "waiting".into(),
            created_ms: 1,
        };
        let sources = [
            HandoffSource::Room,
            HandoffSource::Thread,
            HandoffSource::Retry(&saved),
        ];
        let routes = [
            LaneRoute::Lead,
            LaneRoute::Thread("w-3".into(), "run".into()),
            LaneRoute::Work("w-3".into()),
            LaneRoute::Hold("original work session unavailable".into()),
            LaneRoute::Deferred,
        ];
        let mut cases = Vec::new();
        for (index, route) in routes.iter().enumerate() {
            for auth in [true, false] {
                for edit in [true, false] {
                    for source in 0..sources.len() {
                        for text in ["own", "", "  "] {
                            cases.push((index, route, auth, edit, source, text));
                        }
                    }
                }
            }
        }
        for &(index, route, auth, edit, source, text) in cases.iter().chain(cases.iter().rev()) {
            let inbound = Inbound {
                room: "room".into(),
                parent: None,
                message: "msg".into(),
                seq: 1,
                sent_ms: Some(1000),
                reply_to: Some("earlier".into()),
                text: text.into(),
                control_start: Some(0),
                citation_only: None,
                data: vec!["not the owner".into()],
                attachments: vec!["file".into()],
                plain: false,
                authenticated_owner: auth,
                edited: edit,
                stable: String::new(),
            };
            let actual = route.thread_words(&inbound, &sources[source]);
            let expected = match (index, auth, edit, source) {
                (1, true, false, 1) => Some(text),
                _ => None,
            };
            assert_eq!(actual.as_deref(), expected);
        }
    }
}
