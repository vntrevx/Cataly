//! Merge live arrivals and durable queue rows without letting a read overtake its commit.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use tokio::sync::Notify;

use super::{Arrival, Committing, Core, Key, Step};
use crate::host::Runtime;
use crate::log;
use crate::store::relay::{Arrived, QueueKey, QueueRow, RelayDone, RelayWrite};
use crate::sys::now_ms;

/// A live message not handed off yet.
enum Live {
    /// Its arrival commit runs and may not queue it: a round that finds the message queued
    /// meanwhile waits for the commit instead of handing it off as not read live.
    Committing(Instant),
    /// Its queue item, which goes to the round while its arrival commits (decision 15).
    Early(Instant, QueueRow),
    /// Queued by its arrival: its hand-off takes the read time.
    Queued(Instant),
}

/// Live messages not handed off yet, with the time each frame or poll response was read, for the
/// wake latency. No entry outlives its message: its hand-off takes it, an arrival that did not
/// queue the message or was cancelled before its commit told drops it, and a round drops a queued
/// one whose queue item left without a hand-off.
#[derive(Default)]
pub(super) struct LiveMessages(HashMap<Key, Live>);

impl LiveMessages {
    /// A live read starts its arrival. `false` when the message has an entry already (an earlier
    /// read of it), which stays as it is.
    fn begin(&mut self, key: Key, at: Instant) -> bool {
        match self.0.entry(key) {
            Entry::Occupied(_) => false,
            Entry::Vacant(v) => {
                v.insert(Live::Committing(at));
                true
            }
        }
    }

    /// Decision 15: the arrival's queue item goes to the round before its commit.
    fn early(&mut self, key: &Key, row: QueueRow) {
        if let Some(live) = self.0.get_mut(key)
            && let Live::Committing(at) = *live
        {
            *live = Live::Early(at, row);
        }
    }

    /// The arrival committed: queued by it, the hand-off takes the read time; otherwise (or when
    /// the store failed) the entry goes. A round that took its early item already left none.
    fn settle(&mut self, key: &Key, queued: bool) {
        let at = match self.0.get(key) {
            Some(Live::Committing(at) | Live::Early(at, _)) if queued => *at,
            Some(Live::Committing(_) | Live::Early(..)) => {
                self.0.remove(key);
                return;
            }
            Some(Live::Queued(_)) | None => return,
        };
        self.0.insert(key.clone(), Live::Queued(at));
    }

    /// The arrival was cancelled before its commit told: its entry goes, unless the round still
    /// takes its early item.
    fn abandon(&mut self, key: &Key) {
        if matches!(self.0.get(key), Some(Live::Committing(_))) {
            self.0.remove(key);
        }
    }

    /// The hand-off takes the read time: `None` when the message was not read live in this run.
    fn take(&mut self, key: &Key) -> Result<Option<Instant>, Committing> {
        match self.0.get(key) {
            None => Ok(None),
            Some(Live::Committing(_)) => Err(Committing),
            Some(Live::Early(..) | Live::Queued(_)) => {
                Ok(self.0.remove(key).map(|live| match live {
                    Live::Committing(at) | Live::Early(at, _) | Live::Queued(at) => at,
                }))
            }
        }
    }

    /// Snapshot both sets before reading the queue. A later early arrival could otherwise
    /// overtake a message that committed just after the queue read and is no longer early.
    fn round_keys(&self) -> (Vec<Key>, Vec<Key>) {
        let mut queued = Vec::new();
        let mut early = Vec::new();
        for (key, live) in &self.0 {
            match live {
                Live::Queued(_) => queued.push(key.clone()),
                Live::Early(..) => early.push(key.clone()),
                Live::Committing(_) => {}
            }
        }
        (queued, early)
    }

    /// Drops the entries of `queued` (taken before `queue` was read) whose message is not in
    /// `queue`: it left without a hand-off (dropped out of scope, a reset).
    fn prune(&mut self, queued: &[Key], queue: &[QueueKey]) {
        for key in queued {
            if !queue.iter().any(|q| q.room == key.0 && q.message == key.1) {
                self.0.remove(key);
            }
        }
    }

    /// Only items still early and not in `queue` yet (decision 15). Each new arrival
    /// and each settlement wakes another round.
    fn early_rows(&self, early: &[Key], queue: &[QueueKey]) -> Vec<QueueRow> {
        early
            .iter()
            .filter_map(|key| match self.0.get(key) {
                Some(Live::Early(_, row)) => Some(row),
                _ => None,
            })
            .filter(|row| {
                !queue
                    .iter()
                    .any(|q| q.room == row.room && q.message == row.message)
            })
            .cloned()
            .collect()
    }
}

/// One message of a round: its place in the stored queue, or an early queue item (decision 15).
enum RoundItem {
    Stored(QueueKey),
    Early(QueueRow),
}

impl RoundItem {
    fn room(&self) -> &str {
        match self {
            Self::Stored(key) => &key.room,
            Self::Early(row) => &row.room,
        }
    }

    fn seq(&self) -> i64 {
        match self {
            Self::Stored(key) => key.seq,
            Self::Early(row) => row.seq,
        }
    }
}

/// Drops a live read's entry when its arrival is cancelled before its commit told.
struct Arriving<'a> {
    live: &'a Mutex<LiveMessages>,
    key: Option<Key>,
}

impl Drop for Arriving<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.live
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .abandon(&key);
        }
    }
}

impl<T: Runtime> Core<T> {
    fn live(&self) -> MutexGuard<'_, LiveMessages> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues an owner message durably (DISC-IN req. 22, MSG req. 4): its position moves only after
    /// the hand-off. `read_at` is when a live message's frame or poll response was read, `None`
    /// for one found by a catch-up read; `wake` starts the handling round. A live read is known
    /// before its commit, so a round that finds the message queued first waits for the commit
    /// and its hand-off still takes the read time.
    ///
    /// Decision 15: on a relay whose live messages never come back live after a restart
    /// ([`crate::relay::Relay::LIVE_ONCE`]), a live message the store would queue now goes to the round at once
    /// and its arrival commits alongside the hand-off. The arrival is queued in the writer before
    /// the round can see the message, so the hand-off record and the lead's records commit with or
    /// after it, never before. A crash before it commits leaves the room's position below the
    /// message: the catch-up read finds it again, and the lead's transcript decides before any send.
    pub(crate) async fn arrive(
        &self,
        arrival: Arrival,
        read_at: Option<Instant>,
        wake: &Notify,
    ) -> Result<Arrived, String> {
        let Arrival {
            in_snapshot,
            room,
            message,
            seq,
            parent,
            raw,
        } = arrival;
        let key = (room.clone(), message.clone());
        let mut arriving = Arriving {
            live: &self.live,
            key: read_at
                .filter(|at| self.live().begin(key.clone(), *at))
                .map(|_| key.clone()),
        };
        let early = match arriving.key {
            Some(_) if self.live_once && !Self::commit_first() => {
                let (name, r, m, bytes) = (self.name, room.clone(), message.clone(), raw.len());
                self.store
                    .read(move |reads| reads.arrives_at_once(name, &r, &m, seq, bytes))
                    .await
                    .ok()
                    .flatten()
            }
            _ => None,
        };
        let row = early.map(|position_at| QueueRow {
            room: room.clone(),
            message: message.clone(),
            seq,
            parent: parent.clone(),
            position_at,
            raw: raw.clone(),
            created_ms: now_ms(),
        });
        let write = RelayWrite::Arrive {
            relay: self.name.into(),
            position_dedupe: self.position_dedupe && !in_snapshot,
            room,
            message,
            seq,
            parent,
            raw,
        };
        let done = match row {
            Some(row) => {
                // Debug builds only: the crash test of a hand-off written before its arrival
                // commits holds the arrival back.
                #[cfg(debug_assertions)]
                if crate::sys::fault::named("arrival_after_write") {
                    self.live().early(&key, row);
                    wake.notify_one();
                    return std::future::pending().await;
                }
                let committed = self
                    .store
                    .relay_queued(write)
                    .await
                    .map_err(|e| e.to_string())?;
                self.live().early(&key, row);
                wake.notify_one();
                committed.await
            }
            None => self.store.relay(write).await,
        };
        let arrived = done.map(|d| match d {
            RelayDone::Arrived(a) => a,
            _ => Arrived::Handled,
        });
        // Debug builds only: the crash test of acceptance check 4 stops here, after the arrival
        // commit and before the hand-off.
        #[cfg(debug_assertions)]
        if matches!(arrived, Ok(Arrived::Queued)) {
            crate::sys::fault::point("relay_after_arrival");
        }
        if let Some(key) = arriving.key.take() {
            self.live()
                .settle(&key, matches!(arrived, Ok(Arrived::Queued)));
            // Also for a round that found the message queued and waits for this commit.
            wake.notify_one();
        }
        arrived.map_err(|e| e.to_string())
    }

    /// Debug builds only: the crash test that stops after the arrival commit and before the
    /// hand-off needs that order.
    #[cfg(debug_assertions)]
    fn commit_first() -> bool {
        crate::sys::fault::named("relay_after_arrival")
    }

    #[cfg(not(debug_assertions))]
    const fn commit_first() -> bool {
        false
    }

    /// The read time of a live message, taken by its hand-off: `None` for anything else, and
    /// [`Committing`] while its arrival commit runs (the hand-off waits for the next round).
    pub(crate) fn read_at(&self, room: &str, message: &str) -> Result<Option<Instant>, Committing> {
        self.live().take(&(room.to_string(), message.to_string()))
    }

    /// Hands queued messages on, lowest first per room; a room with a held or failed message is
    /// skipped for the rest of the round (DISC-IN req. 26-27, 43). `handle` takes one queue row.
    /// Live messages whose arrival still commits take their place in the queue (decision 15), and a
    /// queued live message no longer in the queue is forgotten. The round reads the queue's order
    /// only: a message is read when its turn comes and its room is not held, so a held room's
    /// backlog is never loaded and the round holds one message at a time. One that left the queue
    /// since is passed over.
    pub(crate) async fn drain<F, Fut>(&self, mut handle: F) -> Result<(), String>
    where
        F: FnMut(QueueRow) -> Fut,
        Fut: Future<Output = Result<Step, String>>,
    {
        let (round, mut blocked) = self.round().await?;
        for item in round {
            if blocked.contains(item.room()) {
                continue;
            }
            let row = match item {
                RoundItem::Early(row) => row,
                RoundItem::Stored(QueueKey { room, message, .. }) => {
                    let found = self.queue_row(room, message).await?;
                    let Some(row) = found else {
                        continue;
                    };
                    row
                }
            };
            let room = row.room.clone();
            match handle(row).await {
                Ok(Step::Done | Step::Waiting | Step::OwnerInterval { .. }) => {}
                Ok(Step::Held(_) | Step::Deferred) => {
                    blocked.insert(room);
                }
                Err(e) => {
                    log::warn(
                        "hand-off not made",
                        &[("relay", &self.name), ("room", &room), ("error", &e)],
                    );
                    blocked.insert(room);
                }
            }
        }
        Ok(())
    }

    /// The messages of a round in queue order, the live ones whose arrival still commits among
    /// them, and the rooms held now. A queued live message no longer in the queue is forgotten.
    async fn round(&self) -> Result<(Vec<RoundItem>, HashSet<String>), String> {
        let name = self.name;
        let (queued, early) = self.live().round_keys();
        let (keys, positions) = self
            .store
            .read(move |r| Ok((r.queue_keys(name)?, r.positions(name)?)))
            .await
            .map_err(|e| e.to_string())?;
        let committing = {
            let mut live = self.live();
            live.prune(&queued, &keys);
            live.early_rows(&early, &keys)
        };
        let mut round: Vec<RoundItem> = keys.into_iter().map(RoundItem::Stored).collect();
        if !committing.is_empty() {
            round.extend(committing.into_iter().map(RoundItem::Early));
            round.sort_by_key(RoundItem::seq);
        }
        let blocked: HashSet<String> = positions
            .into_iter()
            .filter(|p| p.held.is_some())
            .map(|p| p.room)
            .collect();
        Ok((round, blocked))
    }

    /// The queue item of `message` in `room`; `None` when it left the queue.
    async fn queue_row(&self, room: String, message: String) -> Result<Option<QueueRow>, String> {
        let name = self.name;
        self.store
            .read(move |r| r.queue_row(name, &room, &message))
            .await
            .map_err(|e| e.to_string())
    }

    /// A queued message taken by another route (an answer to a question): finished, marked seen.
    pub(crate) async fn taken(self: &Arc<Self>, row: &QueueRow) -> Result<(), String> {
        self.mark_seen(&row.room, &row.message);
        self.finish(&row.room, &row.message, None).await
    }

    /// Removes a queue item and moves the position; `state` sets the hand-off's.
    pub(crate) async fn finish(
        &self,
        room: &str,
        message: &str,
        state: Option<&str>,
    ) -> Result<(), String> {
        self.store
            .relay(RelayWrite::Finish {
                relay: self.name.into(),
                room: room.into(),
                message: message.into(),
                state: state.map(str::to_string),
            })
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::pipeline::key;

    fn row(message: &str) -> QueueRow {
        QueueRow {
            room: "C1".into(),
            message: message.into(),
            seq: 1,
            parent: None,
            position_at: 0,
            raw: String::new(),
            created_ms: 0,
        }
    }

    fn stored(message: &str) -> QueueKey {
        QueueKey {
            room: "C1".into(),
            message: message.into(),
            seq: 1,
        }
    }

    /// The race: a live arrival commits and a round finds the message queued before the arrival
    /// settles. That round waits; the next takes the read time, and no entry is left.
    #[test]
    fn a_round_ahead_of_the_arrival_waits_and_keeps_the_read_time() {
        let mut live = LiveMessages::default();
        for n in 0..1000 {
            let at = Instant::now();
            let k = key(&format!("m{n}"));
            assert!(live.begin(k.clone(), at));
            assert_eq!(live.take(&k), Err(Committing), "the round waits");
            live.settle(&k, true);
            assert_eq!(live.take(&k), Ok(Some(at)));
        }
        assert!(live.0.is_empty());
        // The usual order keeps it too.
        let at = Instant::now();
        assert!(live.begin(key("m"), at));
        live.settle(&key("m"), true);
        assert_eq!(live.take(&key("m")), Ok(Some(at)));
        assert_eq!(live.take(&key("m")), Ok(None));
        assert!(live.0.is_empty());
    }

    #[test]
    fn an_early_arrival_cannot_overtake_a_commit_after_the_queue_read() {
        let mut live = LiveMessages::default();
        let at = Instant::now();
        assert!(live.begin(key("second"), at));
        live.early(&key("second"), row("second"));
        let (queued, early) = live.round_keys();
        let queue = [stored("first")];

        // The reader yields with just the first message. The second commits, then
        // the third arrives before the round combines the two sources.
        live.settle(&key("second"), true);
        assert!(live.begin(key("third"), at));
        live.early(&key("third"), row("third"));
        live.prune(&queued, &queue);
        assert_eq!(live.early_rows(&early, &queue), Vec::<QueueRow>::new());

        // The next round sees the second and can hand off the third alongside it.
        let (queued, early) = live.round_keys();
        let queue = [stored("second")];
        live.prune(&queued, &queue);
        assert_eq!(live.take(&key("second")), Ok(Some(at)));
        assert_eq!(live.early_rows(&early, &queue), [row("third")]);
        live.settle(&key("third"), false);
        assert_eq!(live.early_rows(&early, &queue), Vec::<QueueRow>::new());
    }

    #[test]
    fn no_live_entry_outlives_its_message() {
        let at = Instant::now();
        let mut live = LiveMessages::default();
        // Not queued by this read (a duplicate, already handled, a full queue, a store failure).
        assert!(live.begin(key("dup"), at));
        live.settle(&key("dup"), false);
        // Cancelled before its commit told.
        assert!(live.begin(key("cancelled"), at));
        live.abandon(&key("cancelled"));
        assert!(live.0.is_empty());
        // A second read of a message still waiting adds nothing and keeps the first read time.
        assert!(live.begin(key("again"), at));
        live.settle(&key("again"), true);
        assert!(!live.begin(key("again"), at + std::time::Duration::from_millis(5)));
        assert_eq!(live.take(&key("again")), Ok(Some(at)));
        // Decision 15: the round takes the early item before the commit settles, cancelled or not.
        for cancelled in [false, true] {
            assert!(live.begin(key("early"), at));
            live.early(&key("early"), row("early"));
            let (_, early) = live.round_keys();
            assert_eq!(live.early_rows(&early, &[]), [row("early")]);
            let queue = [stored("early")];
            assert_eq!(live.early_rows(&early, &queue), Vec::<QueueRow>::new());
            if cancelled {
                live.abandon(&key("early"));
            }
            assert_eq!(live.take(&key("early")), Ok(Some(at)));
            if !cancelled {
                live.settle(&key("early"), true);
            }
        }
        assert!(live.0.is_empty());
        // Queued, then gone from the queue without a hand-off (out of scope, a reset): the next
        // round forgets it, but not one queued after that round read its queue.
        assert!(live.begin(key("dropped"), at));
        live.settle(&key("dropped"), true);
        assert!(live.begin(key("kept"), at));
        live.settle(&key("kept"), true);
        let (queued, _) = live.round_keys();
        assert!(live.begin(key("late"), at));
        live.settle(&key("late"), true);
        live.prune(&queued, &[stored("kept")]);
        assert_eq!(live.take(&key("dropped")), Ok(None));
        assert_eq!(live.take(&key("kept")), Ok(Some(at)));
        assert_eq!(live.take(&key("late")), Ok(Some(at)));
        assert!(live.0.is_empty());
    }
}
