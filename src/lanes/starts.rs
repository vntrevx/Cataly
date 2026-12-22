//! Cancellation and completion ownership for lane startups, including scheduled retries.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use tokio::sync::{Notify, watch};

#[derive(Default)]
pub(super) struct Starts {
    pub(super) stopping: AtomicBool,
    active: Mutex<HashMap<String, (String, watch::Sender<bool>)>>,
    cancelling: Mutex<Vec<String>>,
    finished: Notify,
}

/// Cover the gap between cancelling an existing start and taking the lane turn. A death watch
/// may already own that turn but not yet have registered its replacement with `enter`.
pub(super) struct Cancelling<'a> {
    starts: &'a Starts,
    key: &'a str,
}

impl Drop for Cancelling<'_> {
    fn drop(&mut self) {
        let mut keys = self
            .starts
            .cancelling
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = keys.iter().position(|key| key == self.key) {
            keys.swap_remove(index);
        }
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

    /// Neither a shutdown nor a lane action may be followed by another automatic mutation.
    pub(super) fn interrupted(&self, key: &str) -> bool {
        self.stopping.load(Ordering::Acquire) || self.cancelling(key)
    }

    pub(super) fn cancelling(&self, key: &str) -> bool {
        self.cancelling
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|k| k == key)
    }

    pub(super) fn cancel<'a>(&'a self, key: &'a str, run: Option<&str>) -> Cancelling<'a> {
        self.cancelling
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(key.to_string());
        if let Some((_, send)) = self
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .filter(|(current, _)| run.is_none_or(|run| run == current))
        {
            send.send_replace(true);
        }
        Cancelling { starts: self, key }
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

    pub(super) async fn wait(&self, key: Option<&str>) {
        loop {
            // Register before checking so the last guard's completion cannot be missed.
            let finished = self.finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            let done = {
                let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
                key.map_or_else(|| active.is_empty(), |key| !active.contains_key(key))
            };
            if done {
                return;
            }
            finished.await;
        }
    }
}
