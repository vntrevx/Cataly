//! A request owns one attempt. The lane pass owns any later result, even after a hub restart.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::oneshot;

use super::{Lanes, Posted};
use crate::host::Runtime;

#[derive(Default)]
pub(super) enum Reply {
    #[default]
    Direct,
    Continuing,
    Deferred(Duration),
}

fn held(why: &str) -> String {
    format!("held: {why}; the work and worktree are kept")
}

impl Reply {
    /// A lead-only alert leaves the terminal thread post to `finish`.
    pub(super) fn take_recovery_result(&mut self) -> bool {
        if matches!(self, Self::Continuing) {
            *self = Self::Direct;
            return true;
        }
        false
    }

    /// Settle an accepted request under the same turn as its attempt. A failed attempt
    /// must never reacquire the turn and hold a different run.
    pub(super) async fn finish<R: Runtime>(
        mut self,
        lanes: &Arc<Lanes<R>>,
        key: &str,
        attempt: Result<String, String>,
    ) -> String {
        if let Self::Deferred(delay) = self {
            return format!(
                "recovering: next retry in {} s; the work and worktree are kept. Watch cataly status work {key} and the work session's thread",
                delay.as_millis().div_ceil(1000)
            );
        }
        // Startup owns its own holds. Only a verified binding may commit the new run.
        let result = match attempt {
            Ok(outcome) if outcome == "started" => lanes.finish_reopen(key).await,
            Ok(outcome) => Ok(held(&outcome)),
            Err(why) => Err(why),
        };
        let stopping = || {
            lanes
                .starts
                .stopping
                .load(std::sync::atomic::Ordering::Acquire)
        };
        let text = match result {
            Ok(text) => text,
            Err(why) => {
                if !stopping() {
                    lanes.hold_reopen_locked(key, &why, &mut self).await;
                }
                held(&why)
            }
        };
        if self.take_recovery_result() && !stopping() {
            lanes.reopen_finished(key, &text).await;
        }
        text
    }
}

impl<R: Runtime> Lanes<R> {
    pub(super) async fn reopen(
        self: &Arc<Self>,
        key: &str,
        note: Option<&str>,
        owner: Option<crate::hub::owner::Word>,
    ) -> Result<String, String> {
        let (first, answer) = oneshot::channel();
        let lanes = Arc::clone(self);
        let key = key.to_string();
        let note = match &owner {
            Some(word) => Some(format!(
                "{}; owner {}: {}",
                note.unwrap_or("restart now"),
                word.tag(),
                word.text
            )),
            None => note.map(str::to_string),
        };
        crate::sys::spawn_detached(async move {
            let answer = lanes
                .reopen_task(&key, note.as_deref(), owner)
                .await
                .unwrap_or_else(|why| held(&why));
            let _ = first.send(answer);
            lanes.prune_attempts().await;
        });
        answer
            .await
            .map_err(|_| "the lifecycle request ended without an answer; work is retained".into())
    }

    async fn hold_reopen_locked(&self, key: &str, why: &str, reply: &mut Reply) {
        let Ok((mut rec, rev)) = self.load(key).await else {
            return;
        };
        if let Some(session) = self.session(key) {
            let stopped = super::supervisor::stop(&*session).await;
            rec.startup_cleanup = Some(stopped.cleanup);
            self.drop_session(key);
        }
        if self
            .starts
            .stopping
            .load(std::sync::atomic::Ordering::Acquire)
        {
            if let Err(error) = self.save(&rec, Some(rev), None).await {
                crate::log::warn(
                    "interrupted reopen cleanup not saved",
                    &[("lane", &key), ("error", &error)],
                );
            }
            return;
        }
        let target = format!("lane:{key}");
        if let Err(error) = self
            .hold_episode(
                &crate::host::startup::Recovery {
                    store: &self.env.store,
                    target: &target,
                },
                why,
            )
            .await
        {
            rec.receipt
                .push(format!("recovery hold not recorded: {error}"));
        }
        super::cleanup::hold_failed(&mut rec, why);
        self.announce_hold_result(&rec, rev, why, Some(reply)).await;
    }

    async fn reopen_finished(&self, key: &str, text: &str) {
        let rec = match self.load(key).await {
            Ok((rec, _)) => rec,
            Err(why) => {
                self.alert_home(
                    key,
                    "recovery result thread unavailable",
                    &format!("{text}; {why}"),
                    true,
                )
                .await;
                return;
            }
        };
        let Some(thread) = rec
            .thread
            .as_deref()
            .and_then(|thread| thread.strip_prefix("discord:"))
        else {
            return;
        };
        let seed = format!(
            "lane-recovery:{key}:{}:{}",
            rec.run_id,
            crate::sys::now_ms()
        );
        match self.env.threads.post(thread, text, &seed, &[]).await {
            Posted::Confirmed => {}
            Posted::Rejected(why) | Posted::Uncertain(why) => {
                self.alert_home(key, "recovery result not posted", &why, true)
                    .await;
            }
        }
    }
}
