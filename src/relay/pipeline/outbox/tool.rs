//! Match lead tool calls to their durable answer or follow-up and report the immediate outcome.

use std::sync::Arc;

use super::{Core, RoomMove, last_tried, unresolved};
use crate::host::{Runtime, inbox};
use crate::log;
use crate::relay::intake::{AnswerText, LeadAnswer, Shared};
use crate::relay::pipeline::{
    OCCURRENCE_PROGRESS, follow_up_outbox, occurrence_suffix, outbox_hash, tag,
};
use crate::relay::text::SplitPart;
use crate::store::relay::{
    FINAL_SUFFIX, HandoffRow, PROGRESS_SUFFIX, PartRow, RESTART_RESULT_SUFFIX, RelayWrite,
};
use crate::sys::secrets;

/// A follow-up as [`Core::store_follow_up`] leaves it.
enum FollowUp {
    /// Stored and to be posted under its source (the second field): its request's hand-off as it
    /// is being posted.
    Stored(HandoffRow, String),
    /// Posted in whole already: nothing is posted again.
    Posted(String),
}

impl<T: Runtime> Core<T> {
    /// Takes the answers the lead gave with its tool and tells it each outcome (DISC-OUT req. 21).
    pub(in crate::relay) async fn lead_answers(self: &Arc<Self>, shared: &Shared) {
        for mut a in shared.take_answers() {
            let outcome = self.lead_answer(&mut a).await;
            // The lead stopped waiting (its call timed out): the outcome is only logged.
            if let Err(Err(why) | Ok(why)) = a.done.send(outcome) {
                log::info(
                    "answer outcome not read by Cataly",
                    &[("message", &a.message), ("outcome", &why)],
                );
            }
        }
    }

    /// The lead's answer to the owner message `message` in `room`, posted where its auto answer
    /// would go (or in `to`). The first is stored in the outbox like an auto answer, so it is posted
    /// once, in parts, and settles the owed reply; a later one is a follow-up posted at once. Named
    /// `files` go as one more part after the text: the line naming them (EVR req. 68). With an
    /// `occurrence` (a timer's), the answer is a follow-up of its own: the same text under another
    /// occurrence posts again, under the same one it is a repeat.
    async fn lead_answer(self: &Arc<Self>, answer: &mut LeadAnswer) -> Result<String, String> {
        let (room, message) = (answer.room.as_str(), answer.message.as_str());
        let tag = tag(self.name, room, message);
        // A message in doubt may have reached the lead, which was told of it: it may answer.
        let h = self
            .handoff(room, message)
            .await?
            .filter(|h| {
                h.target == inbox::LEAD
                    && matches!(h.state.as_str(), "handed" | "delivered" | "in_doubt")
            })
            .ok_or_else(|| format!("{tag} is not an owner message handed to Cataly"))?;
        // A reset or a work-thread claim can overtake a queued result. Check even
        // cancellations in the intake round that holds the binding until posting ends.
        if let AnswerText::Switch { route, .. } = &mut answer.text {
            answer.to = Some(route.destination(&self.store, &self.lanes).await?);
        }
        let text = match &answer.text {
            AnswerText::Plain(text)
            | AnswerText::Guidance { text, .. }
            | AnswerText::Switch { text, .. } => text,
        };
        // Masked before it is split, stored or compared, as an automatic answer is.
        let masked = secrets::mask(text);
        let text: &str = &masked;
        let (parts, files) = self.answer_parts(answer, text)?;
        // A preview explicitly pins even the source room. A thread opened meanwhile
        // must not silently acquire permission to display the edits.
        let to = answer
            .to
            .as_deref()
            .filter(|t| *t != room || matches!(answer.text, AnswerText::Guidance { .. }));
        let named = self.named_answer_room(answer);
        if h.answer == "dropped" {
            return Err(format!(
                "{tag} was deleted or is no longer available: nothing posted"
            ));
        }
        // An answer with its own occurrence is always a follow-up, kept under that occurrence: the
        // first call posts it, any later one with the same occurrence is its repeat, whatever its
        // text (never the request's reply, which a plain answer gives).
        let occurrence = answer.occurrence.is_some();
        if !occurrence && !answer.restart_result && !answer.progress && h.answer == "waiting" {
            return self.first_answer(h, parts, text, to, files).await;
        }
        if (occurrence || answer.progress) && h.answer == "posting" {
            return Err(format!(
                "the answer to {tag} is still being posted: call again for a follow-up once it is out"
            ));
        }
        // The answer's own parts: a later turn's (#313, with `answers = "final"`) follow them under
        // the same source and are no part of the answer a repeat is compared with.
        let first: Vec<PartRow> = self
            .parts_of(room, message)
            .await?
            .into_iter()
            .filter(|p| p.turn == 0)
            .collect();
        if occurrence || answer.progress {
            return self.follow_up(h, &first, &parts, text, answer, files).await;
        }
        if answer.restart_result {
            let allowed = self.restart_result_allowed(&h.room, &h.message).await?;
            if !allowed {
                return Err(format!("{tag} has no dispatched restart follow-up"));
            }
            return self.follow_up(h, &first, &parts, text, answer, files).await;
        }
        // An owed reply let go with nothing posted (DISC-OUT req. 21): a late answer is still the
        // reply, and settles the request as posted.
        if h.answer == "abandoned" && first.is_empty() {
            return self.first_answer(h, parts, text, to, files).await;
        }
        // The same answer again (a retry after a timeout) posts nothing new, and only where it
        // went.
        if !first.is_empty()
            && first
                .iter()
                .map(|p| &p.text)
                .eq(parts.iter().map(|p| &p.text))
            && first.last().and_then(|p| p.files.as_ref()) == files.as_ref()
        {
            if let Some(named) = named {
                let went = match last_tried(&first) {
                    Some(part) => placed(part, room).map(str::to_string),
                    None => self.answer_went(&h, &first).await.map_err(|why| {
                        format!(
                            "where the answer to {tag} went cannot be read now ({why}): try again"
                        )
                    })?,
                };
                same_room(&tag, named, went.as_deref().unwrap_or(room))?;
            }
            return if first.iter().all(|p| p.state == "confirmed") {
                Ok(format!(
                    "this answer to {tag} is already posted: nothing posted again"
                ))
            } else if h.answer == "posting" && !unresolved(&first) {
                Ok(format!(
                    "this answer to {tag} is already stored and still being posted by itself"
                ))
            } else {
                Err(format!(
                    "this answer to {tag} may already be posted, in part or whole (its outcome was uncertain): check the room before posting it again; nothing posted again"
                ))
            };
        }
        // Nothing goes ahead of the answer's remaining parts.
        if h.answer == "posting" {
            return Err(format!(
                "the answer to {tag} is still being posted: call again for a follow-up once it is out"
            ));
        }
        self.follow_up(h, &first, &parts, text, answer, files).await
    }

    fn answer_parts(
        &self,
        answer: &LeadAnswer,
        text: &str,
    ) -> Result<(Vec<SplitPart>, Option<String>), String> {
        let mut parts = self.relay.parts(text)?;
        if let AnswerText::Guidance {
            text: original,
            parts: expected,
        } = &answer.text
        {
            // Check the unbroken text above as well as each actual post. No masking,
            // rendering or further split may change what the owner would approve.
            let changed = "cannot show the exact guidance proposal on this relay";
            if text != original {
                return Err(changed.into());
            }
            if expected.len() > 1 {
                parts.clear();
                for piece in expected.iter() {
                    if secrets::mask(piece) != piece.as_str() {
                        return Err(changed.into());
                    }
                    parts.extend(self.relay.parts(piece)?);
                }
            }
            if !parts.iter().map(|p| &p.text).eq(expected.iter()) {
                return Err(changed.into());
            }
        }
        let files = (!answer.files.is_empty()).then(|| {
            parts.push(
                secrets::mask(&crate::lanes::attach::caption(&answer.files))
                    .into_owned()
                    .into(),
            );
            serde_json::to_string(&answer.files).unwrap_or_default()
        });
        Ok((parts, files))
    }

    /// The first answer: stored in the outbox and posted now, so the owed reply is settled before
    /// the lead's turn goes on; what is not posted now is retried like an auto answer.
    async fn first_answer(
        self: &Arc<Self>,
        h: HandoffRow,
        parts: Vec<SplitPart>,
        text: &str,
        to: Option<&str>,
        files: Option<String>,
    ) -> Result<String, String> {
        let count = parts.len();
        self.store_first_answer(&h, parts, text, to, files).await?;
        let posting = HandoffRow {
            answer: "posting".into(),
            ..h
        };
        let mut moved = None;
        let result = match self
            .post_parts(&posting, &posting.message, true, Some(&mut moved))
            .await
        {
            Ok(_) => {
                self.first_answer_outcome(&posting, count, moved.is_some())
                    .await
            }
            Err(why) => Err(why),
        };
        RoomMove::report(moved, &posting.room, result)
    }

    /// A later answer: stored as its own outbox entry ([`Core::store_follow_up`]) and posted now.
    /// A room that refuses the bot as such sends it to the request's room (DISC-OUT req. 21a).
    async fn follow_up(
        self: &Arc<Self>,
        h: HandoffRow,
        first: &[PartRow],
        parts: &[SplitPart],
        text: &str,
        answer: &LeadAnswer,
        files: Option<String>,
    ) -> Result<String, String> {
        // Neither a timer occurrence nor a progress report settles the request.
        let answers = answer.occurrence.is_none() && !answer.progress;
        let stored = self
            .store_follow_up(h, first, parts, text, answer, files)
            .await?;
        let (posting, source) = match stored {
            FollowUp::Stored(posting, source) => (posting, source),
            FollowUp::Posted(said) => return Ok(said),
        };
        let mut moved = None;
        let result = match self
            .post_parts(&posting, &source, answers, Some(&mut moved))
            .await
        {
            Ok(_) => {
                self.follow_up_outcome(&posting, &source, answer.progress)
                    .await
            }
            Err(why) => Err(why),
        };
        RoomMove::report(moved, &posting.room, result)
    }

    /// Whether the request `message` in `room` has a dispatched restart follow-up.
    async fn restart_result_allowed(&self, room: &str, message: &str) -> Result<bool, String> {
        let (name, room, message) = (self.name, room.to_string(), message.to_string());
        self.store
            .read(move |r| r.restart_result_allowed(name, &room, &message))
            .await
            .map_err(|e| e.to_string())
    }

    /// What came of the first answer to `posting`, `count` parts, once they were tried.
    async fn first_answer_outcome(
        &self,
        posting: &HandoffRow,
        count: usize,
        moved: bool,
    ) -> Result<String, String> {
        let tag = tag(self.name, &posting.room, &posting.message);
        let now = self.handoff(&posting.room, &posting.message).await?;
        match now.map(|h| h.answer).as_deref() {
            Some("posted") if moved => Ok(format!("answer to {tag} posted ({count} part(s))")),
            Some("posted") => Ok(format!(
                "answer to {tag} posted as its reply ({count} part(s))"
            )),
            Some("dropped") => Err(format!(
                "{tag} was deleted or is no longer available: nothing more posted"
            )),
            Some("abandoned") => Err(format!(
                "answer to {tag} may not have been posted (uncertain): check before repeating it"
            )),
            _ if unresolved(&self.parts_of(&posting.room, &posting.message).await?) => {
                Err(format!(
                    "answer to {tag} is uncertain in part: check the room; only parts never tried are retried by themselves"
                ))
            }
            _ if self
                .lookup(&posting.room, &posting.message)
                .lock()
                .await
                .waiting =>
            {
                Ok(format!(
                    "answer to {tag} stored ({count} part(s)); it goes into the thread the work session being opened makes from it, after its kickoff, once that open is done: do not repeat it"
                ))
            }
            _ => Ok(format!(
                "answer to {tag} stored ({count} part(s)); posting failed for now and is retried by itself: do not repeat it"
            )),
        }
    }

    /// Resolve an existing delivery before choosing a new key. Its stored parts
    /// carry the nonces and the destination even for a rejected first attempt.
    async fn follow_up_suffix(
        &self,
        h: &HandoffRow,
        answer: &LeadAnswer,
        text: &str,
        files: Option<&str>,
    ) -> Result<(String, Vec<PartRow>), String> {
        let suffix = if answer.restart_result {
            RESTART_RESULT_SUFFIX.to_string()
        } else if let Some(id) = answer.occurrence.as_deref() {
            occurrence_suffix(id, answer.progress)
        } else {
            let hash = outbox_hash(&format!("{text}{}", files.unwrap_or_default()));
            if answer.progress {
                format!("{PROGRESS_SUFFIX}{hash}")
            } else {
                // A replacement changes abandoned to posted; a failed later turn
                // can change posted back to abandoned. Neither changes a repeat's key.
                let (old, new) = if h.answer == "abandoned" {
                    ("~", FINAL_SUFFIX)
                } else {
                    (FINAL_SUFFIX, "~")
                };
                let previous = format!("{old}{hash}");
                let stored = self
                    .parts_of(&h.room, &format!("{}{previous}", h.message))
                    .await?;
                if !stored.is_empty() {
                    return Ok((previous, stored));
                }
                format!("{new}{hash}")
            }
        };
        let stored = self
            .parts_of(&h.room, &format!("{}{suffix}", h.message))
            .await?;
        // Old writers used the same progress digest without the marker.
        if stored.is_empty()
            && let Some(legacy) = suffix.strip_prefix(OCCURRENCE_PROGRESS)
        {
            let old = format!("{}{legacy}", h.message);
            let parts = self.parts_of(&h.room, &old).await?;
            if !parts.is_empty() {
                return Ok((legacy.to_string(), parts));
            }
        }
        Ok((suffix, stored))
    }

    /// A later answer stored as its own outbox entry (the request's message and a digest of its
    /// text) for the room the answer went to, unless it was stored already: the same text again
    /// posts only what is missing, also after a restart. With an `occurrence` (a timer's) the
    /// entry is that occurrence's, whatever the text: another occurrence is another follow-up, the
    /// same one a repeat.
    async fn store_follow_up(
        &self,
        h: HandoffRow,
        first: &[PartRow],
        parts: &[SplitPart],
        text: &str,
        answer: &LeadAnswer,
        files: Option<String>,
    ) -> Result<FollowUp, String> {
        let tag = tag(self.name, &h.room, &h.message);
        let (suffix, stored) = self
            .follow_up_suffix(&h, answer, text, files.as_deref())
            .await?;
        let source = format!("{}{suffix}", h.message);
        if answer.progress && (stored.is_empty() || stored.iter().any(|p| p.state != "confirmed")) {
            if let Some(id) = &answer.occurrence {
                let final_source = format!("{}{}", h.message, occurrence_suffix(id, false));
                if !self.parts_of(&h.room, &final_source).await?.is_empty() {
                    return Err(format!(
                        "the final reply for this occurrence of {tag} is already stored"
                    ));
                }
            } else if h.answer == "posted" {
                return Err(format!("the final answer to {tag} is already posted"));
            }
        }
        if answer.occurrence.is_none()
            && !answer.restart_result
            && h.answer == "abandoned"
            && stored.is_empty()
        {
            let (name, room, message) = (self.name, h.room.clone(), h.message.clone());
            if self
                .store
                .read(move |r| r.replacement_pending(name, &room, &message))
                .await
                .map_err(|e| e.to_string())?
            {
                return Err(format!("the final answer to {tag} is still being posted"));
            }
        }
        let named = self.named_answer_room(answer);
        let dest = match (last_tried(&stored), named) {
            (Some(part), named) => {
                // The same follow-up again goes only where it went.
                let went = placed(part, &h.room).map(str::to_string);
                if let Some(named) = named {
                    same_room(&tag, named, went.as_deref().unwrap_or(&h.room))?;
                }
                went
            }
            // A room named now goes first, the request's own room included.
            (None, Some(named)) => (named != h.room).then(|| named.to_string()),
            (None, None) => self.answer_went(&h, first).await.map_err(|why| {
                format!("where the answer to {tag} went cannot be read now ({why}): try again, or name the room")
            })?,
        };
        if stored.is_empty() {
            let parts = parts
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    (
                        self.relay.nonce(&h.room, &source, i),
                        p.text.clone(),
                        p.newline_after,
                    )
                })
                .collect();
            self.store
                .relay(RelayWrite::Outbox {
                    recall: self.recall(format!("{}:answer{suffix}", h.message), text),
                    relay: self.name.into(),
                    room: h.room.clone(),
                    source: source.clone(),
                    parts,
                    // Stored with its room, the request's own included: a follow-up never looks
                    // the answer room up again.
                    to: Some(dest.unwrap_or_else(|| h.room.clone())),
                    files,
                })
                .await
                .map_err(|e| e.to_string())?;
        } else if stored.iter().all(|p| p.state == "confirmed") {
            return Ok(FollowUp::Posted(format!(
                "this follow-up to {tag} is already posted: nothing posted again"
            )));
        } else if stored.iter().any(|p| p.state == "dropped") {
            return Err(unsure(&tag));
        }
        let posting = HandoffRow {
            answer: "posting".into(),
            ..h
        };
        Ok(FollowUp::Stored(posting, source))
    }

    /// Repeating a Slack request's channel in `room` is not a destination override. The answer
    /// still belongs to the request's thread; an actual override was rejected at intake.
    fn named_answer_room<'a>(&self, answer: &'a LeadAnswer) -> Option<&'a str> {
        answer
            .to
            .as_deref()
            .filter(|_| self.name != "slack" || !matches!(answer.text, AnswerText::Plain(_)))
    }

    /// A replacement final settles with its last confirmation, including on a later retry.
    async fn follow_up_outcome(
        &self,
        posting: &HandoffRow,
        source: &str,
        progress: bool,
    ) -> Result<String, String> {
        let tag = tag(self.name, &posting.room, &posting.message);
        let now = self.parts_of(&posting.room, source).await?;
        if now.is_empty() {
            return Err(format!(
                "the follow-up to {tag} was no longer pending when it was stored"
            ));
        }
        let out = now.iter().filter(|p| p.state == "confirmed").count();
        if out == now.len() {
            Ok(format!("follow-up to {tag} posted ({out} part(s))"))
        } else if now.iter().any(|p| p.state == "dropped") {
            Err(unsure(&tag))
        } else if !progress
            && source
                .strip_prefix(&posting.message)
                .is_some_and(follow_up_outbox)
            && !now.iter().any(|p| p.uncertain)
        {
            Err(format!(
                "follow-up to {tag}: {out} of {} part(s) posted; saved for automatic retry, do not send a different reply",
                now.len()
            ))
        } else {
            Err(format!(
                "follow-up to {tag}: {out} of {} part(s) posted; repeating the same text with no room posts only what is missing",
                now.len()
            ))
        }
    }

    /// The room the answer to `h` went to, from its stored parts: the room its last confirmed part
    /// was posted in (`None` for the request's room); with no part out, the room its parts were
    /// last tried in or are stored for; with none, where an answer would go now.
    async fn answer_went(
        &self,
        h: &HandoffRow,
        first: &[PartRow],
    ) -> Result<Option<String>, String> {
        let saved = first
            .iter()
            .rev()
            .find(|p| p.state == "confirmed")
            .or_else(|| last_tried(first));
        match saved {
            Some(part) => Ok(placed(part, &h.room).map(str::to_string)),
            None => self.answer_room(&h.room, &h.message).await,
        }
    }
}

/// `Err` when a repeated answer names a room other than the one it `went` to.
fn same_room(tag: &str, named: &str, went: &str) -> Result<(), String> {
    if named == went {
        return Ok(());
    }
    Err(format!(
        "this answer to {tag} already went to {went}: repeat it naming that room, or with no room; nothing posted"
    ))
}

/// A follow-up whose outcome is unknown (no enforced nonce) or whose request was deleted.
fn unsure(tag: &str) -> String {
    format!(
        "this follow-up to {tag} may be posted, in part or whole (its outcome was uncertain, or the request was deleted): check the room before posting it again; nothing is posted again"
    )
}

/// The room other than the request's `room` a stored part names: where it was posted or last
/// tried, or (untried) the room it is stored for; `None` for the request's room.
fn placed<'a>(part: &'a PartRow, room: &str) -> Option<&'a str> {
    part.destination.as_deref().filter(|d| *d != room)
}
