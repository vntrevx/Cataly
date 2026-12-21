//! A run of Cataly's chat that the provider refused or its content filter blocked (`TurnFailed`
//! with `filtered`) usually poisons the conversation: every later message fails the same way,
//! because the refused text stays in its context. The hub keeps such a run as an offer until the
//! owner takes it or the conversation answers again: a fresh conversation, with the messages the
//! failed runs took in admitted again under new request IDs, and each owner request among them
//! waiting for its answer again ([`RelayWrite::Retake`]), so the new conversation's answer is
//! posted where the old one's would have gone. Discord shows the offer as a card with a button
//! (`relay::discord::questions::restart`); `cataly chat start --fresh` takes it too. The old
//! conversation's file stays on disk. The offer lives in the hub's memory: a hub restart drops it
//! and closes its card.

use std::sync::{Arc, MutexGuard, PoisonError};

use super::{HUB_SENDER, LEAD, Lead, Message};
use crate::host::{Control as _, Runtime, SessionEvent};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::store::relay::RelayWrite;

/// A refused or filtered run of one conversation, and any later one of the same conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FilterCut {
    /// Names this offer, so a press on an older card never restarts a newer conversation.
    pub(crate) id: String,
    /// The conversation the runs failed in.
    session: String,
    /// OMP's error of the latest such run, masked, on one line.
    pub(crate) message: String,
    /// The deliveries the runs took in, oldest first.
    pub(crate) deliveries: Vec<String>,
}

/// The offer, and the requests taken again whose hand-offs wait for a started conversation.
#[derive(Debug, Default)]
pub(crate) struct Filtered {
    cut: Option<FilterCut>,
    /// Each request's old and new request ID ([`RelayWrite::Retake`]).
    handoffs: Vec<(String, String)>,
}

/// What the owner's fresh restart did.
#[derive(Debug)]
pub(crate) struct FreshRestart {
    /// The owner's messages admitted again for the new conversation (Cataly's own notes among
    /// them go too, uncounted).
    pub(crate) requeued: usize,
    /// The new conversation's start; on `Err` the messages wait for the next start.
    pub(crate) started: Result<(), String>,
}

/// What the fresh conversation reads before the messages it takes again.
fn fresh_note(message: &str) -> String {
    format!(
        "[fresh restart] The owner started this new conversation because the provider refused or \
         filtered the previous one (OMP: {message}). The messages it left unanswered follow; answer \
         them here. The previous conversation's file is kept on disk."
    )
}

impl<R: Runtime> Lead<R> {
    fn filtered(&self) -> MutexGuard<'_, Filtered> {
        self.filtered.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Follows one event of conversation `session`, before the relays see it: a filtered run makes
    /// or extends the offer; a final answer of the same conversation withdraws it, as the
    /// conversation answers again.
    pub(super) fn follow_filter(&self, session: &str, event: &SessionEvent) {
        match event {
            SessionEvent::TurnFailed {
                message,
                inputs,
                filtered: true,
            } => {
                {
                    let cut = &mut self.filtered().cut;
                    match cut.as_mut() {
                        Some(cut) if cut.session == session => {
                            for delivery in inputs {
                                if !cut.deliveries.contains(delivery) {
                                    cut.deliveries.push(delivery.clone());
                                }
                            }
                            cut.message.clone_from(message);
                        }
                        _ => {
                            *cut = Some(FilterCut {
                                id: crate::host::random_hex(8),
                                session: session.to_string(),
                                message: message.clone(),
                                deliveries: inputs.clone(),
                            });
                        }
                    }
                }
                self.emit(
                    Emit::new(EventKind::SessionFiltered, Severity::Warning, false, "lead")
                        .with("role", "lead")
                        .with("message", message),
                );
            }
            SessionEvent::Message {
                role,
                text,
                final_answer: true,
                ..
            } if role == "assistant" && !text.trim().is_empty() => {
                let cut = &mut self.filtered().cut;
                if cut.as_ref().is_some_and(|cut| cut.session == session) {
                    *cut = None;
                }
            }
            _ => {}
        }
    }

    /// The offer a filtered run left, while it still concerns the conversation Cataly would
    /// resume: one that another conversation replaced (a rollover, a fresh start) is dropped.
    pub(crate) fn filter_cut(&self) -> Option<FilterCut> {
        let live = self
            .current()
            .filter(|session| session.alive())
            .and_then(|session| session.snapshot().session_id.clone());
        let cut = &mut self.filtered().cut;
        if live.is_some_and(|live| cut.as_ref().is_some_and(|cut| cut.session != live)) {
            *cut = None;
        }
        cut.clone()
    }

    /// The owner took offer `offer`: the conversation is closed (a running turn interrupted), its
    /// unanswered messages are admitted again and a fresh conversation starts. `Err` while nothing
    /// was taken yet, so the offer stands. A conversation stopped meanwhile is no obstacle.
    pub(crate) async fn restart_fresh(
        self: &Arc<Self>,
        offer: &str,
    ) -> Result<FreshRestart, String> {
        if self.filter_cut().is_none_or(|cut| cut.id != offer) {
            return Err(
                "this offer is no longer current: Cataly's chat answered again or another \
                        conversation started since"
                    .into(),
            );
        }
        if self
            .env
            .config
            .borrow()
            .lead
            .as_ref()
            .is_some_and(|settings| settings.session_id.is_some())
        {
            return Err(
                "[lead] session_id pins this conversation: remove it before a fresh start".into(),
            );
        }
        if let Err(why) = self.stop(true).await
            && self.current().is_some_and(|session| session.alive())
        {
            return Err(why);
        }
        let requeued = self.retake_filtered().await?;
        let started = self.start(true).await.map(|_| ());
        Ok(FreshRestart { requeued, started })
    }

    /// Admits the messages of the offer's runs again, after a note saying why, under request IDs
    /// derived from the offer and the old rows, so a retry after a failure admits nothing twice.
    /// Each owner request among them is kept to wait for its answer once a conversation started
    /// ([`Self::hand_again`]): until then the relays still read the stopped conversation, where
    /// the request was cut off. Takes the offer; without one, nothing. The count of the owner's messages
    /// among them.
    pub(super) async fn retake_filtered(&self) -> Result<usize, String> {
        let Some(cut) = self.filtered().cut.clone() else {
            return Ok(0);
        };
        let deliveries = cut.deliveries.clone();
        let rows = self
            .env
            .store
            .read(move |r| r.taken_in(LEAD, &deliveries))
            .await
            .map_err(|e| e.to_string())?;
        self.mailbox
            .admit(&Message {
                sender: HUB_SENDER.into(),
                text: fresh_note(&cut.message),
                urgent: false,
                owner: false,
                identity: Some(format!("fresh-note:{}", cut.id)),
                request_id: None,
            })
            .await?;
        let mut handoffs = Vec::new();
        for (row, request) in &rows {
            let request_id = format!("fresh-{}-{}", cut.id, row.id);
            self.mailbox
                .admit(&Message {
                    sender: row.sender.clone(),
                    text: row.text.clone(),
                    urgent: row.urgent,
                    owner: row.owner,
                    identity: None,
                    request_id: Some(request_id.clone()),
                })
                .await?;
            if let Some(from) = request {
                handoffs.push((from.clone(), request_id));
            }
        }
        let mut filtered = self.filtered();
        if filtered
            .cut
            .as_ref()
            .is_some_and(|taken| taken.id == cut.id)
        {
            filtered.cut = None;
            filtered.handoffs.extend(handoffs);
        }
        Ok(rows.iter().filter(|(row, _)| row.owner).count())
    }

    /// After a start: each request taken again waits for its answer under its new request ID, in
    /// the conversation that now runs. One not written stays for the next start.
    pub(super) async fn hand_again(&self) {
        let handoffs = std::mem::take(&mut self.filtered().handoffs);
        let mut left = Vec::new();
        for (from, to) in handoffs {
            let write = RelayWrite::Retake {
                target: LEAD.into(),
                from: from.clone(),
                to: to.clone(),
            };
            if let Err(e) = self.env.store.relay(write).await {
                log::warn(
                    "request not handed again",
                    &[("request", &to), ("error", &e)],
                );
                left.push((from, to));
            }
        }
        self.filtered().handoffs.extend(left);
    }
}
