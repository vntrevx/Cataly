//! Durable recovery decisions, including the pre-supervisor lane-record upgrade boundary.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::life::goal_to;
use super::record::{Record, State};
use super::replies::Reply;
use super::{Lanes, Refusal, RestartNotice};
use crate::host::dialogs::GoalStatus;
use crate::host::lead::ownership;
use crate::host::startup::{Cleanup, Recovery};
use crate::host::{Control, Runtime};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::store::lanes::Revision;

/// `meta` key set once the open 0.2.10 requests went to Cataly.
const REQUESTS_HANDED_OVER: &str = "requests_handed_over";
/// Characters of a handed-over request's notes.
const REQUEST_NOTES: usize = 300;

/// Why this exact run was selected by the lane pass.
pub(super) enum Resume {
    Restart { local: bool },
    Retry,
    Reattach(String),
    WorkerClose(String),
}

impl<R: Runtime> Lanes<R> {
    pub(super) async fn admit_restart(
        &self,
        config: &crate::config::Config,
        rec: &Record,
        owner: bool,
    ) -> Result<super::Admission<'_>, Refusal> {
        self.admission(
            config,
            Some(&rec.key),
            Some(&rec.model),
            rec.worker.as_deref(),
            owner,
        )
        .await
    }

    /// `None` is the legacy no-journal case: the caller must still prove a free lease.
    pub(super) async fn previous_exit(&self, rec: &Record) -> Result<Option<Cleanup>, String> {
        if let Some(cleanup) = rec.startup_cleanup.filter(|cleanup| cleanup.confirmed()) {
            return Ok(Some(cleanup));
        }
        let Some(handle) = &rec.handle else {
            return Ok(Some(Cleanup::Unknown));
        };
        // 0.2.6 had no journal or cleanup field. HOST-20 closed its processes on shutdown;
        // retain its lease-based recovery only at that precise on-disk migration boundary.
        if rec.startup_cleanup.is_none() && !ownership::recorded(&self.env.state_dir, handle)? {
            return Ok(None);
        }
        ownership::reconcile_attempt(&self.env.state_dir, handle, rec.worker.as_deref())
            .await
            .map(Some)
    }

    pub(super) async fn hold_episode(
        &self,
        recovery: &Recovery<'_>,
        why: &str,
    ) -> Result<(), String> {
        if !self.starts.stopping.load(Ordering::Acquire)
            && recovery
                .read()
                .await?
                .is_some_and(|episode| episode.state == "active")
        {
            recovery.end("held", Some(why.to_string())).await?;
        }
        Ok(())
    }

    /// The lane's startup is recorded: its recovery episode ended, and is nobody's window any more.
    pub(super) async fn end_episode(&self, key: &str) -> Result<(), String> {
        let target = format!("lane:{key}");
        Recovery {
            store: &self.env.store,
            target: &target,
        }
        .end("bound", None)
        .await
    }

    async fn recovery_ready(&self, rec: &Record) -> Result<bool, String> {
        if rec.state == State::Held
            && (rec.pending_reopen.is_none()
                || rec.start_note.as_deref() == Some("start held: model"))
        {
            return Ok(false);
        }
        let target = format!("lane:{}", rec.key);
        let episode = Recovery {
            store: &self.env.store,
            target: &target,
        }
        .read()
        .await?;
        if let Some(pending) = &rec.pending_reopen
            && episode.as_ref().is_none_or(|episode| {
                episode.started_ms != pending.episode_ms
                    || rec.session_id.as_ref() != Some(&episode.session_id)
            })
        {
            return Err("pending reopen belongs to a different or missing recovery episode".into());
        }
        if let Some(episode) = episode {
            if matches!(episode.state.as_str(), "held" | "cancelled") {
                return Ok(false);
            }
            if let Some(next) = episode.next_ms
                && let Ok(ms) = u64::try_from(next.saturating_sub(crate::sys::now_ms()))
                && ms > 0
            {
                self.schedule_retry(rec, std::time::Duration::from_millis(ms));
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) async fn prune_attempts(&self) {
        if let Err(error) = ownership::prune(&self.env.state_dir, &self.env.store).await {
            crate::log::warn("lane attempt records retained", &[("error", &error)]);
        }
    }

    /// Report the resumed sessions only once all first attempts have settled (LANE req. 70).
    pub(super) async fn report_recovery(&self, restart_notice: RestartNotice, had_work: bool) {
        let mut resumed: Vec<String> = self
            .live_map()
            .iter()
            .filter(|(_, s)| s.alive())
            .map(|(key, _)| key.clone())
            .collect();
        resumed.sort();
        let count = resumed.len();
        // The lane supervisor may run again without a hub restart. Only the first recovery
        // publishes the restart to the owner or wakes the lead.
        let first = self.resumed.set(resumed).is_ok();
        match self
            .env
            .store
            .read(crate::store::Reads::owed_reply_count)
            .await
        {
            Ok(owed) => {
                let config = self.cfg();
                let handover = self.open_requests_once().await;
                // The archived 0.2.10 request list is a private note for the next owner wake.
                let proactive = first && handover.is_none();
                // Relay replies recover on their own original routes. Only work-session
                // recovery warrants a separate home-room post after a same-version restart.
                let report = proactive
                    && restart_notice == RestartNotice::Restart
                    && (had_work || count > 0);
                let wake = (report || proactive && restart_notice == RestartNotice::VersionChange)
                    && config.lead.as_ref().is_some_and(|lead| lead.autostart);
                let notice = match config.hub.language {
                    crate::config::Language::Korean => {
                        format!("재시작: 작업 세션 {count}개 재개, 답할 메시지 {owed}개")
                    }
                    crate::config::Language::English => {
                        format!(
                            "Restarted: {count} work sessions resumed, {owed} messages awaiting replies"
                        )
                    }
                };
                let mut emit = Emit::new(EventKind::HubResumed, Severity::Info, wake, "hub")
                    .with("resumed", count)
                    .with("owed", owed)
                    .with("notice", notice);
                emit.body.clone_from(&handover);
                self.emit(if report { emit.for_owner() } else { emit });
                if handover.is_some() {
                    self.mark_requests_handed_over().await;
                }
            }
            Err(error) => log::warn("restart counts unavailable", &[("error", &error)]),
        }
        self.nudge.notify_one();
    }

    /// The requests a 0.2.10 lead left open, once: nothing reads the request log since 0.2.11, so
    /// the first restart after the update gives Cataly the list with its restart notice.
    async fn open_requests_once(&self) -> Option<String> {
        let read = self
            .env
            .store
            .read(|r| {
                Ok(match r.meta(REQUESTS_HANDED_OVER)? {
                    Some(_) => Vec::new(),
                    None => r.open_requests()?,
                })
            })
            .await;
        let open = match read {
            Ok(open) if !open.is_empty() => open,
            Ok(_) => return None,
            Err(error) => {
                log::warn("open requests not read", &[("error", &error)]);
                return None;
            }
        };
        let mut body = format!(
            "Open requests from before the update ({}), from the old request log that nothing \
             reads any more. This list is for reference. Wait for the owner to ask before resuming any of them:",
            open.len()
        );
        for r in open {
            let _ = write!(body, "\n#{} {} (from {}", r.id, r.title, r.source);
            if let Some(thread) = r.thread {
                let _ = write!(body, ", thread {thread}");
            }
            body.push(')');
            if let Some(next) = r.next.filter(|n| !n.trim().is_empty()) {
                let _ = write!(body, " next: {next}");
            }
            let notes = r.notes.trim();
            if !notes.is_empty() {
                let _ = write!(
                    body,
                    " notes: {}",
                    super::evidence::cut(notes, REQUEST_NOTES)
                );
            }
        }
        Some(body)
    }

    async fn mark_requests_handed_over(&self) {
        let write = crate::store::lead::LeadWrite::Meta {
            key: REQUESTS_HANDED_OVER.into(),
            value: crate::sys::now_ms().to_string(),
        };
        if let Err(error) = self.env.store.lead(write).await {
            log::warn("open requests not marked handed over", &[("error", &error)]);
        }
    }

    /// Mailbox confirmation can outlive a failed lane save. Under the turn,
    /// only retire the reason belonging to that exact delivered batch.
    pub(super) async fn clear_delivered(&self, rec: &mut Record) -> Result<bool, String> {
        if let Some(id) = rec.doubted_delivery()
            && self
                .delivery_state(&rec.key, id)
                .await
                .map_err(|e| e.to_string())?
                .as_deref()
                == Some("delivered")
        {
            rec.doubt = None;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) async fn save_receipt(&self, rec: &mut Record, rev: Revision) -> Result<(), String> {
        if self.clear_delivered(rec).await? {
            self.save(rec, Some(rev), None).await?;
        }
        Ok(())
    }

    /// Only a deferred local runtime or an already scheduled retry can remain waiting.
    pub(super) async fn recover_one(self: &Arc<Self>, key: &str, run: &str, why: Resume) -> bool {
        if self.starts.stopping.load(Ordering::Acquire) {
            return false;
        }
        if let Resume::Reattach(worker) | Resume::WorkerClose(worker) = &why
            && self.worker_up(worker).await.is_err()
        {
            return false;
        }
        if let Resume::WorkerClose(worker) = &why {
            self.finish_worker_close(key, run, worker).await;
            return false;
        }
        let retry = matches!(why, Resume::Retry);
        let Ok(turn) = self.turn(key).await else {
            return retry;
        };
        let Ok((mut rec, rev)) = self.load(key).await else {
            return retry;
        };
        if self.starts.stopping.load(Ordering::Acquire) || rec.run_id != run || !rec.open() {
            return false;
        }
        if let Resume::Reattach(worker) = &why
            && (rec.worker.as_ref() != Some(worker) || !self.can_reattach(&rec))
        {
            return false;
        }
        let resumable = rec.pending_reopen.is_some()
            || matches!(rec.state, State::Running | State::Rejected | State::Claimed);
        if retry && (!resumable || rec.intent.is_some() || rec.lost.is_none()) {
            return false;
        }
        if rec.intent.is_some() {
            let _ = self.finish_close(rec, rev).await;
            return false;
        }
        // A scheduled retry need not rescan the transcript, but a previous
        // watcher may have committed the mailbox proof and lost the lane save.
        if !retry {
            self.mailbox(key).recover_doubted().await;
        }
        if let Err(error) = self.save_receipt(&mut rec, rev).await {
            log::warn(
                "work receipt not updated",
                &[("lane", &key), ("error", &error)],
            );
        }
        if self.session(key).is_some() {
            return false;
        }
        let worker_back = rec.worker.is_some() && !matches!(why, Resume::Restart { .. });
        if let Some(run) = self.restart_locked(key, rec, rev, resumable).await {
            // A first restart can also defer. Publish under the turn so a later stop
            // or reopen can cancel it without the task's completion putting it back.
            if !retry {
                self.starts.schedule(key, run, None);
            }
            return true;
        }
        if worker_back
            && self.session(key).is_some()
            && let Ok((rec, _)) = self.load(key).await
            && let Some(worker) = &rec.worker
        {
            drop(turn);
            self.worker_note(&rec, worker, true).await;
        }
        false
    }

    async fn restart_locked(
        self: &Arc<Self>,
        key: &str,
        mut rec: Record,
        rev: Revision,
        resumable: bool,
    ) -> Option<String> {
        match self.recovery_ready(&rec).await {
            Ok(true) => {}
            Ok(false) => return None,
            Err(why) => {
                log::warn("lane recovery refused", &[("lane", &key), ("error", &why)]);
                self.not_restarted(&mut rec, rev, &why).await?;
                return None;
            }
        }
        let reopening = rec.pending_reopen.is_some();
        if self.unassigned_desk(&rec)
            && let Ok(_change) = self.desk_change.try_lock()
            && self.retire_unused(rec.clone(), rev).await
        {
            return None;
        }
        let (Some(id), Some(file)) = (rec.session_id.clone(), rec.session_file.clone()) else {
            self.recover_without_session(&mut rec, rev).await;
            return None;
        };
        if rec.state == State::Starting {
            let _ = self
                .unconfirmed(&mut rec, rev, "the hub stopped during the start")
                .await;
            return None;
        }
        let config = self.cfg();
        let authorized = rec.pending_reopen.as_ref().is_some_and(|p| p.owner);
        let admission = match self.admit_restart(&config, &rec, authorized).await {
            Ok(admission) => admission,
            Err(refusal) => {
                let defer = resumable && matches!(refusal, Refusal::LocalRuntime(_));
                let why = String::from(refusal);
                // An offline worker is retried on reconnect; a local policy denial is final.
                if reopening && !defer && rec.worker.is_none() {
                    Reply::Continuing.finish(self, key, Err(why)).await;
                    return None;
                }
                self.not_restarted(&mut rec, rev, &why).await?;
                return defer.then_some(rec.run_id);
            }
        };
        let resume_goal = resumable && rec.desk_draft.is_none() && !rec.local_agy();
        let switching = rec.model_request.is_some();
        let mut reply = if reopening {
            rec.prev = Some(State::Running);
            rec.state = State::Held;
            Reply::Continuing
        } else {
            Reply::Direct
        };
        let outcome = self
            .start(
                rec,
                rev,
                admission,
                &config,
                super::startup::Ownership::ResumeExisting((id.clone(), PathBuf::from(file))),
                &mut reply,
            )
            .await;
        if reopening {
            if !matches!(reply, Reply::Deferred(_)) {
                reply.finish(self, key, Ok(outcome)).await;
            }
            return None;
        }
        // A managed desk may have a new draft. Only restore input on the exact session.
        if outcome != "started" {
            return None;
        }
        let session = self
            .session(key)
            .filter(|s| s.snapshot().session_id.as_ref() == Some(&id))?;
        if switching {
            let inbox = self.inboxes.gate(key);
            if !self.drive_model(key, &session, &inbox, true).await {
                return None;
            }
        }
        if resume_goal
            && let Err(e) = goal_to(
                &*session,
                "resume",
                &[GoalStatus::Active, GoalStatus::Complete],
            )
            .await
        {
            // The session is live. A missing or paused goal is not a lost session.
            log::warn("lane goal not resumed", &[("lane", &key), ("error", &e)]);
        }
        // A committed switch can leave a pending continuation but no model request.
        // The watcher checks sent batches; release unsent wakes here after goal restore.
        self.flush_inbox(key, &session, true).await;
        None
    }

    async fn not_restarted(&self, rec: &mut Record, rev: Revision, why: &str) -> Option<()> {
        let reason = format!("not restarted: {why}");
        if rec.lost.as_ref() != Some(&reason) {
            rec.lost = Some(reason);
            self.save(rec, Some(rev), Some(format!("lost: {why}")))
                .await
                .ok()?;
        }
        Some(())
    }

    /// Hub shutdown: lanes are closed with end of input so their files stay theirs; the next hub
    /// brings them back (decision 9). Records keep their state.
    pub(crate) async fn shutdown(&self) {
        self.starts.cancel_all().await;
        let sessions: Vec<(String, Arc<R::Session>)> = self.live_map().drain().collect();
        let closes = sessions.iter().map(|(key, s)| async move {
            let stopped = super::supervisor::stop(&**s).await;
            self.keep(key, |rec| rec.startup_cleanup = Some(stopped.cleanup))
                .await;
        });
        futures_util::future::join_all(closes).await;
    }
}

impl<R: Runtime> Lanes<R> {
    async fn recover_without_session(&self, rec: &mut Record, rev: Revision) {
        if rec.state != State::Starting {
            return;
        }
        if rec.retryable_empty_open()
            && self.previous_exit(rec).await == Ok(Some(Cleanup::NotSpawned))
        {
            rec.startup_cleanup = Some(Cleanup::NotSpawned);
            let why = "no writer spawned; retry the original open (work.start if queued)";
            super::cleanup::hold_failed(rec, why);
            self.announce_hold(rec, rev, why).await;
            return;
        }
        self.unconfirmed(
            rec,
            rev,
            "the hub stopped during startup; writer ownership is unknown; work retained",
        )
        .await;
    }
}
