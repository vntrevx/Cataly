//! An accepted reopen outlives its requester and hub: one episode, one run and one ledgered note.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::record::State;
use super::{Lanes, replies::Reply, startup::Ownership};
use crate::host::inbox::ReceiptState;
use crate::host::startup::Recovery;
use crate::host::{Control, Runtime};

#[path = "reopen_record.rs"]
mod record;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Pending {
    /// Together with the lane target, this identifies the durable recovery episode.
    pub(super) episode_ms: i64,
    note: Option<String>,
    step: Step,
    /// An accepted owner override stays with this recovery episode, not with later restarts.
    #[serde(default)]
    pub(super) owner: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    Starting { run_id: String },
    RunCommitted,
}

impl<R: Runtime> Lanes<R> {
    pub(super) async fn reopen_task(
        self: &Arc<Self>,
        key: &str,
        note: Option<&str>,
        owner: Option<crate::hub::owner::Word>,
    ) -> Result<String, String> {
        // Share the key with fresh opens through preflight and note delivery. A retry
        // belongs to the recovery pass, not to a new request for the same key.
        let _opening = super::Opening::enter(&self.opening, key)?;
        if self.starts.in_progress(Some(key)) {
            return Err(format!("busy: lane {key} is already starting"));
        }
        let _turn = self.turn(key).await?;
        let (mut rec, mut rev) = self.load(key).await?;
        let worktree_use = self.worktree_use.read().await;
        let (id, file) = self.reopen_source(&rec, note, owner.is_some()).await?;
        let config = self.cfg();
        let authorized = owner.is_some() || rec.pending_reopen.as_ref().is_some_and(|p| p.owner);
        let admission = self
            .admission(&config, Some(key), rec.worker.as_deref(), authorized)
            .await?;
        self.tern_spend(&rec).await?;
        if let Some(word) = &owner {
            crate::hub::owner::once(&self.env.store, word, &format!("lane.reopen:{key}")).await?;
        }
        let target = format!("lane:{key}");
        let recovery = Recovery {
            store: &self.env.store,
            target: &target,
        };
        // A manual retry may win the turn before the pass. It inherits the outstanding
        // thread result, but a retry after a terminal hold has a new requester only.
        let mut reply = if let Some(pending) = &rec.pending_reopen
            && recovery.read().await?.is_some_and(|episode| {
                episode.state == "active"
                    && episode.started_ms == pending.episode_ms
                    && episode.session_id == id
            }) {
            Reply::Continuing
        } else {
            Reply::Direct
        };
        let episode = recovery
            .begin(&id, crate::host::startup::Begin::Reset)
            .await?;
        let pending = rec.pending_reopen.get_or_insert_with(|| Pending {
            episode_ms: episode.started_ms,
            note: note.map(str::to_string),
            step: Step::Starting {
                run_id: crate::host::random_hex(8),
            },
            owner: authorized,
        });
        pending.episode_ms = episode.started_ms;
        pending.owner = authorized;
        // An explicit reopen of a retired conversation is a manual lane, not an orphan.
        if rec.desk_draft.is_some() {
            rec.desk_draft = self.assigned(key).then_some(false);
        }
        rec.intent = None;
        rec.prev = Some(State::Running);
        rec.state = State::Held;
        rec.held_by = Some("reopen".into());
        rec.hold_reason = None;
        rec.start_note = None;
        rev = self
            .save(
                &rec,
                Some(rev),
                Some("reopen accepted; intent recorded before startup".into()),
            )
            .await?;
        drop(worktree_use);
        self.starts.unschedule(key);
        let attempt = async {
            // Record the recovery intent before interrupting the old writer. A crash resumes
            // the same episode; a new allocation never races an unconfirmed old process.
            if let Some(session) = self.session(key) {
                let stopped = super::supervisor::stop(&*session).await;
                rec.startup_cleanup = Some(stopped.cleanup);
                rev = self
                    .save(
                        &rec,
                        Some(rev),
                        Some(format!(
                            "owner restart interrupted the work session: {}",
                            stopped.detail
                        )),
                    )
                    .await?;
                if session.alive() || !stopped.cleanup.confirmed() {
                    return Err("the old writer's exit is unconfirmed; restart stays held".into());
                }
                self.drop_session(key);
            }
            Ok(self
                .start(
                    rec,
                    rev,
                    admission,
                    &config,
                    Ownership::ResumeExisting((id, PathBuf::from(file))),
                    &mut reply,
                )
                .await)
        }
        .await;
        Ok(reply.finish(self, key, attempt).await)
    }

    /// Validate the saved conversation and the note already owned by any pending episode.
    async fn reopen_source(
        &self,
        rec: &super::record::Record,
        note: Option<&str>,
        owner: bool,
    ) -> Result<(String, String), String> {
        reopen_allowed(rec, owner)?;
        if let Some(pending) = &rec.pending_reopen
            && note.is_some()
            && note != pending.note.as_deref()
        {
            return Err("a pending reopen already owns its note; finish or park it before replacing the request".into());
        }
        let (Some(id), Some(file)) = (rec.session_id.clone(), rec.session_file.clone()) else {
            return Err("no recorded session ID".into());
        };
        if let Some(worker) = &rec.worker
            && crate::worker::split_remote(std::path::Path::new(&file))
                .is_none_or(|(name, _)| name != worker)
        {
            return Err("the saved session file is not on this worker".into());
        }
        let verified = crate::omp::transcript::verify(
            PathBuf::from(&file),
            self.session_root(rec),
            id.clone(),
            crate::omp::transcript::Folder::Exactly(PathBuf::from(&rec.cwd)),
        )
        .await;
        if !matches!(verified, Ok(Some(_))) {
            return Err("the saved session file is missing or its header names another session or directory".into());
        }
        super::preservation::canonical_path(&rec.place(), &rec.cwd).await?;
        if !owner && self.session(&rec.key).is_some() {
            return Err("a live session already runs this session".into());
        }
        Ok((id, file))
    }

    pub(super) async fn finish_reopen(self: &Arc<Self>, key: &str) -> Result<String, String> {
        let (mut rec, mut rev, session) = self.control_session(key, None).await?;
        let (_finishing, mut cancel) = self.starts.enter(key, &rec.run_id)?;
        let pending = rec
            .pending_reopen
            .as_ref()
            .ok_or("no pending reopen intent")?;
        let target = format!("lane:{key}");
        let recovery = Recovery {
            store: &self.env.store,
            target: &target,
        };
        let episode = recovery
            .read()
            .await?
            .ok_or("reopen recovery episode is missing")?;
        if episode.started_ms != pending.episode_ms
            || rec.session_id.as_ref() != Some(&episode.session_id)
            || episode.state != "active"
        {
            return Err("the pending reopen does not own an active recovery episode".into());
        }
        let commit = matches!(pending.step, Step::Starting { .. });
        if rec.model_request.is_some() {
            let inbox = self.inboxes.gate(key);
            if !self.drive_model(key, &session, &inbox, true).await {
                return Err("the pending model change could not settle before reopen".into());
            }
            (rec, rev, _) = self.control_session(key, None).await?;
        }
        if commit {
            rev = self.commit_reopen(&mut rec, rev).await?;
        }
        // The note keeps the same request ID through cancellation and restart.
        let completed = async {
            self.resume_locked(rec, rev).await?;
            let (mut rec, rev) = self.load(key).await?;
            let pending = rec
                .pending_reopen
                .as_ref()
                .ok_or("reopen intent disappeared")?;
            let id = rec
                .session_id
                .as_deref()
                .ok_or("reopened session identity disappeared")?;
            let note_state = if let Some(note) = &pending.note {
                let session = self.session(key).ok_or("the work session ended")?;
                Some(
                    self.deliver_wait(
                        key,
                        &session,
                        note,
                        &format!("reopen-note:{}", rec.run_id),
                        (Instant::now() + Duration::from_secs(30)).into_std(),
                        None,
                    )
                    .await?,
                )
            } else {
                None
            };
            let text = match note_state {
                None | Some(ReceiptState::Delivered) => {
                    format!("resumed on session {id} with run {}", rec.run_id)
                }
                Some(state) => format!(
                    "resumed on session {id}; the note is {state:?}; its accepted ledger is kept"
                )
                .to_lowercase(),
            };
            rec.pending_reopen = None;
            self.save(
                &rec,
                Some(rev),
                Some("reopen completed; intent cleared".into()),
            )
            .await?;
            recovery.end("bound", None).await?;
            Ok::<_, String>(text)
        };
        tokio::select! {
            biased;
            () = crate::host::startup::cancelled(&mut cancel) =>
                Err("reopen interrupted; intent and accepted note retained".into()),
            result = completed => result,
        }
    }
}

fn reopen_allowed(rec: &super::record::Record, owner: bool) -> Result<(), String> {
    // An empty workspace's recorded park must settle through close before reopening.
    let legacy_parked_held = rec.empty_workspace.is_none()
        && rec.state == State::Held
        && rec.intent.as_ref().is_some_and(|i| i.outcome == "parked");
    if rec.intent.is_some() && !legacy_parked_held {
        return Err("finish the recorded close before reopening".into());
    }
    if rec.state != State::Closed
        && !legacy_parked_held
        && rec.lost.is_none()
        && rec.pending_reopen.is_none()
        && !owner
    {
        return Err("only a closed, lost or parked work session is reopened".into());
    }
    Ok(())
}
