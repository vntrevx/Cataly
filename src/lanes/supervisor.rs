//! Lead and lanes share one retry policy. The lane pass never sleeps on a failed lane.
//! Retry an unavailable read before launch or a timeout after proven cleanup, never a busy lease.

use std::sync::Arc;

use tokio::sync::watch;

use super::Lanes;
use super::record::Record;
use crate::host::startup::{self, Cleanup, Recovery, StartupOutcome, StartupStage};
use crate::host::{Control, Runtime, StartError, StartSpec, Started};
use crate::store::lanes::Revision;

pub(super) struct Launch<'a> {
    pub(super) record: &'a mut Record,
    pub(super) revision: &'a mut Revision,
    pub(super) spec: StartSpec,
    pub(super) reply: &'a mut super::replies::Reply,
}

pub(super) struct Stopped {
    pub(super) detail: String,
    pub(super) cleanup: Cleanup,
}

pub(super) fn cleanup(error: &StartError) -> Cleanup {
    match error {
        StartError::Refused(_) => Cleanup::NotSpawned,
        StartError::Startup { cleanup, .. } => *cleanup,
    }
}

fn rejected(detail: String, cleanup: Cleanup) -> StartError {
    StartError::Startup {
        stage: StartupStage::Spawn,
        outcome: StartupOutcome::Rejected,
        cleanup,
        detail,
    }
}

fn cancelled() -> StartError {
    StartError::Startup {
        stage: StartupStage::Spawn,
        outcome: StartupOutcome::Cancelled,
        cleanup: Cleanup::NotSpawned,
        detail: "work session startup cancelled; work retained".into(),
    }
}

impl<R: Runtime> Lanes<R> {
    pub(super) async fn supervise(
        &self,
        runtime: &R,
        mut launch: Launch<'_>,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<Option<(Arc<R::Session>, Started)>, StartError> {
        let target = format!("lane:{}", launch.record.key);
        let recovery = launch.spec.expected_id.as_ref().map(|_| Recovery {
            store: &self.env.store,
            target: &target,
        });
        // A lease read alone never changes the preceding writer's exit proof.
        let result = match self
            .ready_attempt(&mut launch, recovery.as_ref(), &mut cancel)
            .await
        {
            Ok(attempt) => self
                .run_attempt(runtime, launch.record, launch.spec, cancel.clone(), attempt)
                .await
                .inspect_err(|error| launch.record.startup_cleanup = Some(cleanup(error))),
            Err(error) => Err(error),
        };
        let error = match result {
            Ok((session, started)) if *cancel.borrow() => {
                let stopped = stop(&*session).await;
                launch.record.startup_cleanup = Some(stopped.cleanup);
                return Err(StartError::Startup {
                    stage: StartupStage::Binding,
                    outcome: StartupOutcome::Cancelled,
                    cleanup: stopped.cleanup,
                    detail: format!(
                        "startup cancelled after binding {}: {}",
                        started.session_id, stopped.detail
                    ),
                });
            }
            Ok(pair) => return Ok(Some(pair)),
            Err(error) => error,
        };
        let Some(recovery) = recovery else {
            return Err(error);
        };
        if self
            .starts
            .stopping
            .load(std::sync::atomic::Ordering::Acquire)
            || !error.retryable()
        {
            return Err(error);
        }
        let why = error.to_string();
        launch.record.lost = Some(why.clone());
        launch.record.start_note = None;
        *launch.revision = self
            .save(launch.record, Some(*launch.revision), Some(why))
            .await
            .map_err(|detail| rejected(detail, cleanup(&error)))?;
        let Some(delay) = recovery
            .retry(&error)
            .await
            .map_err(|detail| rejected(detail, cleanup(&error)))?
        else {
            return Err(error);
        };
        self.schedule_retry(launch.record, delay);
        *launch.reply = super::replies::Reply::Deferred(delay);
        Ok(None)
    }

    async fn check_writer(&self, record: &Record, id: &str) -> Result<(), StartError> {
        let prior = self
            .previous_exit(record)
            .await
            .map_err(|detail| rejected(detail, Cleanup::Unknown))?;
        if let Some(prior) = prior.filter(|cleanup| !cleanup.confirmed()) {
            return Err(rejected(
                "previous startup writer exit is unconfirmed; work retained".into(),
                prior,
            ));
        }
        match self.lease_free(record, id, prior).await {
            Some(true) => Ok(()),
            Some(false) if record.local_agy() => Err(rejected(
                "previous AGY writer exit is unconfirmed; work retained".into(),
                Cleanup::Unknown,
            )),
            Some(false) => Err(rejected(
                "session lease is held; work retained".into(),
                prior.unwrap_or_default(),
            )),
            None => Err(StartError::Startup {
                stage: StartupStage::Prepare,
                outcome: StartupOutcome::LeaseUnavailable,
                cleanup: Cleanup::NotSpawned,
                detail: "session lease is unknown; work retained".into(),
            }),
        }
    }

    async fn ready_attempt(
        &self,
        launch: &mut Launch<'_>,
        recovery: Option<&Recovery<'_>>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<u32, StartError> {
        if *cancel.borrow() {
            return Err(cancelled());
        }
        let mut attempt = 1;
        if let (Some(recovery), Some(id)) = (recovery, &launch.spec.expected_id) {
            // Only the lane pass waits for next_ms, before admission. A manual retry has
            // already reset that clock under this turn.
            let episode = recovery
                .begin(id, startup::Begin::Renew)
                .await
                .map_err(|detail| rejected(detail.reason, Cleanup::Unknown))?;
            // Only these read-only probes may be abandoned. Once a child is launched its
            // supervisor owns cancellation and cleanup.
            tokio::select! {
                biased;
                () = startup::cancelled(cancel) => return Err(cancelled()),
                free = self.check_writer(launch.record, id) => free?,
            }
            attempt = episode.retries.saturating_add(1);
            launch.record.start_note =
                Some(format!("starting existing session; attempt {attempt}"));
            launch.record.lost = None;
        }
        if *cancel.borrow() {
            return Err(cancelled());
        }
        launch.record.handle = Some(launch.spec.handle.clone());
        launch.record.startup_cleanup = Some(Cleanup::Unknown);
        *launch.revision = self
            .save(launch.record, Some(*launch.revision), None)
            .await
            .map_err(|detail| {
                launch.record.startup_cleanup = Some(Cleanup::NotSpawned);
                StartError::Refused(detail)
            })?;
        Ok(attempt)
    }

    async fn run_attempt(
        &self,
        runtime: &R,
        record: &Record,
        mut spec: StartSpec,
        cancel: watch::Receiver<bool>,
        attempt: u32,
    ) -> Result<(Arc<R::Session>, Started), StartError> {
        // Only OMP can bind a prospective filename. An AGY desk already has a journal
        // and a native conversation, even before its first input.
        if record.desk_draft == Some(true)
            && !record.local_agy()
            && let crate::omp::launch::Target::Resume(file) = &spec.target
            && file
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            spec.target = crate::omp::launch::Target::Fresh(self.session_root(record));
            spec.expected_id = None;
        }
        crate::host::note_process_start(&self.env.store, &spec.target).await;
        let resuming = spec.expected_id.is_some();
        // One allocation per process attempt keeps its large I/O future out of every lane RPC frame.
        let started = Box::pin(runtime.start_supervised(spec, cancel));
        let (session, started) = if attempt == 1 {
            startup::with_notice(started, async {
                let detail = match &record.session_id {
                    Some(id) => format!(
                        "still starting existing session {id}; conversation and work retained"
                    ),
                    None => "still starting the new work session".into(),
                };
                Box::pin(self.alert(&record.key, "session starting", &detail, true)).await;
            })
            .await
        } else {
            started.await
        }?;
        if record.desk_draft.is_some() {
            let snap = session.snapshot();
            if !session.alive()
                || started.held.is_some()
                || session.model_check().is_some()
                || !record.desk_matches(&snap)
                || Some(&snap.handle) != record.handle.as_ref()
                || snap.session_id.as_ref() != Some(&started.session_id)
                || snap.session_file.as_ref() != Some(&started.file)
                || resuming && snap.session_id != record.session_id
            {
                let stopped = stop(&*session).await;
                return Err(rejected(
                    "the category session or model could not be verified".into(),
                    stopped.cleanup,
                ));
            }
        }
        Ok((session, started))
    }
}

pub(super) async fn stop<S: Control>(session: &S) -> Stopped {
    match session.close(true).await {
        Ok(stopped) => Stopped {
            detail: format!("{}: {:?}", stopped.how, stopped.detail),
            cleanup: stopped.cleanup,
        },
        Err(detail) => Stopped {
            detail,
            cleanup: Cleanup::Unknown,
        },
    }
}
