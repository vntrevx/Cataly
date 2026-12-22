//! Durable recovery decisions, including the pre-supervisor lane-record upgrade boundary.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::life::goal_to_unless;
use super::record::{Record, State};
use super::startup::Ownership;
use super::{AdmissionError, Lanes, RestartNotice};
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

pub(super) enum Resume {
    Startup,
    RuntimeReady,
    AfterExit(GoalStatus, super::life::Restarts),
}

impl<R: Runtime> Lanes<R> {
    async fn admit_restart(
        &self,
        config: &crate::config::Config,
        rec: &Record,
    ) -> Result<PathBuf, AdmissionError> {
        let exe = self
            .admission(
                config,
                rec.worker.as_deref(),
                rec.pending_reopen.as_ref().is_some_and(|p| p.owner),
            )
            .await?;
        self.tern_spend(rec)
            .await
            .map_err(AdmissionError::Refused)?;
        Ok(exe)
    }

    /// `None` is the legacy no-journal case: the caller must still prove a free lease.
    pub(super) async fn previous_exit(&self, rec: &Record) -> Result<Option<Cleanup>, String> {
        if let Some(cleanup) = rec.startup_cleanup.filter(|cleanup| cleanup.confirmed()) {
            if matches!(
                (cleanup, rec.worker.is_some()),
                (Cleanup::LocalReaped, true) | (Cleanup::WorkerReaped, false)
            ) {
                return Err("the previous writer's exit was recorded on another machine".into());
            }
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

    pub(super) async fn recovery_hold(&self, rec: &Record) -> Result<Option<String>, String> {
        if rec.state == State::Held
            && (rec.pending_reopen.is_none()
                || rec.start_note.as_deref() == Some("start held: model"))
        {
            return Ok(Some(
                rec.lost
                    .as_ref()
                    .or(rec.hold_reason.as_ref())
                    .cloned()
                    .unwrap_or_else(|| "startup held for inspection".into()),
            ));
        }
        let target = format!("lane:{}", rec.key);
        let episode = Recovery {
            store: &self.env.store,
            target: &target,
        }
        .read()
        .await?;
        if let Some(pending) = &rec.pending_reopen
            && episode
                .as_ref()
                .is_none_or(|episode| episode.started_ms != pending.episode_ms)
        {
            return Err("pending reopen belongs to a different or missing recovery episode".into());
        }
        Ok(episode
            .filter(|episode| episode.state == "held")
            .map(|episode| {
                episode
                    .detail
                    .unwrap_or_else(|| "explicit owner retry required".into())
            }))
    }

    pub(super) async fn prune_attempts(&self) {
        if let Err(error) = ownership::prune(&self.env.state_dir, &self.env.store).await {
            crate::log::warn("lane attempt records retained", &[("error", &error)]);
        }
    }

    /// Hub start (LANE req. 70; decision 9): finish recorded intents, bring every lane that was
    /// running back on its exact file once the lease is free, resume goals that were active, leave
    /// held lanes held, then report the resumed-session and unanswered-message counts.
    pub(super) async fn recover(
        self: &Arc<Self>,
        restart_notice: RestartNotice,
    ) -> Vec<(String, Revision)> {
        let mut waiting = Vec::new();
        let rows = match self.env.store.read(|r| r.lanes(true)).await {
            Ok(rows) => rows,
            Err(e) => {
                log::warn("lane recovery skipped", &[("error", &e)]);
                return waiting;
            }
        };
        let mut had_work = false;
        for row in rows {
            had_work |= row.state == State::Running.name() || row.state == State::Starting.name();
            if let Some(rev) = Box::pin(self.recover_one(&row.key, None)).await {
                waiting.push((row.key.clone(), rev));
            }
            let (this, key) = (Arc::clone(self), row.key);
            crate::sys::spawn_detached(async move { this.unposted_progress(&key).await });
        }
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
        self.prune_attempts().await;
        waiting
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

    /// Return a revision only when a local prerequisite prevented admission, before any
    /// launch. An owner action or a new run invalidates that revision under the lane turn.
    pub(super) async fn recover_one(
        self: &Arc<Self>,
        key: &str,
        waiting: Option<Revision>,
    ) -> Option<Revision> {
        let _turn = self.turn(key).await.ok()?;
        let (mut rec, rev) = self.load(key).await.ok()?;
        if let Some(expected) = waiting
            && (rev != expected
                || rec.lost.is_none()
                || !can_wait_for_runtime(&rec)
                || self.starts.interrupted(key))
        {
            return None;
        }
        if rec.intent.is_some() {
            let _ = self.finish_close(rec, rev).await;
            return None;
        }
        if !matches!(self.recovery_hold(&rec).await, Ok(None))
            || !rec.open()
            || self.session(key).is_some()
        {
            return None;
        }
        if self.unassigned_desk(&rec)
            && let Ok(_change) = self.desk_change.try_lock()
            && self.retire_unused(rec.clone(), rev).await
        {
            return None;
        }
        if rec.session_id.is_none() || rec.session_file.is_none() {
            self.recover_without_session(&mut rec, rev).await;
            return None;
        }
        if rec.state == State::Starting {
            let _ = self
                .unconfirmed(&mut rec, rev, "the hub stopped during the start")
                .await;
            return None;
        }
        // The lane revision does not protect the file. Recheck the header and its
        // location after waiting for the runtime, before handing it to a new writer.
        let source = if local_running(&rec) {
            match self.reopen_source(&rec, None).await {
                Ok(source) => source,
                Err(why) => {
                    super::cleanup::hold_failed(&mut rec, &why);
                    self.announce_hold(&rec, rev, &why).await;
                    return None;
                }
            }
        } else {
            (rec.session_id.clone()?, rec.session_file.clone()?)
        };
        let cause = if waiting.is_some() {
            Resume::RuntimeReady
        } else {
            Resume::Startup
        };
        self.recover_existing(key, rec, rev, source, cause).await
    }

    /// Under the lane turn, with a confirmed previous binding. A death watch also knows the
    /// last goal; unlike hub startup, it need not ask OMP to resume an inactive goal.
    pub(super) async fn recover_existing(
        self: &Arc<Self>,
        key: &str,
        mut rec: Record,
        rev: Revision,
        (id, file): (String, String),
        cause: Resume,
    ) -> Option<Revision> {
        let exit_goal = match cause {
            Resume::AfterExit(goal, _) => Some(goal),
            Resume::Startup | Resume::RuntimeReady => None,
        };
        let config = self.cfg();
        let exe = match self.admit_restart(&config, &rec).await {
            Ok(exe) => exe,
            Err(error) => {
                let wait = matches!(error, AdmissionError::LocalRuntime(_))
                    && exit_goal.is_none()
                    && can_wait_for_runtime(&rec);
                let e = String::from(error);
                rec.lost = Some(format!("not restarted: {e}"));
                let saved = self.save(&rec, Some(rev), Some(format!("lost: {e}"))).await;
                if exit_goal.is_some() {
                    self.process_gone(key, "restart refused; inspect work status before reopening");
                }
                return saved.ok().filter(|_| wait);
            }
        };
        rec.lost = None;
        let was_active = matches!(rec.state, State::Running | State::Rejected | State::Claimed);
        let local = local_running(&rec);
        let reopening = rec.pending_reopen.is_some();
        let desk = rec.desk_draft.is_some() && !reopening;
        if reopening {
            rec.prev = Some(State::Running);
            rec.state = State::Held;
        }
        // The death watch already committed the exit and its cleanup under this turn. The
        // supervisor clears that loss only after it proves the old writer's lease is free.
        let rev = if exit_goal.is_some() {
            rev
        } else {
            self.save(&rec, Some(rev), None).await.ok()?
        };
        let identity = (id.clone(), PathBuf::from(file));
        let startup = matches!(cause, Resume::Startup);
        let ownership = match cause {
            Resume::AfterExit(_, restarts) => Ownership::AfterExit(identity, restarts),
            Resume::Startup | Resume::RuntimeReady => Ownership::ResumeExisting(identity),
        };
        let outcome = self
            .start(
                rec,
                rev,
                exe,
                &config,
                ownership,
                &mut super::replies::Reply::default(),
            )
            .await;
        // A managed desk never has a goal to resume. Its verified binding may be a new draft.
        if outcome != "started" || desk {
            return None;
        }
        let session = self.session(key)?;
        if session.snapshot().session_id.as_deref() != Some(id.as_str()) {
            return None;
        }
        if reopening {
            if let Err(why) = self.finish_reopen(key).await {
                self.reopen_failed_locked(key, &why).await;
            }
            return None;
        }
        if !was_active || self.starts.interrupted(key) {
            return None;
        }
        if let Err(e) = self
            .resume_recovered_goal(key, &session, local, exit_goal)
            .await
        {
            if session.alive() && !self.starts.interrupted(key) {
                let why = format!("goal not resumed: {e}");
                if local {
                    self.hold_replacement(key, &session, &why).await;
                } else {
                    self.keep_locked(key, |r| r.lost = Some(why)).await;
                }
            }
            return None;
        }
        if !startup && session.alive() && !self.starts.interrupted(key) {
            self.flush_inbox(key, &session, true).await;
            self.nudge.notify_one();
            if exit_goal.is_some() {
                self.emit(
                    Emit::new(EventKind::WorkEnded, Severity::Info, false, key)
                        .with("lane", key)
                        .with("reason", "process exited; resumed the same session"),
                );
            }
        }
        None
    }

    /// Binding alone did not prove it safe to run. Save the hold before cleanup so
    /// another hub cannot reactivate this goal if we stop while closing the writer.
    async fn hold_replacement(&self, key: &str, session: &R::Session, why: &str) {
        self.keep_locked(key, |r| super::cleanup::hold_failed(r, why))
            .await;
        let stopped = super::supervisor::stop(session).await;
        if !session.alive() {
            self.drop_session(key);
        }
        self.keep_locked(key, |r| r.startup_cleanup = Some(stopped.cleanup))
            .await;
        self.alert(key, "start held", why, true).await;
    }

    async fn resume_recovered_goal(
        &self,
        key: &str,
        session: &R::Session,
        local: bool,
        exit_goal: Option<GoalStatus>,
    ) -> Result<GoalStatus, String> {
        if local {
            let snap = session.snapshot();
            let current = snap.goal.as_ref().ok_or("goal unknown")?.status;
            if snap.input_blocked || snap.quota_blocked.is_some() || current == GoalStatus::Blocked
            {
                return Err("the restored session is blocked".into());
            }
            if current == GoalStatus::Complete
                || exit_goal == Some(current)
                || (exit_goal.is_none() && current != GoalStatus::Paused)
            {
                return Ok(current);
            }
            // OMP restores an active goal paused. No other change authorizes a resume.
            if current != GoalStatus::Paused || exit_goal.is_some_and(|g| g != GoalStatus::Active) {
                return Err("the goal changed while the session was down".into());
            }
        }
        goal_to_unless(
            session,
            "resume",
            &[GoalStatus::Active, GoalStatus::Complete],
            || self.starts.interrupted(key),
        )
        .await
    }

    /// Hub shutdown: lanes are closed with end of input so their files stay theirs; the next hub
    /// brings them back (decision 9). Records keep their state.
    pub(crate) async fn shutdown(&self) {
        self.starts.cancel_all().await;
        let sessions: Vec<(String, Arc<R::Session>)> = self.live_map().drain().collect();
        let closes = sessions.iter().map(|(key, s)| async move {
            let already_gone = !s.alive();
            let stopped = super::supervisor::stop(&**s).await;
            let snap = s.snapshot();
            self.keep(key, |rec| {
                if rec.handle.as_deref() != Some(snap.handle.as_str()) {
                    return;
                }
                rec.startup_cleanup = Some(stopped.cleanup);
                // Draining the live map can precede the death watch. An exit we did
                // not initiate has no completed safety decision or restart budget here.
                if already_gone && local_running(rec) {
                    super::cleanup::hold_failed(
                        rec,
                        "process exited before hub shutdown; explicit reopen required",
                    );
                }
            })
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
        let _ = self
            .unconfirmed(
                rec,
                rev,
                "the hub stopped during startup; writer ownership is unknown; work retained",
            )
            .await;
    }
}

pub(super) fn local_running(rec: &Record) -> bool {
    rec.worker.is_none()
        && rec.runtime == crate::config::session::RuntimeKind::Headless
        && rec.state == State::Running
        && rec.intent.is_none()
        && rec.desk_draft.is_none()
        && rec.pending_reopen.is_none()
}

fn can_wait_for_runtime(rec: &Record) -> bool {
    local_running(rec) && rec.doubt.is_none() && rec.start_note.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_before_the_exit_watch_keeps_a_paused_goal_held() {
        use crate::host::testing::{Fake, spec};

        let (store, _writer, dir) = crate::store::tests::open_temp("lane-exit-shutdown");
        let (lanes, rec) = crate::lanes::tests::registration_lane(store, &dir).await;
        let fake = Fake::start();
        fake.set(|s| s.goal = Some("paused"));
        let mut start = spec("handle", None);
        start.role = crate::host::Role::Lane;
        let (session, bound) = fake.bind(start).await.unwrap();
        lanes
            .keep(&rec.key, |r| {
                r.session_id = Some(bound.session_id);
                r.session_file = Some(bound.file);
            })
            .await;
        lanes
            .live_map()
            .insert(rec.key.clone(), Arc::clone(&session));
        fake.exit();
        fake.wait_for(&session, |s| s.stop.is_some()).await;
        lanes.shutdown().await;

        let (saved, _) = lanes.load(&rec.key).await.unwrap();
        assert_eq!(saved.state, State::Held);
        assert!(lanes.recovery_hold(&saved).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn startup_does_not_resume_a_restored_budget_blocked_goal() {
        use crate::host::testing::{Fake, spec};

        let (store, _writer, dir) = crate::store::tests::open_temp("lane-blocked-resume");
        let (lanes, rec) = crate::lanes::tests::registration_lane(store, &dir).await;
        let fake = Fake::start();
        fake.set(|s| s.goal = Some("budget-limited"));
        let (session, _) = fake.bind(spec("handle", None)).await.unwrap();
        let result = lanes
            .resume_recovered_goal(&rec.key, &session, true, None)
            .await;
        assert!(result.is_err());
        assert_eq!(fake.seen("goal"), [] as [serde_json::Value; 0]);
        assert_eq!(
            session.snapshot().goal.as_ref().unwrap().status,
            GoalStatus::Blocked
        );
        fake.exit();
    }

    #[tokio::test]
    async fn a_stop_during_goal_readback_prevents_a_late_resume() {
        use crate::host::testing::{Fake, spec};

        let (store, _writer, dir) = crate::store::tests::open_temp("lane-resume-stop");
        let (lanes, rec) = crate::lanes::tests::registration_lane(store, &dir).await;
        let fake = Fake::start();
        fake.set(|s| s.goal = Some("paused"));
        let (session, _) = fake.bind(spec("handle", None)).await.unwrap();

        // Start on fresh evidence. OMP refuses the first resume while restoring the goal.
        // The stop arrives during the readback that would otherwise allow another try.
        let reads = fake.seen("get_state").len();
        fake.set(|s| {
            s.goal_refusals = ["goal not restored yet"].into();
            s.hold_states = true;
        });
        let resume =
            lanes.resume_recovered_goal(&rec.key, &session, true, Some(GoalStatus::Active));
        tokio::pin!(resume);
        tokio::select! {
            early = &mut resume => panic!("resume returned before readback: {early:?}"),
            _ = fake.wait_seen("get_state", reads + 1) => {}
        }
        let _stop = lanes.starts.cancel(&rec.key, Some(&rec.run_id));
        fake.set(|s| s.hold_states = false);
        fake.release_states();
        assert!(resume.await.is_err());
        assert_eq!(
            fake.seen("goal")
                .iter()
                .filter(|op| op["op"] == "resume")
                .count(),
            1
        );
        assert_eq!(
            session.snapshot().goal.as_ref().unwrap().status,
            GoalStatus::Paused
        );
        fake.exit();
    }
}
