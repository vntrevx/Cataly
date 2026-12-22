//! Cancellation and completion ownership for lane startups, including scheduled retries.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use tokio::sync::{Notify, watch};

#[derive(Default)]
pub(super) struct Starts {
    pub(super) stopping: AtomicBool,
    active: Mutex<HashMap<String, (String, watch::Sender<bool>)>>,
    cancelling: Mutex<Vec<(String, Option<String>)>>,
    finished: Notify,
}

/// Cover the gap between cancelling an existing start and taking the lane turn. A death watch
/// may already own that turn but not yet have registered its replacement with `enter`.
pub(super) struct Cancelling<'a> {
    starts: &'a Starts,
    key: &'a str,
    run: Option<&'a str>,
}

impl Drop for Cancelling<'_> {
    fn drop(&mut self) {
        let mut keys = self
            .starts
            .cancelling
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = keys
            .iter()
            .position(|(key, run)| key == self.key && run.as_deref() == self.run)
        {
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
        // A stop can arrive between the launch guard dropping and a pending reopen
        // registering its goal and note. Only the matching run inherits that stop.
        let cancelled = self
            .cancelling
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(k, r)| k == key && r.as_deref().is_none_or(|r| r == run));
        let (send, receive) = watch::channel(cancelled);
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
        if self.stopping.load(Ordering::Acquire) {
            return true;
        }
        // Once registered, only a stop for this run can interrupt its operations.
        if let Some((_, cancel)) = self
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
        {
            return *cancel.borrow();
        }
        self.cancelling(key)
    }

    pub(super) fn cancelling(&self, key: &str) -> bool {
        self.cancelling
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(k, _)| k == key)
    }

    pub(super) fn cancel<'a>(&'a self, key: &'a str, run: Option<&'a str>) -> Cancelling<'a> {
        self.cancelling
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((key.to_string(), run.map(str::to_string)));
        if let Some((_, send)) = self
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .filter(|(current, _)| run.is_none_or(|run| run == current))
        {
            send.send_replace(true);
        }
        Cancelling {
            starts: self,
            key,
            run,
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
