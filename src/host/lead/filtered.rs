//! A refused run can offer the owner a clean start. Its delivery IDs locate the notice only:
//! a failure at the end of a run proves neither that tools did nothing nor that no answer went out.
//! Never copy earlier input into the inbox or change the original receipts and reply routes.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use super::Lead;
use crate::host::{Control as _, Runtime, SessionEvent};
use crate::jobs::event::{Emit, EventKind, Severity};

/// One offer for one run of one child, even if a replacement resumes the same conversation.
#[derive(Debug)]
pub(crate) struct FilterCut {
    pub(crate) id: String,
    pub(crate) handle: String,
    pub(crate) deliveries: Vec<String>,
    session: String,
    sequence: u64,
}

fn supersedes(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::TurnStarted
            | SessionEvent::TurnFailed { .. }
            | SessionEvent::Message {
                final_answer: true,
                ..
            }
            | SessionEvent::Stopped { .. }
            | SessionEvent::Fault { .. }
            | SessionEvent::CostCapped { .. }
            | SessionEvent::QuotaBlocked { .. }
    )
}

impl<R: Runtime> Lead<R> {
    pub(super) fn withdraw_filter(&self, handle: &str) {
        let mut cut = self.filtered.lock().unwrap_or_else(PoisonError::into_inner);
        if cut.as_ref().is_some_and(|c| c.handle == handle) {
            *cut = None;
        }
    }

    /// Publish the offer before notifying the relays. Never extend an earlier button to cover
    /// another request or let a late event from a replaced child overwrite its successor's offer.
    pub(super) fn follow_filter(
        &self,
        handle: &str,
        session: &str,
        sequence: u64,
        event: &SessionEvent,
    ) {
        let SessionEvent::TurnFailed {
            message,
            inputs,
            filtered: true,
        } = event
        else {
            if supersedes(event) {
                self.withdraw_filter(handle);
            }
            return;
        };
        {
            let mut cut = self.filtered.lock().unwrap_or_else(PoisonError::into_inner);
            if self.snapshot().is_none_or(|s| s.handle != handle) {
                return;
            }
            *cut = Some(Arc::new(FilterCut {
                id: crate::host::random_hex(8),
                handle: handle.into(),
                deliveries: inputs.clone(),
                session: session.into(),
                sequence,
            }));
        }
        self.emit(
            Emit::new(EventKind::SessionFiltered, Severity::Warning, false, "lead")
                .with("role", "lead")
                .with("message", message),
        );
    }

    pub(crate) fn filter_cut(&self) -> Option<Arc<FilterCut>> {
        let cut = self
            .filtered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let session = self.current().filter(|s| s.alive())?;
        let snapshot = session.snapshot();
        (snapshot.handle == cut.handle && snapshot.session_id.as_deref() == Some(&cut.session))
            .then_some(cut)
    }

    /// As for rollover, take the lifecycle lock before the delivery lock. Check the exact offer
    /// and the owner's current authority *after* waiting. Never force-stop a newer turn.
    pub(crate) async fn restart_fresh(
        self: &Arc<Self>,
        offer: &str,
        authorized: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), String> {
        let _start = self.starting.lock().await;
        {
            let _flush = self.flushing.lock().await;
            let cut = self
                .filter_cut()
                .filter(|c| c.id == offer)
                .ok_or("this restart offer expired")?;
            let session = self.live()?;
            // A later turn can already have ended while its watcher is still catching up.
            let later = session.events_after(cut.sequence, crate::host::EVENT_PAGE);
            if later.missed
                || later.events.len() == crate::host::EVENT_PAGE
                || later.events.iter().any(|(_, event)| supersedes(event))
            {
                return Err("the conversation has moved on".into());
            }
            {
                let config = self.env.config.borrow();
                let settings = config.lead.as_ref().ok_or("no chat configured")?;
                if settings.session_id.is_some() {
                    return Err("session_id pins this conversation; cannot start fresh".into());
                }
            }
            if self.shutting_down.load(Ordering::Acquire) || !authorized() {
                return Err("the hub is stopping or the restart is no longer authorized".into());
            }
            let stopped = self.close_live(&session, false).await?;
            self.withdraw_filter(&cut.handle);
            if !stopped.cleanup.confirmed() {
                return Err(
                    "the previous chat is not confirmed stopped; check cataly chat status".into(),
                );
            }
        }
        // Keep the lifecycle lock through binding. The ordinary fresh-start intent also keeps
        // the old anchor held on failure, so the owner can choose a plain resume instead.
        self.start_locked(true).await.map(drop)
    }
}
