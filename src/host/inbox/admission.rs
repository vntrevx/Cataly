//! Validate and commit a submission, including the lead's early-wake path.

use super::query::receipt_of;
use super::{
    Batch, LEAD, Limits, Mailbox, Message, Note, Receipt, ReceiptState, batch_fits, job_run,
    marker, outgoing, prompt_digest, valid_request_id, wake_id,
};
use crate::host::continuation::Continuation;
use crate::host::{Control, DeliverOutcome, Snapshot, Status};
use crate::store::StoreError;
use crate::store::host::{Admit, Admitted, HostDone, HostWrite};

/// A delivery ID as wide as every real one: random and early-wake IDs are 16 hex digits.
const ID_WIDTH: &str = "0000000000000000";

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

impl Mailbox {
    /// Stores a message (COORD req. 15, 19; HOST req. 57-59). `Err` is a refusal; nothing was stored.
    pub(crate) async fn admit(&self, req: &Message) -> Result<(Receipt, Option<i64>), String> {
        self.store_offer(req, self.offer(req)?).await
    }

    async fn store_offer(
        &self,
        req: &Message,
        admit: Admit,
    ) -> Result<(Receipt, Option<i64>), String> {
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
    pub(in crate::host) async fn deliver_as<S: Control>(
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
        let wake = early.clone();
        let decided = match alive.map(Control::snapshot) {
            Some(view) => self
                .read_target(move |r, target| {
                    if r.has_sent_deliveries(target, working_binding(&view))? {
                        return Ok(None);
                    }
                    let rows = r.inbox_pending(target)?;
                    let at_once = match &wake {
                        Some((id, rid)) => r.admits_at_once(target, rid, id)?,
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
            let (receipt, stored) = self.store_offer(req, admit).await?;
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
}
