//! Fresh allocation and exact-session resume have different rollback authority.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use super::record::{Record, State};
use super::{Lanes, record, supervisor};
use crate::config::Config;
use crate::config::session::thinking_suffix;
use crate::host::dialogs::same_model;
use crate::host::inbox::ReceiptState;
use crate::host::{Control as _, Role, Runtime, StartError, StartSpec};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::omp::launch::Target;
use crate::store::lanes::Revision;

pub(super) enum Ownership {
    FreshAttempt,
    ResumeExisting((String, PathBuf)),
}

impl Ownership {
    fn needs_kickoff(&self, rec: &Record) -> bool {
        matches!(self, Self::FreshAttempt) && rec.desk_draft.is_none()
    }

    fn identity(&self) -> Option<&(String, PathBuf)> {
        match self {
            Self::FreshAttempt => None,
            Self::ResumeExisting(identity) => Some(identity),
        }
    }
}

/// Consume the verified identity once. A held session stays visible for inspection.
fn record_binding(
    rec: &mut Record,
    started: crate::host::Started,
    ownership: &Ownership,
    session: &impl crate::host::Control,
) -> Option<String> {
    // Fresh starts pass the entire selector to the engine. Only split off an effort
    // after it verified the shorter ID. Never reinterpret an existing pin.
    if ownership.identity().is_none()
        && rec.thinking.is_none()
        && let Some((base, level)) = (if rec.local_agy() {
            rec.agy_suffix(&session.snapshot())
        } else {
            thinking_suffix(&rec.model)
        })
        && let Some(model) = started.model.as_deref()
        && (same_model(base, model)
            || (base.contains('@') && session.snapshot().routed_model().as_deref() == Some(base)))
        && started.held.is_none()
        && session.model_check().is_none()
    {
        let base_len = base.len();
        rec.thinking = Some(level.to_owned());
        rec.model.truncate(base_len);
    }
    if rec.session_id.as_ref() != Some(&started.session_id) {
        rec.clear_model_choices();
    }
    rec.session_id = Some(started.session_id);
    rec.session_file = Some(started.file);
    rec.pid = started.pid;
    rec.start_note = None;
    if let Some(reason) = &started.held {
        rec.state = State::Held;
        rec.held_by = Some("hub".into());
        rec.hold_reason = Some(reason.clone());
        rec.start_note = Some("start held: model".into());
    } else if rec.desk_draft.is_some() && ownership.identity().is_none() {
        // A new category has no kickoff or goal following its binding.
        rec.state = State::Running;
    }
    started.held
}

impl<R: Runtime> Lanes<R> {
    /// The session directory, made private, and the start spec for a fresh or resumed session.
    fn start_spec(
        &self,
        rec: &Record,
        handle: String,
        resume: Option<&(String, PathBuf)>,
    ) -> Result<StartSpec, crate::sys::fs::FsError> {
        let sessions = self.env.state_dir.join("sessions");
        let dir = sessions.join("lanes").join(&rec.key);
        crate::sys::fs::ensure_private_dir(&sessions)?;
        crate::sys::fs::ensure_private_dir(&sessions.join("lanes"))?;
        crate::sys::fs::ensure_private_dir(&dir)?;
        let (target, expected) = match resume {
            Some((id, file)) => (Target::Resume(file.clone()), Some(id.clone())),
            None => (Target::Fresh(dir), None),
        };
        Ok(StartSpec {
            handle,
            role: Role::Lane,
            cwd: PathBuf::from(&rec.cwd),
            model: rec.model.clone(),
            thinking: rec.thinking.clone(),
            target,
            expected_id: expected,
            instructions: None,
            look_only: rec.look_only,
            worker: rec.worker.clone(),
            workspace: rec
                .empty_workspace
                .as_ref()
                .map(|token| crate::worker::WorkspaceIdentity {
                    key: rec.key.clone(),
                    token: token.clone(),
                }),
            quota_blocked: None,
        })
    }

    /// The start sequence after the record exists (LANE req. 15-16; HOST-19). Returns the outcome
    /// line: `started`, `recovering`, `start held: model`, `unconfirmed: ...` or `failed: ...`.
    pub(super) async fn start(
        self: &Arc<Self>,
        mut rec: Record,
        mut rev: Revision,
        admission: super::Admission<'_>,
        config: &Config,
        ownership: Ownership,
        reply: &mut super::replies::Reply,
    ) -> String {
        let began = Instant::now();
        let starting = self.starts.enter(&rec.key, &rec.run_id);
        let launched = async {
            let (_, cancel) = starting.as_ref().map_err(|why| StartError::Startup {
                stage: crate::host::startup::StartupStage::Prepare,
                outcome: crate::host::startup::StartupOutcome::Rejected,
                cleanup: crate::host::startup::Cleanup::NotSpawned,
                detail: why.clone(),
            })?;
            let spec = self
                .start_spec(&rec, crate::host::random_hex(8), ownership.identity())
                .map_err(|e| StartError::Refused(e.to_string()))?;
            let runtime = (self.env.make)(config, &admission.exe, rec.runtime);
            let launch = supervisor::Launch {
                record: &mut rec,
                revision: &mut rev,
                spec,
                reply,
            };
            self.supervise(&runtime, launch, cancel.clone()).await
        }
        .await;
        // The start and the kickoff's confirmation share the lead's start rule: one attempt's time
        // and its cleanup.
        let budget =
            crate::host::startup::STARTUP_BUDGET + crate::host::startup::STARTUP_CLEANUP_BUDGET;
        let (session, started) = match launched {
            Ok(Some(pair)) => pair,
            Ok(None) => return "recovering".into(),
            Err(failure) => {
                return self
                    .start_failed(rec, rev, &ownership, failure, reply)
                    .await;
            }
        };
        let events = match session.binding_events() {
            Ok(events) => events,
            Err(failure) => {
                rec.startup_cleanup = Some(supervisor::cleanup(&failure));
                return self
                    .start_failed(rec, rev, &ownership, failure, reply)
                    .await;
            }
        };
        let held = record_binding(&mut rec, started, &ownership, &*session);
        let binding = self
            .publish_binding(&rec, &mut rev, &session, &ownership, held.as_deref())
            .await;
        let inbox = match binding {
            Ok(inbox) => inbox,
            Err(e) => {
                let stopped = supervisor::stop(&*session).await;
                rec.startup_cleanup = Some(stopped.cleanup);
                return self
                    .start_failed(
                        rec,
                        rev,
                        &ownership,
                        StartError::Startup {
                            stage: crate::host::startup::StartupStage::Binding,
                            outcome: crate::host::startup::StartupOutcome::Rejected,
                            detail: format!("{e}; cleanup: {}", stopped.detail),
                            cleanup: stopped.cleanup,
                        },
                        reply,
                    )
                    .await;
            }
        };
        drop(admission);
        crate::sys::spawn_detached(Arc::clone(self).watch(
            rec.key.clone(),
            Arc::clone(&session),
            events,
            inbox,
        ));
        if let Some(reason) = held {
            if matches!(reply, super::replies::Reply::Continuing) {
                self.alert_reopen_held(&rec.key, &reason, reply).await;
            } else {
                self.alert(&rec.key, "start held: model", &reason, true)
                    .await;
            }
            return "start held: model".into();
        }
        // A headless lane keeps working on the model OMP runs: the check is told once and shown in
        // its status (O11).
        if let Some(reason) = session.model_check() {
            self.alert(&rec.key, "model check", &reason, false).await;
        }
        if !ownership.needs_kickoff(&rec) {
            return "started".into();
        }
        self.finish_fresh_start(&mut rec, rev, &session, began, began + budget)
            .await
    }

    /// Reject an unavailable workflow before exposing a live writer. The caller
    /// still owns the child and can stop it without a watcher or a delivery in doubt.
    async fn publish_binding(
        &self,
        rec: &Record,
        rev: &mut Revision,
        session: &Arc<R::Session>,
        ownership: &Ownership,
        held: Option<&str>,
    ) -> Result<Arc<super::InboxGate>, String> {
        if ownership.needs_kickoff(rec)
            && held.is_none()
            && let Some(workflow) = rec.workflow
            && !session.workflows().await.contains(&workflow)
        {
            return Err(format!(
                "the bound session does not advertise {}; no kickoff was sent",
                workflow.name()
            ));
        }
        let inbox = self.inboxes.gate(&rec.key);
        *inbox.writer.lock().await = rec.model_request.is_some();
        self.live_map().insert(rec.key.clone(), Arc::clone(session));
        let note = held.map(|reason| format!("start held: {reason}"));
        *rev = self.save(rec, Some(*rev), note).await?;
        // A held reopen also ends its episode; a later exit gets a fresh window.
        if ownership.identity().is_some() && (rec.pending_reopen.is_none() || held.is_some()) {
            self.end_episode(&rec.key).await?;
        }
        Ok(inbox)
    }

    /// Only a freshly bound allocation may receive a kickoff or a new goal.
    async fn finish_fresh_start(
        &self,
        rec: &mut Record,
        rev: Revision,
        session: &Arc<R::Session>,
        began: Instant,
        deadline: Instant,
    ) -> String {
        // OMP's TUI (tern) takes a goal only between turns and starts no turn for it, so a tern
        // lane's goal comes before the kickoff; over rpc (headless) a goal set while idle starts a
        // turn of its own, so it follows the kickoff, whose turn is then running.
        let goal_first = rec.runtime == crate::config::session::RuntimeKind::Tern;
        if goal_first && let Err(why) = self.set_goal(rec, session).await {
            return self.unconfirmed(rec, rev, &why).await;
        }
        let kickoff = record::kickoff(rec, &[]);
        let delivered = self
            .deliver_wait(
                &rec.key,
                session,
                &kickoff,
                &format!("kickoff:{}", rec.run_id),
                deadline,
                rec.workflow,
            )
            .await;
        let delivered = match delivered {
            Ok(state) => state,
            Err(why) => return self.unconfirmed(rec, rev, &why).await,
        };
        if delivered != ReceiptState::Delivered {
            return self
                .unconfirmed(
                    rec,
                    rev,
                    "the kickoff was not confirmed in the session file",
                )
                .await;
        }
        self.start_latency.record(began.elapsed());
        if !goal_first && let Err(why) = self.set_goal(rec, session).await {
            return self.unconfirmed(rec, rev, &why).await;
        }
        rec.state = State::Running;
        let note = "started".to_string();
        if let Err(e) = self.save(rec, Some(rev), Some(note)).await {
            return self.unconfirmed(rec, rev, &e).await;
        }
        self.status_word(rec).await;
        self.emit(
            Emit::new(EventKind::LaneStarted, Severity::Info, false, &rec.key)
                .with("lane", &rec.key)
                .with("detail", format!("started on {} in {}", rec.model, rec.cwd)),
        );
        self.nudge.notify_one();
        "started".into()
    }
}
