//! Shared startup limits and evidence. A retry is permitted only after a timeout and proven exit.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::host::StartError;
use crate::host::lead::notice::{Cause, Hold};
pub(crate) use crate::store::host::episode::Begin;

pub(crate) const STARTUP_BUDGET: Duration = Duration::from_secs(60);
pub(crate) const STARTUP_NOTICE: Duration = Duration::from_secs(15);
// Includes bounded stdin shutdown, input grace, TERM, KILL/reap, and stderr drainage.
pub(crate) const STARTUP_CLEANUP_BUDGET: Duration = Duration::from_secs(30);

pub(crate) fn stock_deadline() -> Instant {
    // Exercise the real timeout and cleanup in an isolated test hub. Its retry gets the
    // ordinary budget, even on a slow runner.
    #[cfg(debug_assertions)]
    if crate::sys::fault::named("short_first_stock_deadline") {
        use std::sync::atomic::{AtomicBool, Ordering};
        static USED: AtomicBool = AtomicBool::new(false);
        if !USED.swap(true, Ordering::Relaxed) {
            return Instant::now() + Duration::from_secs(1);
        }
    }
    Instant::now() + STARTUP_BUDGET
}

/// Optional package preparation has its own timeout; exclude it from OMP's startup clock.
pub(crate) async fn outside_stock_budget<T>(
    deadline: Instant,
    prepare: impl Future<Output = Result<Option<T>, StartError>>,
) -> Result<(Option<T>, Instant), StartError> {
    let began = Instant::now();
    let package = prepare.await?;
    Ok((package, deadline + began.elapsed()))
}

/// Preserve cancellation even if optional preparation was skipped without polling its future.
pub(crate) fn check_spawn_cancel(
    cancel: &tokio::sync::watch::Receiver<bool>,
) -> Result<(), StartError> {
    if *cancel.borrow() || cancel.has_changed().is_err() {
        return Err(StartError::Startup {
            stage: StartupStage::Spawn,
            outcome: StartupOutcome::Cancelled,
            cleanup: Cleanup::NotSpawned,
            detail: "startup cancelled before spawn".into(),
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StartupStage {
    Prepare,
    Spawn,
    Ready,
    Protocol,
    Binding,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StartupOutcome {
    LeaseUnavailable,
    Timeout,
    Rejected,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Cleanup {
    NotSpawned,
    LocalReaped,
    WorkerReaped,
    #[default]
    Unknown,
}

impl Cleanup {
    pub(crate) const fn confirmed(self) -> bool {
        match self {
            Self::NotSpawned | Self::LocalReaped | Self::WorkerReaped => true,
            Self::Unknown => false,
        }
    }
}

/// Persisted episode operations shared by lead and lane supervision. Callers still own lease
/// checking and cancellation; neither an episode nor a timeout authorizes changing identity.
pub(crate) struct Recovery<'a> {
    pub(crate) store: &'a crate::store::Store,
    pub(crate) target: &'a str,
}

impl Recovery<'_> {
    /// Wait out a persisted delay unless this startup is cancelled.
    pub(crate) async fn admit(
        &self,
        session_id: &str,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<crate::store::host::episode::Episode, Hold> {
        let episode = self.begin(session_id, Begin::Renew).await?;
        if let Some(next) = episode.next_ms {
            let wait = Duration::from_millis(
                u64::try_from(next.saturating_sub(crate::sys::now_ms())).unwrap_or(0),
            );
            tokio::select! {
                biased;
                () = cancelled(&mut cancel) => return Err(Hold::new(Cause::Stopped, "startup retry cancelled".into())),
                () = tokio::time::sleep(wait) => {},
            }
        }
        Ok(episode)
    }

    pub(crate) async fn begin(
        &self,
        session_id: &str,
        mode: Begin,
    ) -> Result<crate::store::host::episode::Episode, Hold> {
        self.change(crate::store::host::episode::Change::Begin {
            target: self.target.into(),
            session_id: session_id.into(),
            mode,
        })
        .await?;
        let episode = self
            .read()
            .await?
            .ok_or_else(|| "recovery episode was not recorded".to_string())?;
        if episode.session_id != session_id || episode.state != "active" {
            // The first cause stays visible after a hub restart or an update finds the hold.
            let detail = episode
                .detail
                .as_deref()
                .map_or_else(String::new, |d| format!(" ({d})"));
            return Err(Hold::new(
                episode.cause.unwrap_or(Cause::Other),
                format!(
                    "recovery is {}{detail}; explicit owner retry required",
                    episode.state
                ),
            ));
        }
        Ok(episode)
    }

    pub(crate) async fn retry(
        &self,
        error: &crate::host::StartError,
    ) -> Result<Option<Duration>, String> {
        self.change(crate::store::host::episode::Change::Retry {
            target: self.target.into(),
            detail: error.to_string(),
        })
        .await?;
        Ok(self
            .read()
            .await?
            .and_then(|episode| episode.next_ms)
            .map(|next| {
                Duration::from_millis(
                    u64::try_from(next.saturating_sub(crate::sys::now_ms())).unwrap_or(0),
                )
            }))
    }

    pub(crate) async fn read(
        &self,
    ) -> Result<Option<crate::store::host::episode::Episode>, String> {
        let target = self.target.to_string();
        self.store
            .read(move |reads| reads.startup_episode(&target))
            .await
            .map_err(|e| e.to_string())
    }

    pub(super) async fn record_hold(&self, hold: &Hold) -> Result<(), String> {
        self.end(
            "held",
            Some(serde_json::to_string(hold).map_err(|e| e.to_string())?),
        )
        .await
    }

    pub(crate) async fn end(&self, state: &str, detail: Option<String>) -> Result<(), String> {
        self.change(crate::store::host::episode::Change::End {
            target: self.target.into(),
            state: state.into(),
            detail,
        })
        .await
    }

    async fn change(&self, change: crate::store::host::episode::Change) -> Result<(), String> {
        self.store
            .host(crate::store::host::HostWrite::Episode(change))
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

pub(crate) async fn cancelled(cancel: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            return;
        }
    }
}

/// Reports prolonged startup once. Keep the notice valid only while the owned future is pending.
pub(crate) async fn with_notice<F: Future, T>(
    start: F,
    notice: impl Future<Output = T>,
) -> F::Output {
    tokio::pin!(start);
    tokio::select! {
        biased;
        result = &mut start => result,
        _pending = async {
            tokio::time::sleep(STARTUP_NOTICE).await;
            notice.await
        } => {
            start.await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test(start_paused = true)]
    async fn prolonged_start_notifies_at_fifteen_seconds_without_cancelling() {
        let began = tokio::time::Instant::now();
        let noticed = Cell::new(None);
        let result = with_notice(
            async {
                tokio::time::sleep(Duration::from_secs(59)).await;
                "bound A"
            },
            async {
                noticed.set(Some(began.elapsed()));
            },
        )
        .await;
        assert_eq!(noticed.get(), Some(Duration::from_secs(15)));
        assert_eq!(result, "bound A");
        assert_eq!(began.elapsed(), Duration::from_secs(59));

        noticed.set(None);
        with_notice(tokio::time::sleep(STARTUP_NOTICE), async {
            noticed.set(Some(began.elapsed()));
        })
        .await;
        assert_eq!(noticed.get(), None, "ready on the notice boundary");

        let began = Instant::now();
        with_notice(tokio::time::sleep(Duration::from_secs(20)), async {
            noticed.set(Some(began.elapsed()));
            tokio::time::sleep(Duration::from_secs(60)).await;
        })
        .await;
        assert_eq!(noticed.get(), Some(STARTUP_NOTICE));
        assert_eq!(
            began.elapsed(),
            Duration::from_secs(20),
            "a slow relay cannot delay startup"
        );
    }

    /// An idle active series keeps its owner; a completed binding starts a new one.
    #[tokio::test]
    async fn delay_expiry_does_not_replace_ownership_or_end_a_hold() {
        let state = crate::sys::fs::tests::scratch("episode-renewal");
        let db = state.join("store.db");
        let (store, writer) = crate::store::Store::open(&db, &state.join("backup")).unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        let set = |started: i64, state: &str, retries: i64| {
            conn.execute(
                "INSERT INTO startup_episodes(target, session_id, started_ms, deadline_ms, retries, state) \
                 VALUES ('lead', 'A', ?1, ?2, ?3, ?4) ON CONFLICT(target) DO UPDATE SET \
                 started_ms = excluded.started_ms, deadline_ms = excluded.deadline_ms, \
                 retries = excluded.retries, state = excluded.state, next_ms = NULL, detail = NULL",
                rusqlite::params![started, started + 300_000, retries, state],
            )
            .unwrap();
        };
        let recovery = Recovery {
            store: &store,
            target: "lead",
        };
        let (_cancel, cancelled) = tokio::sync::watch::channel(false);
        let now = crate::sys::now_ms();

        set(now - 250_000, "active", 2);
        let current = recovery.admit("A", cancelled.clone()).await.unwrap();
        assert_eq!((current.started_ms, current.retries), (now - 250_000, 2));

        for (started, ended) in [(now - 7_200_000, "active"), (now - 86_400_000, "bound")] {
            set(started, ended, 3);
            recovery.admit("A", cancelled.clone()).await.unwrap();
            let episode = recovery.read().await.unwrap().unwrap();
            assert_eq!(episode.state, "active", "{ended}");
            if ended == "active" {
                assert_eq!(episode.started_ms, started);
            } else {
                assert!(episode.started_ms >= now, "{episode:?}");
            }
            assert!(episode.deadline_ms >= now + 300_000);
            assert_eq!(episode.retries, 0, "{ended}");
        }

        for hold in ["held", "cancelled"] {
            set(now - 7_200_000, hold, 5);
            let refused = recovery.admit("A", cancelled.clone()).await.unwrap_err();
            assert!(
                refused.reason.starts_with(&format!("recovery is {hold}")),
                "{refused:?}"
            );
            let episode = recovery.read().await.unwrap().unwrap();
            assert_eq!(episode.started_ms, now - 7_200_000, "{hold} stays");
            recovery.begin("A", Begin::Reset).await.unwrap();
        }
        drop(conn);
        drop(store);
        writer.join().unwrap().unwrap();
    }
}
