//! Background marks and hub notices run independently of the answer outbox.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use super::{Core, Key};
use crate::host::Runtime;
use crate::log;
use crate::relay::PartOutcome;
use crate::store::relay::{RelayDone, RelayWrite, done_mark};

impl<T: Runtime> Core<T> {
    /// Adds the seen mark in the background and records it (MSG-04, DISC-OUT req. 30).
    pub(crate) fn mark_seen(self: &Arc<Self>, room: &str, message: &str) {
        let me = Arc::clone(self);
        let (room, message) = (room.to_string(), message.to_string());
        crate::sys::spawn_detached(async move {
            let marked = me
                .store
                .read({
                    let (name, room, message) = (me.name, room.clone(), message.clone());
                    move |r| r.read_marked(name, &room, &message)
                })
                .await
                .unwrap_or(false);
            if marked {
                return;
            }
            match me.relay.seen(&room, &message).await {
                Ok(()) => {
                    let write = RelayWrite::ReadMark {
                        relay: me.name.into(),
                        room,
                        message,
                    };
                    if let Err(e) = me.store.relay(write).await {
                        log::warn("read mark not recorded", &[("error", &e)]);
                    }
                }
                Err(e) => {
                    if !me.seen_failed.swap(true, Ordering::AcqRel) {
                        log::warn("seen mark failed", &[("relay", &me.name), ("error", &e)]);
                    }
                }
            }
        });
    }

    fn marking(&self) -> MutexGuard<'_, HashSet<Key>> {
        self.marking.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces the seen mark with the done mark in the background once the answer to a request
    /// was posted, and records it (MSG-04, DISC-OUT req. 30): after the answer, never holding it
    /// up, and once per request, also across a restart, which repeats both steps when a stop came
    /// before the record. A failure is logged once per run and recorded all the same, so it is
    /// never tried again.
    pub(super) fn mark_done(self: &Arc<Self>, room: &str, message: &str) {
        let key = (room.to_string(), message.to_string());
        if !self.marking().insert(key.clone()) {
            return;
        }
        let me = Arc::clone(self);
        crate::sys::spawn_detached(async move {
            let (room, message) = &key;
            let mark = done_mark(message);
            let marked = {
                let (name, room, mark) = (me.name, room.clone(), mark.clone());
                me.store
                    .read(move |r| r.read_marked(name, &room, &mark))
                    .await
                    .unwrap_or(false)
            };
            if !marked {
                // Debug builds only: the crash test of a restart between the answer and its mark.
                #[cfg(debug_assertions)]
                crate::sys::fault::point("answer_before_done");
                if let Err(e) = me.relay.done(room, message).await
                    && !me.done_failed.swap(true, Ordering::AcqRel)
                {
                    log::warn("done mark failed", &[("relay", &me.name), ("error", &e)]);
                }
                let write = RelayWrite::ReadMark {
                    relay: me.name.into(),
                    room: room.clone(),
                    message: mark,
                };
                if let Err(e) = me.store.relay(write).await {
                    log::warn("done mark not recorded", &[("error", &e)]);
                }
            }
            me.marking().remove(&key);
        });
    }

    /// Delivers hub notices beside the answer loop, never through the lead's answer outbox.
    pub(in crate::relay) fn start_notices(self: &Arc<Self>) -> tokio::task::JoinSet<()> {
        let mut task = tokio::task::JoinSet::new();
        let core = Arc::clone(self);
        task.spawn(crate::sys::boxed_task(async move {
            core.promise_notices().await;
        }));
        task
    }

    async fn promise_notices(&self) {
        while !*self.stop.borrow() {
            if let Err(error) = self.post_promise_notices().await {
                log::warn(
                    "promise notices not read",
                    &[("relay", &self.name), ("error", &error)],
                );
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn post_promise_notices(&self) -> Result<(), crate::store::StoreError> {
        let relay = self.name;
        let notices = self
            .store
            .read(move |r| r.promise_notices(relay, 16))
            .await?;
        for notice in notices {
            let _try = self.tries.read().await;
            if *self.stop.borrow() {
                break;
            }
            // Claim durably before sending. Slack and Telegram cannot safely retry an
            // ambiguous send, so no relay replays the notice after a failed or lost attempt.
            let claim = self
                .store
                .relay(RelayWrite::TakePromiseNotice {
                    relay: relay.into(),
                    id: notice.id,
                })
                .await?;
            if claim != RelayDone::PromiseNoticeTaken(true) {
                continue;
            }
            let nonce = self.relay.nonce(
                &notice.destination,
                &format!("promise-registration/{}", notice.id),
                0,
            );
            let outcome = self
                .relay
                .post(&notice.destination, None, &notice.text, &nonce)
                .await;
            if !matches!(outcome, PartOutcome::Posted { .. }) {
                log::warn(
                    "promise registration notice not posted",
                    &[("relay", &relay), ("receipt", &notice.id)],
                );
            }
        }
        Ok(())
    }
}
