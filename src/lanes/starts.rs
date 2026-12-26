//! Cancellation and completion ownership for lane startups, including scheduled retries.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use super::Lanes;
use crate::host::{Control as _, Runtime};
use crate::worker::Place;

#[derive(Default)]
pub(super) struct Starts {
    pub(super) stopping: AtomicBool,
    active: Mutex<HashMap<String, (String, watch::Sender<bool>)>>,
    /// From admission (before thread creation) until the live session takes over.
    pending: Mutex<HashMap<Arc<str>, Place>>,
    /// Keep the run visible after its deadline, through admission and any wait for a slot.
    /// A fresh deadline supersedes the attempt still finishing in the pass.
    scheduled: Mutex<HashMap<String, (String, Option<Instant>)>>,
    finished: Notify,
}

pub(super) struct Slot<'a> {
    starts: &'a Starts,
    key: Arc<str>,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.starts
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

impl<R: Runtime> Lanes<R> {
    /// Publish the deadline before waking the pass, including when the requester was a command.
    pub(super) fn schedule_retry(&self, rec: &super::record::Record, delay: Duration) {
        self.starts
            .schedule(&rec.key, rec.run_id.clone(), Some(delay));
        self.nudge.notify_one();
    }

    /// Check and claim under one lock. A probe has no key and claims nothing. Count the
    /// union by key: an owner restart replaces a live session, and a successful start
    /// publishes its session before dropping its slot.
    pub(super) fn reserve_slot(
        &self,
        key: Option<&str>,
        place: Place,
        check: impl FnOnce(usize) -> Result<(), String>,
    ) -> Result<Option<Slot<'_>>, String> {
        let mut pending = self
            .starts
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(key) = key
            && pending.contains_key(key)
        {
            return Err(format!("busy: lane {key} is already starting"));
        }
        let live = self
            .live_map()
            .iter()
            .filter(|(key, s)| {
                !pending.contains_key(key.as_str()) && s.alive() && s.place() == place
            })
            .count();
        check(live + pending.values().filter(|p| **p == place).count())?;
        Ok(key.map(|key| {
            let key = Arc::<str>::from(key);
            pending.insert(Arc::clone(&key), place);
            Slot {
                starts: &self.starts,
                key,
            }
        }))
    }
}

pub(super) struct Starting<'a> {
    starts: &'a Starts,
    key: String,
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        self.starts
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
        self.starts.finished.notify_waiters();
    }
}

impl Starts {
    /// No delay means the run awaits admission on the next pass, not a timer.
    pub(super) fn schedule(&self, key: &str, run: String, delay: Option<Duration>) {
        let due = delay.map(|delay| Instant::now() + delay);
        self.scheduled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.into(), (run, due));
    }

    /// Only an accepted manual reopen replaces the old clock. A refused command leaves it alone.
    pub(super) fn unschedule(&self, key: &str) {
        self.scheduled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
    }

    /// A worker change must not bypass or duplicate this run's scheduled startup retry.
    pub(super) fn scheduled(&self, key: &str, run: &str) -> bool {
        self.scheduled
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .is_some_and(|(current, _)| current == run)
    }

    /// Hand due runs to the pass without losing their identity while admission is pending.
    pub(super) fn due(&self, mut start: impl FnMut(&str, &str) -> bool) -> Option<Instant> {
        let mut retries = self
            .scheduled
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let mut next = None;
        for (key, (run, deadline)) in &mut *retries {
            if let Some(at) = *deadline
                && at > now
            {
                next = Some(next.map_or(at, |other: Instant| other.min(at)));
            } else if start(key, run) {
                *deadline = None;
            }
        }
        next
    }

    /// Never retire a newer clock, even for the same run. Tell the pass if that clock
    /// already expired while the old task was finishing.
    pub(super) fn retry_done(&self, key: &str, deferred: bool) -> bool {
        let mut retries = self
            .scheduled
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((_, Some(at))) = retries.get(key) {
            return *at <= Instant::now();
        }
        if !deferred {
            retries.remove(key);
        }
        false
    }

    pub(super) fn enter(
        &self,
        key: &str,
        run: &str,
    ) -> Result<(Starting<'_>, watch::Receiver<bool>), String> {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if self.stopping.load(Ordering::Acquire) {
            return Err("the hub is stopping; work session startup is held".into());
        }
        if active.contains_key(key) {
            return Err("another startup still owns this work session".into());
        }
        let (send, receive) = watch::channel(false);
        active.insert(key.to_string(), (run.to_string(), send));
        Ok((
            Starting {
                starts: self,
                key: key.to_string(),
            },
            receive,
        ))
    }

    pub(super) fn cancel(&self, key: &str, run: Option<&str>) {
        if let Some((_, send)) = self
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .filter(|(current, _)| run.is_none_or(|run| run == current))
        {
            send.send_replace(true);
        }
    }

    pub(super) async fn cancel_all(&self) {
        self.stopping.store(true, Ordering::Release);
        {
            let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
            for (_, send) in active.values() {
                send.send_replace(true);
            }
        }
        self.wait(None).await;
    }

    pub(super) fn in_progress(&self, key: Option<&str>) -> bool {
        let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        key.map_or_else(|| !active.is_empty(), |key| active.contains_key(key))
    }

    pub(super) async fn wait(&self, key: Option<&str>) {
        loop {
            // Register before checking so the last guard's completion cannot be missed.
            let finished = self.finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            if !self.in_progress(key) {
                return;
            }
            finished.await;
        }
    }
}
