//! One task, one restart loop. A broken task must not take other sessions down.

use std::fmt::Display;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{FutureExt as _, TryFutureExt as _, future::BoxFuture};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::log;
use crate::sys::backoff::Backoff;

struct Inner {
    shutdown: watch::Receiver<bool>,
    exit: watch::Sender<Option<u8>>,
    panics: AtomicU64,
    restarts: AtomicU64,
}

/// Starts and restarts the hub's long-lived tasks.
#[derive(Clone)]
pub(crate) struct Supervisor(Arc<Inner>);

impl Supervisor {
    /// Returns the supervisor and the receiver on which it asks the hub to exit.
    pub(crate) fn new(shutdown: watch::Receiver<bool>) -> (Self, watch::Receiver<Option<u8>>) {
        let (exit, exit_rx) = watch::channel(None);
        let inner = Inner {
            shutdown,
            exit,
            panics: AtomicU64::new(0),
            restarts: AtomicU64::new(0),
        };
        (Self(Arc::new(inner)), exit_rx)
    }

    /// Panics caught in supervised tasks since start.
    pub(crate) fn panics(&self) -> u64 {
        self.0.panics.load(Ordering::Relaxed)
    }

    /// Restarts of supervised tasks since start.
    pub(crate) fn restarts(&self) -> u64 {
        self.0.restarts.load(Ordering::Relaxed)
    }

    /// An explicit hub exit request, independent of task recovery.
    pub(crate) fn request_exit(&self, code: u8) {
        let _ = self.0.exit.send(Some(code));
    }

    /// Runs `factory()` as task `name` until the hub shuts down, restarting it whenever it ends.
    pub(crate) fn spawn<F, Fut, E>(&self, name: &'static str, factory: F)
    where
        F: Fn() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
        E: Display + Send + 'static,
    {
        let run: Factory = Box::new(move || Box::pin(factory().map_err(|e| e.to_string())));
        crate::sys::spawn_detached(supervise(Arc::clone(&self.0), name, run));
    }
}

type Factory = Box<dyn FnMut() -> BoxFuture<'static, Result<(), String>> + Send>;

async fn supervise(inner: Arc<Inner>, name: &'static str, mut run: Factory) {
    let mut shutdown = inner.shutdown.clone();
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_mins(1));
    while !*shutdown.borrow() {
        let started = Instant::now();
        // Catch construction as well as polling. Each attempt creates a new task future.
        let result = AssertUnwindSafe(async {
            let job = run();
            job.await
        })
        .catch_unwind()
        .await;
        if *shutdown.borrow() {
            break;
        }
        match result {
            Ok(Ok(())) => log::warn("task ended", &[("task", &name)]),
            Ok(Err(e)) => log::warn("task failed", &[("task", &name), ("error", &e)]),
            Err(_) => {
                inner.panics.fetch_add(1, Ordering::Relaxed);
                log::error("task panicked", &[("task", &name)]);
            }
        }
        backoff.reset_after(started.elapsed(), Duration::from_mins(1));
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            () = tokio::time::sleep(backoff.next_delay()) => {}
        }
        inner.restarts.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test(start_paused = true)]
    async fn repeated_failures_back_off_and_recover_without_stopping_the_hub() {
        let (_stop, stop_rx) = watch::channel(false);
        let (sup, exit) = Supervisor::new(stop_rx);
        let runs = AtomicUsize::new(0);
        let (ready, mut recovered) = watch::channel(false);
        let started = Instant::now();
        sup.spawn("flaky", move || {
            let attempt = runs.fetch_add(1, Ordering::SeqCst);
            assert_ne!(attempt, 2, "factory panicked");
            let ready = ready.clone();
            async move {
                match attempt {
                    0 => return Err("service unavailable"),
                    1 => return Ok(()),
                    2..=7 => panic!("broken service"),
                    _ => {}
                }
                ready.send(true).unwrap();
                std::future::pending().await
            }
        });
        tokio::time::timeout(Duration::from_mins(4), recovered.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(started.elapsed() >= Duration::from_secs(183));
        assert_eq!(*exit.borrow(), None);
        assert_eq!(sup.restarts(), 8);
        assert_eq!(sup.panics(), 6);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_a_scheduled_restart() {
        let (stop, stop_rx) = watch::channel(false);
        let (sup, exit) = Supervisor::new(stop_rx);
        let (ran, mut seen) = watch::channel(0);
        sup.spawn("done", move || {
            ran.send_modify(|n| *n += 1);
            std::future::ready(Err::<(), _>("interrupted"))
        });
        seen.changed().await.unwrap();
        stop.send(true).unwrap();
        assert!(seen.changed().await.is_err());
        assert_eq!(*seen.borrow(), 1);
        assert_eq!(sup.restarts(), 0);
        assert_eq!(*exit.borrow(), None);
    }
}
