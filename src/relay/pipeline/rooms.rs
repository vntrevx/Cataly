//! Share a single answer-room lookup between typing and posting, including work-thread creation.

use std::sync::{Arc, PoisonError};
use std::time::Instant;

use super::Core;
use crate::host::Runtime;
use crate::lanes::MadeThread;
use crate::log;

/// Lookups of an answer room that may fail per request before its answer stays in the request's
/// room (DISC-OUT req. 25).
const LOOKUP_TRIES: usize = 3;

/// The answer room of one request, shared by typing and posting: a found room (or none) is kept,
/// a failed one is tried again, [`LOOKUP_TRIES`] lookups in all.
pub(super) type Lookup = Arc<tokio::sync::Mutex<LookupState>>;

#[derive(Debug, Default)]
pub(super) struct LookupState {
    /// A lookup answered (or the lookups ran out): `room` is kept for the request.
    settled: bool,
    /// The answer room found; `None` keeps the answer in the request's room.
    room: Option<String>,
    /// Lookups that failed so far.
    failed: usize,
    /// The last call found the work session that makes the answer's thread still being opened
    /// ([`Core::made_room`]).
    pub(super) waiting: bool,
}

impl<T: Runtime> Core<T> {
    /// The room and message of the newest request whose answer is still being written, for typing.
    pub(crate) async fn typing_room(&self) -> Option<(String, String)> {
        let name = self.name;
        let open = self.store.read(move |r| r.answers_open(name)).await.ok()?;
        open.into_iter()
            .rev()
            .find(|h| h.answer == "waiting")
            .map(|h| (h.room, h.message))
    }

    pub(super) fn lookup(&self, room: &str, source: &str) -> Lookup {
        Arc::clone(
            self.lookups
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry((room.to_string(), source.to_string()))
                .or_default(),
        )
    }

    /// The answer room of a new answer to `source` in `room`; typing and posting share it, so they
    /// agree. A found room (or none) is kept for the request. A failed lookup is `Err` and is
    /// tried again on a later call, until [`LOOKUP_TRIES`] lookups failed: then the answer stays
    /// in `room`.
    ///
    /// When Cataly takes work threads (`[cataly] work_threads = "cataly"`) it speaks for the work
    /// there, so the thread a work session made from the request takes the answer like any thread
    /// started from it ([`Self::made_room`]), also over a lookup kept from before it was made.
    pub(crate) async fn answer_room(
        &self,
        room: &str,
        source: &str,
    ) -> Result<Option<String>, String> {
        let lookup = self.lookup(room, source);
        let mut state = lookup.lock().await;
        state.waiting = false;
        let cataly_threads = self.lanes.cataly_takes(self.discord_room(room)).await;
        if cataly_threads && let Some(thread) = self.made_room(&mut state, room, source).await? {
            return Ok(Some(thread));
        }
        let looked = !state.settled;
        if looked {
            let looking = Instant::now();
            let found = self.relay.answer_room(room, source).await;
            self.answer_latency.room.record(looking.elapsed());
            match found {
                Ok(found) => {
                    state.settled = true;
                    state.room = found;
                }
                Err(why) => {
                    state.failed += 1;
                    if state.failed < LOOKUP_TRIES {
                        log::warn(
                            "answer room lookup failed; looking again on a later round",
                            &[("message", &source), ("reason", &why)],
                        );
                        return Err(why);
                    }
                    log::warn(
                        "answer room lookup failed again; the answer is a reply in the request's room",
                        &[
                            ("message", &source),
                            ("tries", &state.failed),
                            ("reason", &why),
                        ],
                    );
                    state.settled = true;
                }
            }
        }
        if cataly_threads {
            // An open that began while the lookup ran: its thread, or the wait for its kickoff.
            if looked && let Some(thread) = self.made_room(&mut state, room, source).await? {
                return Ok(Some(thread));
            }
        } else if let Some(thread) = &state.room
            && self
                .lanes
                .claims_thread(self.name, thread, room, source)
                .await
        {
            // Typing, or the answer while lane.open creates the thread, can find the thread before
            // the lane's record claims it. The kickoff stays first there and the lead's pointer
            // stays visible in the channel.
            state.room = None;
        }
        Ok(state.room.clone())
    }

    /// With Cataly taking work threads: the thread a work session made from the request `source`
    /// in `room` and started from it, kept for the request (`Some`). While the open making it
    /// runs and has its kickoff still to post there (or the thread is not made yet), the answer
    /// waits: `Err`, which counts as no failed lookup. Anything else is left to the lookup (`None`):
    /// no such thread, or one made beside the request (a forum post, a thread beside a thread's
    /// message), which never takes the answer.
    async fn made_room(
        &self,
        state: &mut LookupState,
        room: &str,
        source: &str,
    ) -> Result<Option<String>, String> {
        match self.lanes.made_thread(self.name, room, source).await {
            MadeThread::Opening(thread)
                if thread
                    .as_deref()
                    .is_none_or(|t| self.relay.started_from(t, source)) =>
            {
                state.waiting = true;
                Err(
                    "the work session making its thread from the request is still being opened"
                        .into(),
                )
            }
            MadeThread::Made(thread) if self.relay.started_from(&thread, source) => {
                state.settled = true;
                state.room = Some(thread.clone());
                Ok(Some(thread))
            }
            MadeThread::Opening(_) | MadeThread::Made(_) | MadeThread::None => Ok(None),
        }
    }

    /// Where the answer to `source` in `room` goes when that was looked up already (the room bound
    /// to it, else `room`); `None` while it is not (or a lookup runs).
    pub(crate) fn known_answer_room(&self, room: &str, source: &str) -> Option<String> {
        let lookup = self.lookup(room, source);
        let state = lookup.try_lock().ok()?;
        state
            .settled
            .then(|| state.room.clone().unwrap_or_else(|| room.to_string()))
    }
}
