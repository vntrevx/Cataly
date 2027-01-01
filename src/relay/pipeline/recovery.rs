//! Reconcile queued hand-offs with their inbox receipts and settle holds and doubt notices.

use std::sync::Arc;
use std::time::Instant;

use super::{Core, HandoffSource, Step, tag};
use crate::host::Runtime;
use crate::host::inbox::{self, Message, Receipt, ReceiptState};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::relay::{Inbound, PartOutcome};
use crate::store::relay::{
    DeliveryProof, HandoffRow, QueueRow, RelayDone, RelayWrite, STOP_TARGET, SUPERKIT_TARGET,
};
use crate::sys::now_ms;

impl<T: Runtime> Core<T> {
    /// A queued message whose hand-off exists: its receipt is read again, it is finished, or it is
    /// handed off again. `None` when it has no hand-off yet.
    pub(crate) async fn resume(
        self: &Arc<Self>,
        row: &QueueRow,
        inbound: &Inbound,
        read_at: Option<Instant>,
    ) -> Result<Option<Step>, String> {
        let found = self.handoff(&row.room, &row.message).await?;
        Ok(Some(match found {
            // Local controls claim the message before acting, without an inbox. Finish them
            // immediately to prevent replay, but recheck a stop still in "handed" as usual.
            Some(h)
                if h.target == SUPERKIT_TARGET
                    || (h.target == STOP_TARGET && h.state == "delivered") =>
            {
                self.finish(&row.room, &row.message, Some("delivered"))
                    .await?;
                Step::Done
            }
            Some(h) if h.state == "delivered" => self.confirm(row, DeliveryProof::Recorded).await?,
            Some(h) if h.state == "handed" => self.recheck(row, &h, inbound).await?,
            // A failed fresh launch can retire a hand-off before the relay sees
            // its receipt. Hold the queued failure for explicit owner release.
            Some(h) if h.state == "failed" => {
                self.hold(&row.room, &row.message, "an earlier hand-off failed")
                    .await?
            }
            Some(h) => {
                self.hand_off(row, inbound, read_at, HandoffSource::Retry(&h))
                    .await?
            }
            None => return Ok(None),
        }))
    }

    async fn handoff_receipt(&self, h: &HandoffRow) -> Result<Option<Receipt>, String> {
        if h.target == inbox::LEAD {
            self.lead.handoff_receipt(&h.request_id).await
        } else {
            self.lanes.receipt(&h.target, &h.request_id).await
        }
    }

    /// A queued message whose hand-off is in doubt is never handed again. It is still queued after
    /// a stop between the lead's notice and the finish (`lead_hand_off`), or in a room an earlier
    /// version held for it: the lead's notice is made, once by its identity, and the item goes.
    pub(super) async fn given_up(
        &self,
        row: &QueueRow,
        inbound: &Inbound,
        h: &HandoffRow,
    ) -> Result<Step, String> {
        match self.handoff_receipt(h).await? {
            // Confirmed or released meanwhile: its target has it, or gets it again.
            Some(r)
                if matches!(
                    r.state,
                    ReceiptState::Delivered
                        | ReceiptState::Duplicate
                        | ReceiptState::Waiting
                        | ReceiptState::Sent
                ) => {}
            // The inbox found its batch in doubt: that batch's notice.
            Some(Receipt {
                state: ReceiptState::InDoubt,
                delivery_id: Some(delivery),
                reason,
                ..
            }) => {
                let why = reason.as_deref().unwrap_or("its batch was not confirmed");
                self.inbox_notice(row, &h.target, &delivery, why).await?;
            }
            // No inbox entry tells of it (the lead's transcript could not be searched): the
            // relay's notice, with its text.
            _ if h.target == inbox::LEAD => {
                let text = self.handoff_text(inbound, "").await;
                let why = "an earlier attempt could not confirm it";
                self.tell_lead(&row.room, &row.message, why, &text).await?;
            }
            _ => {}
        }
        self.finish(&row.room, &row.message, None).await?;
        Ok(Step::Done)
    }

    /// Reads a hand-off's receipt again; a hand-off the inbox never got is made again.
    pub(crate) async fn recheck(
        self: &Arc<Self>,
        row: &QueueRow,
        h: &HandoffRow,
        inbound: &Inbound,
    ) -> Result<Step, String> {
        match self.handoff_receipt(h).await? {
            Some(r) => self.apply(row, &r, &h.target).await,
            None => {
                self.hand_off(row, inbound, None, HandoffSource::Retry(h))
                    .await
            }
        }
    }

    /// Finish in room order without blocking later hand-offs while an earlier item waits.
    pub(super) async fn confirm(
        &self,
        row: &QueueRow,
        proof: DeliveryProof,
    ) -> Result<Step, String> {
        let done = self
            .store
            .relay(RelayWrite::Confirm {
                relay: self.name.into(),
                room: row.room.clone(),
                message: row.message.clone(),
                seq: row.seq,
                proof,
            })
            .await
            .map_err(|e| e.to_string())?;
        Ok(if done == RelayDone::EarlierQueued {
            Step::Waiting
        } else {
            Step::Done
        })
    }

    /// Acts on the receipt of a hand-off to `target`, the lead or a lane key.
    pub(super) async fn apply(
        &self,
        row: &QueueRow,
        r: &Receipt,
        target: &str,
    ) -> Result<Step, String> {
        let (room, message) = (row.room.as_str(), row.message.as_str());
        match r.state {
            ReceiptState::Delivered | ReceiptState::Duplicate => {
                self.confirm(row, DeliveryProof::Recorded).await
            }
            ReceiptState::Waiting | ReceiptState::Sent => Ok(Step::Waiting),
            ReceiptState::InDoubt => {
                let reason = r.reason.as_deref().unwrap_or("its batch was not confirmed");
                if let Some(delivery) = &r.delivery_id {
                    self.inbox_notice(row, target, delivery, reason).await?;
                }
                self.doubt(room, message, reason).await
            }
            ReceiptState::Failed => {
                let reason = r.reason.as_deref().unwrap_or("the hand-off failed");
                self.hold(room, message, reason).await
            }
        }
    }

    /// The lead's notice of the batch `delivery` to `target` in doubt, stored before the queue item
    /// goes, so a stop in between cannot lose it. For the lead it is the inbox's one notice of what
    /// is in doubt there, made or brought up to date as the inbox makes it just after the doubt
    /// commits ([`inbox::Mailbox::notify_in_doubt`]). For a lane it is the notice the lanes make
    /// after their fence, under the same identity, so it is made once; the lanes' own handling is
    /// made sure of first.
    async fn inbox_notice(
        &self,
        row: &QueueRow,
        target: &str,
        delivery: &str,
        reason: &str,
    ) -> Result<(), String> {
        let identity = inbox::in_doubt_identity(delivery);
        let (id, known_id, recipient) = (delivery.to_string(), identity.clone(), target.to_owned());
        let (rows, state, known) = self
            .store
            .read(move |r| {
                Ok((
                    r.inbox_rows_of(&id)?,
                    r.delivery_state(&recipient, &id)?,
                    r.identity_known(inbox::LEAD, &known_id)?,
                ))
            })
            .await
            .map_err(|e| e.to_string())?;
        // Found in the file of the session now current (PATCH-01 rule 9): its target has it, and
        // nothing is to be released or resent.
        if matches!(state.as_deref(), Some("misdelivered" | "delivered")) {
            return Ok(());
        }
        if target != inbox::LEAD {
            // A stop, or a caller that dropped what its flush found, may have left the lanes'
            // handling undone: the fence, then the lead told (the notice below, or for any other
            // batch the lanes' alert). Done already when the fence names the batch or its notice
            // exists (the lead may have released the fence since).
            let relayed = !rows.is_empty() && rows.iter().all(inbox::relayed);
            if !known {
                let (d, r) = (delivery.to_string(), reason.to_string());
                self.lanes.relay_doubt(target, d, rows.clone(), r).await;
            }
            // A batch that mixes relayed messages with other lane input is the lanes' to report:
            // `relay_doubt` above fences the lane and raises its "delivery in doubt" alert, which
            // has the lead read the lane and release it; a notice from here would only repeat it.
            if !relayed {
                return Ok(());
            }
        }
        let tool_answers = self.lead.tool_answers();
        if target == inbox::LEAD && !rows.is_empty() {
            return self
                .lead
                .notify_relay_doubt()
                .await
                .map_err(|e| format!("the in-doubt notice was not stored: {e}"));
        }
        let text = if rows.is_empty() {
            // Written, but the batch's records were not stored: only the tag names it.
            let mut text = format!(
                "[in-doubt delivery] The owner's message {} may or may not have reached {target} \
                 ({reason}). It is not resent; later messages from room {} still come on.",
                tag(self.name, &row.room, &row.message),
                row.room
            );
            if target == inbox::LEAD {
                text.push_str(inbox::no_reply(tool_answers));
            }
            text
        } else {
            inbox::lane_in_doubt_notice(target, &rows, reason)
        };
        let note = Message {
            sender: inbox::HUB_SENDER.into(),
            text,
            urgent: true,
            owner: false,
            identity: Some(identity),
            request_id: None,
        };
        self.lead
            .deliver(note)
            .await
            .map(drop)
            .map_err(|e| format!("the in-doubt notice was not stored: {e}"))
    }

    /// A hand-off still in doubt after the inbox's one resend (or one it could not resend) is given
    /// up, and the room goes on: its next messages are handed on as usual. Nothing is posted in the
    /// room; the lead hears of it once.
    pub(super) async fn doubt(
        &self,
        room: &str,
        message: &str,
        reason: &str,
    ) -> Result<Step, String> {
        self.finish(room, message, Some("in_doubt")).await?;
        log::warn(
            "relay hand-off in doubt; not sent again",
            &[
                ("relay", &self.name),
                ("room", &room),
                ("message", &message),
                ("reason", &reason),
            ],
        );
        Ok(Step::Done)
    }

    /// The lead's one notice of an owner message in doubt that no inbox found in doubt, with the
    /// `text` it would have received, which is kept nowhere else.
    pub(super) async fn tell_lead(
        &self,
        room: &str,
        message: &str,
        reason: &str,
        text: &str,
    ) -> Result<(), String> {
        let note = Message {
            sender: inbox::HUB_SENDER.into(),
            text: format!(
                "[in-doubt delivery] The owner's message {} may or may not have reached you \
                 ({reason}). It is not handed to you again as a request; later messages from room \
                 {room} still come to you.{} It read:\n{text}",
                tag(self.name, room, message),
                inbox::no_reply(self.lead.tool_answers())
            ),
            urgent: true,
            owner: false,
            identity: Some(inbox::in_doubt_identity(&self.request_id(room, message))),
            request_id: None,
        };
        self.lead
            .deliver(note)
            .await
            .map(drop)
            .map_err(|e| format!("the in-doubt notice was not stored: {e}"))
    }

    /// Holds the room after a failed hand-off and tells the owner once, in the room and as an
    /// urgent event (DESIGN 9.3).
    pub(super) async fn hold(
        &self,
        room: &str,
        message: &str,
        reason: &str,
    ) -> Result<Step, String> {
        let why = format!("message {message}: {reason}");
        self.store
            .relay(RelayWrite::Doubt {
                relay: self.name.into(),
                room: room.into(),
                message: message.into(),
                state: "failed".into(),
                reason: Some(why.clone()),
            })
            .await
            .map_err(|e| e.to_string())?;
        log::warn(
            "relay room held",
            &[("relay", &self.name), ("room", &room), ("reason", &why)],
        );
        (self.events)(
            Emit::new(EventKind::RelayHeld, Severity::Warning, true, self.name)
                .with("relay", self.name)
                .with("room", room)
                .with("reason", &why),
        );
        let language = self.config.borrow().hub.language;
        let note = match language {
            crate::config::Language::Korean => format!(
                "이 메시지는 전달되지 않았습니다({reason}). 이 방은 보류 중입니다. `cataly status {}`에서 메시지 전달을 포기하고 보류를 해제할 수 있는지 확인하세요.",
                self.name
            ),
            crate::config::Language::English => format!(
                "This message was not handed on ({reason}). This room is held. Run `cataly status {}` \
                 to see whether you can give up this message and release the room.",
                self.name
            ),
        };
        let nonce = self.relay.nonce(room, message, 9_999);
        self.guidance.posted(room, None, now_ms());
        if let PartOutcome::Rejected(e) | PartOutcome::Closed(e) | PartOutcome::Uncertain(e) =
            self.relay.post(room, Some(message), &note, &nonce).await
        {
            log::warn("hold notice not posted", &[("error", &e)]);
        }
        Ok(Step::Held(why))
    }
}
