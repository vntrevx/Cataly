//! Admission and launch of a validated work session, shared by direct and queued opens.

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use super::record::{self, Record, State};
use super::{Admission, Lanes, Posted, ThreadStart, evidence, git, replies, startup, workspace};
use crate::config::Config;
use crate::host::Runtime;
use crate::store::lanes::{LaneDone, LaneWrite, Revision};
use crate::sys::now_ms;

impl<R: Runtime> Lanes<R> {
    pub(super) async fn replayed_open(
        &self,
        id: String,
        digest: &str,
        empty: bool,
    ) -> Result<Option<Value>, String> {
        let earlier = self
            .env
            .store
            .read(move |r| r.open_dedupe(&id))
            .await
            .map_err(|e| e.to_string())?;
        let Some((saved, key, outcome)) = earlier else {
            return Ok(None);
        };
        if saved != digest {
            return Err("this request ID was used for an open with other inputs".into());
        }
        if let Some(outcome) = outcome {
            return Ok(Some(
                json!({ "key": key, "outcome": outcome, "repeat": true }),
            ));
        }
        if !empty
            || self
                .open_row(&key)
                .await?
                .is_some_and(|(rec, _)| !rec.retryable_empty_open())
        {
            return Err(
                "an earlier open with this request ID is unconfirmed; inspect first".into(),
            );
        }
        Ok(None)
    }

    pub(super) fn build(v: &record::Validated, config: &Config, run_id: String) -> Record {
        let runtime = if v.worker.is_some() {
            crate::config::session::RuntimeKind::Headless
        } else {
            config.sessions.runtime
        };
        let now = now_ms();
        Record {
            key: v.key.clone(),
            title: v.title.clone(),
            brief: v.brief.clone(),
            checks: v.checks.clone(),
            thread: v.thread.clone(),
            cwd: v.checkout.as_ref().map_or_else(
                || "(allocated on the worker)".into(),
                |checkout| {
                    checkout.worktree.as_ref().map_or_else(
                        || checkout.cwd.display().to_string(),
                        |worktree| worktree.path.clone(),
                    )
                },
            ),
            model: v.model.clone(),
            thinking: None,
            origin: v.origin.clone(),
            look_only: v.look_only,
            workflow: v.workflow,
            worktrees: Vec::new(),
            state: State::Starting,
            prev: None,
            outcome: None,
            opened_ms: now,
            closed_ms: None,
            run_id,
            handle: None,
            session_id: None,
            session_file: None,
            earlier_ids: Vec::new(),
            pid: None,
            start_note: None,
            startup_cleanup: Some(crate::host::startup::Cleanup::Unknown),
            pending_reopen: None,
            model_request: None,
            held_by: None,
            hold_reason: None,
            claim: None,
            submissions: Vec::new(),
            objection: Vec::new(),
            intent: None,
            receipt: Vec::new(),
            lost: None,
            doubt: None,
            watch: record::Watch::default(),
            spend: None,
            runtime,
            worker: v.worker.clone(),
            empty_workspace: None,
            memory_origin: None,
            empty_owner_admitted: false,
            empty_kickoff_pending: false,
            desk_draft: None,
        }
    }

    async fn prepare_open(
        &self,
        config: &Config,
        valid: &record::Validated,
        request_id: Option<&str>,
        digest: &str,
        thread_from: Option<ThreadStart<'_>>,
        has_kickoff: bool,
    ) -> Result<(Record, Revision, Admission<'_>, Option<String>), String> {
        let prior = self.open_row(&valid.key).await?;
        let reserved = self.workspace_reservation(valid, digest).await?;
        let empty = valid.checkout.is_none();
        if let Some((rec, _)) = &prior
            && !(rec.retryable_empty_open()
                && reserved
                    .as_ref()
                    .is_some_and(|(r, _)| rec.empty_workspace.as_ref() == Some(&r.token))
                && self.session(&rec.key).is_none())
        {
            return Err(format!(
                "the key {} is already used by a work session",
                valid.key
            ));
        }
        if empty && prior.is_none() {
            self.preflight_empty_owner(valid).await?;
        }
        let admission = self
            .admission(
                config,
                Some(&valid.key),
                Some(&valid.model),
                valid.worker.as_deref(),
                valid.owner_word.is_some()
                    || prior
                        .as_ref()
                        .is_some_and(|(rec, _)| rec.empty_owner_admitted),
            )
            .await?;
        let worker_link = if empty {
            let worker = valid
                .worker
                .as_deref()
                .ok_or("empty workspace needs a named worker")?;
            Some(self.empty_worker(worker).await?)
        } else {
            None
        };
        if empty {
            self.remember_open_id(request_id, digest, &valid.key)
                .await?;
        }
        if let Some((mut rec, rev)) = prior {
            if self.previous_exit(&rec).await? != Some(crate::host::startup::Cleanup::NotSpawned) {
                return Err("no proof that the original OMP never spawned; inspect first".into());
            }
            self.verify_empty_workspace(&rec).await?;
            rec.state = State::Starting;
            rec.prev = None;
            rec.held_by = None;
            rec.hold_reason = None;
            rec.lost = None;
            rec.start_note = None;
            rec.startup_cleanup = Some(crate::host::startup::Cleanup::NotSpawned);
            rec.run_id = crate::host::random_hex(8);
            let rev = self
                .save(&rec, Some(rev), Some("retrying the original open".into()))
                .await?;
            let note = rec.worker.as_deref().map(workspace::empty_workspace_note);
            return Ok((rec, rev, admission, note));
        }
        let mut rec = Self::build(valid, config, crate::host::random_hex(8));
        rec.empty_kickoff_pending = empty && has_kickoff;
        if !empty && let Some(word) = &valid.owner_word {
            // Refuse known bad inputs before spending the override on a thread or checkout.
            // The path is checked again at Git time, after any thread creation.
            if let Some(ThreadStart::Message(source)) = thread_from {
                Self::thread_source(source)?;
            }
            if valid.worker.is_none()
                && let Some(checkout) = &valid.checkout
                && let Some(w) = &checkout.worktree
            {
                git::check_worktree(&checkout.cwd, &w.path, &w.branch, &w.base)?;
            }
            crate::hub::owner::once(&self.env.store, word, &format!("lane.open:{}", valid.key))
                .await?;
        }
        let reserved = self.reserve_workspace(valid, digest, reserved).await?;
        if let Some(source) = thread_from {
            rec.thread = Some(self.start_thread(&rec.key, &rec.title, source).await?);
        }
        // Record first, then spawn (LANE req. 15c).
        let (rev, note) = self
            .allocate_workspace(&mut rec, valid, reserved, worker_link.as_deref())
            .await?;
        Ok((rec, rev, admission, note))
    }

    pub(super) async fn preflight_empty_owner(
        &self,
        valid: &record::Validated,
    ) -> Result<(), String> {
        if let Some(word) = &valid.owner_word {
            crate::hub::owner::preflight(
                &self.env.store,
                word,
                &format!("lane.open:{}", valid.key),
            )
            .await?;
        }
        Ok(())
    }

    pub(super) async fn remember_open_id(
        &self,
        request_id: Option<&str>,
        digest: &str,
        key: &str,
    ) -> Result<(), String> {
        let Some(request_id) = request_id else {
            return Ok(());
        };
        match self
            .env
            .store
            .lanes(LaneWrite::Dedupe {
                request_id: request_id.into(),
                digest: digest.into(),
                key: key.into(),
            })
            .await
            .map_err(|e| e.to_string())?
        {
            LaneDone::Refused(why) => Err(why),
            _ => Ok(()),
        }
    }

    /// Opens one lane; the outcome and, for a lane on a worker, the line saying where it runs.
    pub(super) async fn open_one(
        self: &Arc<Self>,
        valid: record::Validated,
        request_id: Option<String>,
        digest: String,
        thread_from: Option<ThreadStart<'_>>,
        kickoff: Option<String>,
    ) -> Result<(String, Option<String>), String> {
        let empty = valid.checkout.is_none();
        let turn = if empty {
            Some(self.turn(&valid.key).await?)
        } else {
            None
        };
        let config = self.cfg();
        let (rec, rev, admission, note) = self
            .prepare_open(
                &config,
                &valid,
                request_id.as_deref(),
                &digest,
                thread_from,
                kickoff.is_some(),
            )
            .await?;
        if !empty {
            let _ = self
                .remember_open_id(request_id.as_deref(), &digest, &rec.key)
                .await;
        }
        let (key, thread) = (rec.key.clone(), rec.thread.clone());
        let outcome = self
            .start(
                rec,
                rev,
                admission,
                &config,
                startup::Ownership::FreshAttempt,
                &mut replies::Reply::default(),
            )
            .await;
        if let Some(rid) = request_id
            && !outcome.starts_with("unconfirmed")
            && !(empty
                && outcome.starts_with("failed")
                && self
                    .open_row(&key)
                    .await?
                    .is_some_and(|(rec, _)| rec.retryable_empty_open()))
        {
            let _ = self
                .env
                .store
                .lanes(LaneWrite::DedupeOutcome {
                    request_id: rid,
                    key: key.clone(),
                    outcome: outcome.clone(),
                })
                .await;
        }
        if outcome.starts_with("failed") {
            return Err(outcome);
        }
        if let (Some(text), Some(thread)) = (kickoff, thread) {
            let text = match (&note, empty) {
                (Some(n), false) => format!("{text}\n{n}"),
                _ => text,
            };
            self.post_kickoff(&key, &thread, &text, turn.as_ref())
                .await?;
        }
        Ok((outcome, note))
    }

    /// Posts the kickoff line once into the lane's new thread; a failure is an alert.
    async fn post_kickoff(
        &self,
        key: &str,
        thread: &str,
        text: &str,
        turn: Option<&OwnedMutexGuard<()>>,
    ) -> Result<(), String> {
        let Some(id) = thread.strip_prefix("discord:") else {
            return Ok(());
        };
        let body = evidence::thread_text(text);
        let seed = format!("lane-kickoff:{key}");
        match self.env.threads.post(id, &body, &seed, &[]).await {
            Posted::Confirmed => {
                if turn.is_some() {
                    let save = async {
                        let (mut rec, rev) = self.load(key).await?;
                        rec.empty_kickoff_pending = false;
                        self.save(&rec, Some(rev), None).await
                    };
                    save.await.map_err(|e| {
                        format!("Discord confirmed kickoff; recording it failed: {e}")
                    })?;
                }
            }
            Posted::Rejected(why) | Posted::Uncertain(why) => {
                self.alert_home(key, "kickoff not posted", &why, false)
                    .await;
            }
        }
        Ok(())
    }
}
