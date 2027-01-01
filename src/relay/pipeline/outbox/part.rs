//! One external post: pin before sending, respect nonce and room policy, then record the result.

use std::time::Instant;

use super::{Core, RoomMove, Target};
use crate::host::{Runtime, inbox};
use crate::log;
use crate::relay::PartOutcome;
use crate::relay::pipeline::promise_outbox;
use crate::store::relay::{HandoffRow, PartRow, RelayWrite};
use crate::sys::now_ms;

impl<T: Runtime> Core<T> {
    /// Posts `part` in `room`, with the files it carries (EVR req. 68).
    async fn send(&self, room: &str, reply_to: Option<&str>, part: &PartRow) -> PartOutcome {
        let send = async {
            match &part.files {
                Some(files) => {
                    let paths: Vec<String> = serde_json::from_str(files).unwrap_or_default();
                    self.relay
                        .post_files(room, &part.text, &part.nonce, &paths)
                        .await
                }
                None => {
                    self.relay
                        .post(room, reply_to, &part.text, &part.nonce)
                        .await
                }
            }
        };
        if part.uncertain {
            crate::relay::discord::replay(part.attempted_ms, send)
                .await
                .unwrap_or_else(|| PartOutcome::Uncertain("nonce window elapsed".into()))
        } else {
            send.await
        }
    }

    /// A thread started from the request shares its channel's audience, even before
    /// intake sees it. A failed check must not send the answer to a fallback room.
    async fn bot_refusal(&self, h: &HandoffRow, target: &Target) -> Option<PartOutcome> {
        let at = self.discord_room(&h.room)?;
        let bots = self.lanes.bots()?;
        let room = target
            .room
            .as_deref()
            .filter(|t| !self.relay.started_from(t, &h.message));
        match bots.check_reply(room.unwrap_or(at)).await {
            Ok(()) => None,
            Err((false, why)) => Some(PartOutcome::Rejected(why)),
            Err((true, why)) => {
                log::warn("bot room reply refused", &[("room", &at), ("error", &why)]);
                Some(PartOutcome::SourceGone)
            }
        }
    }

    /// Posts one part where the answer goes: in the room bound to the request without a reply, else
    /// in the request's room with the first part (or the first part moved there, after a note
    /// pointing back to where the answer began) as the reply. A later turn's part is never a reply.
    pub(super) async fn post_part(
        &self,
        h: &HandoffRow,
        source: &str,
        part: &PartRow,
        target: &mut Target,
        movement: &mut Option<RoomMove>,
    ) -> Result<Option<PartOutcome>, String> {
        let suffix = source.strip_prefix(&h.message).unwrap_or(source);
        let may_move = !promise_outbox(suffix);
        if part.uncertain {
            let duplicate_safe = self.post.repeatable
                && crate::relay::discord::replay_window(part.attempted_ms).is_some();
            if !crate::sys::retry_once(part.retry_done, duplicate_safe) {
                return Ok(Some(PartOutcome::Uncertain(
                    "earlier attempt is in doubt".into(),
                )));
            }
        }
        loop {
            // A try the exit would cut leaves its part in doubt for no reason; one under way
            // finishes, and the rest waits for the next start.
            if *self.stop.borrow() {
                return Ok(None);
            }
            if let Some(refusal) = self.bot_refusal(h, target).await {
                return Ok(Some(refusal));
            }
            let moved = target.room.is_none() && target.moved_from.is_some();
            if moved && !target.noted {
                self.post_moved_note(h, source, target).await;
            }
            let (room, reply_to) = target.room.as_deref().map_or_else(
                || {
                    let reply = part.turn == 0 && (part.idx == 0 || moved);
                    (h.room.as_str(), reply.then_some(h.message.as_str()))
                },
                |room| (room, None),
            );
            let state = |uncertain| self.part_state(h, source, part, room, uncertain);
            // Commit before the external effect. A crash at any later point keeps this pin.
            self.store
                .relay(state(true))
                .await
                .map_err(|e| e.to_string())?;
            // The next words may answer this post, even if its receipt is lost.
            // Retire an unanswered counts question before the platform can show it.
            self.guidance.posted(room, None, now_ms());
            let posting = Instant::now();
            let outcome = self.send(room, reply_to, part).await;
            if matches!(outcome, PartOutcome::Posted { .. }) {
                self.answer_latency.post.record(posting.elapsed());
            }
            if !part.uncertain
                && matches!(
                    outcome,
                    PartOutcome::Rejected(_) | PartOutcome::Closed(_) | PartOutcome::SourceGone
                )
            {
                self.store
                    .relay(state(false))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let bound = target.room.is_some();
            match outcome {
                PartOutcome::Closed(why) | PartOutcome::Rejected(why) if part.uncertain => {
                    return Ok(Some(PartOutcome::Uncertain(format!(
                        "earlier attempt in {room} remains in doubt: {why}"
                    ))));
                }
                PartOutcome::SourceGone if part.uncertain => {
                    return Ok(Some(PartOutcome::Uncertain(
                        "the source is gone but the earlier attempt remains in doubt".into(),
                    )));
                }
                // The room bound to the request takes no posts at all (gone, locked, no access):
                // this part and the rest go to the request's room, this part as the reply.
                PartOutcome::Closed(why) if bound && may_move => {
                    *movement = Some(RoomMove::new(room, "closed", &why, part.idx));
                    log::warn(
                        "answer room closed; the rest of the answer goes to the request's room",
                        &[
                            ("message", &h.message),
                            ("part", &part.idx),
                            ("reason", &why),
                        ],
                    );
                    *target = Target {
                        moved_from: target.room.take().filter(|_| part.idx > 0),
                        ..Target::default()
                    };
                }
                // Nothing was created there and nothing is in doubt: the first part goes as the
                // linked reply in the request's room after all, with the same nonce.
                PartOutcome::Rejected(why)
                    if bound && may_move && part.idx == 0 && self.post.refused_fallback =>
                {
                    *movement = Some(RoomMove::new(room, "refused the answer", &why, part.idx));
                    log::warn(
                        "answer room refused the answer; replying in the request's room",
                        &[("message", &h.message), ("reason", &why)],
                    );
                    *target = Target::default();
                }
                PartOutcome::Posted { id, linked } => {
                    // In the room bound to the request the first part answers it as a linked
                    // reply would (DISC-OUT req. 25, 33).
                    let linked = linked || (bound && part.idx == 0);
                    if !bound && target.moved_from.is_some() {
                        target.moved_from = None;
                    }
                    return Ok(Some(PartOutcome::Posted { id, linked }));
                }
                other => return Ok(Some(other)),
            }
        }
    }

    /// The pin of `part` in `destination` before its try: committed before the external effect, so
    /// a crash at any later point keeps it (`uncertain` while the try runs).
    fn part_state(
        &self,
        h: &HandoffRow,
        source: &str,
        part: &PartRow,
        destination: &str,
        uncertain: bool,
    ) -> RelayWrite {
        RelayWrite::PartState {
            relay: self.name.into(),
            room: h.room.clone(),
            source: source.to_string(),
            idx: part.idx,
            destination: destination.to_string(),
            uncertain,
        }
    }

    /// Stores the confirmation of one part.
    pub(super) async fn record_posted_part(
        &self,
        h: &HandoffRow,
        source: &str,
        part: &PartRow,
        remote: String,
        linked: bool,
        (room, count): (&str, usize),
    ) -> Result<(), String> {
        let invitation = (h.target == inbox::LEAD
            && count == 1
            && part.turn == 0
            && part.files.is_none()
            && !part.uncertain
            && crate::relay::guidance::invitation(&part.text))
        .then(|| remote.clone());
        self.store
            .relay(RelayWrite::PartDone {
                relay: self.name.into(),
                room: h.room.clone(),
                source: source.into(),
                idx: part.idx,
                remote,
                linked,
            })
            .await
            .map_err(|e| e.to_string())?;
        if invitation.is_some() {
            self.guidance.posted(room, invitation, now_ms());
        }
        Ok(())
    }

    /// Posts the note pointing back to the room the rest of the answer to `h` moved from
    /// ([`crate::relay::Relay::moved_note`]): its own message with its own nonce, tried once per delivery and
    /// never in the place of a part, so no part's text changes and a failed note holds nothing up.
    async fn post_moved_note(&self, h: &HandoffRow, source: &str, target: &mut Target) {
        target.noted = true;
        let Some(note) = target
            .moved_from
            .as_deref()
            .and_then(|from| self.relay.moved_note(from))
        else {
            return;
        };
        let nonce = self.relay.nonce(&h.room, &format!("{source}~moved"), 0);
        self.guidance.posted(&h.room, None, now_ms());
        let outcome = self.relay.post(&h.room, None, &note, &nonce).await;
        if !matches!(outcome, PartOutcome::Posted { .. }) {
            log::warn(
                "note on the moved answer not posted; the rest goes on",
                &[
                    ("message", &h.message),
                    ("outcome", &format!("{outcome:?}")),
                ],
            );
        }
    }
}
