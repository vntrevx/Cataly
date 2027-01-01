//! Explicit workflow requests. Discord commands supply only the method and task; they
//! cannot select another directory, worker, model, command check or capacity override.

use std::sync::Arc;

use super::{Lanes, OpenInput, Opening, SendMode, ThreadStart, record, revision_text};
use crate::config::{Config, session::RuntimeKind};
use crate::host::{Runtime, Workflow};
use crate::relay::discord::Snowflake;

impl<R: Runtime> Lanes<R> {
    pub(super) async fn workflow_enabled(
        &self,
        workflow: Workflow,
        local: bool,
        config: &Config,
    ) -> Result<(), String> {
        if crate::omp::superkit::enabled(&self.env.store).await?
            || (local
                && config.sessions.superkit_local_path.is_some()
                && workflow.runs_from_local_copy())
        {
            return Ok(());
        }
        Err("managed Superkit is off; omit workflow for ordinary work".into())
    }

    pub(super) async fn check_workflow(
        &self,
        valid: &record::Validated,
        config: &Config,
    ) -> Result<(), String> {
        let Some(workflow) = valid.workflow else {
            return Ok(());
        };
        if valid.worker.is_none() && config.sessions.runtime == RuntimeKind::Tern {
            return Err("managed workflows need a headless work session".into());
        }
        self.workflow_enabled(workflow, valid.worker.is_none(), config)
            .await
    }

    /// An interaction ID is a dedupe key, never an owner message citation.
    pub(crate) async fn discord_workflow(
        self: &Arc<Self>,
        channel: Snowflake,
        id: Snowflake,
        in_thread: bool,
        workflow: Workflow,
        task: &str,
    ) -> Result<String, String> {
        let request = format!("discord-command-{id}");
        if in_thread {
            let room = channel.to_string();
            let (key, run) = self
                .thread_route("discord", &room)
                .await?
                .ok_or("No open work session in this thread.")??;
            let (rec, revision) = self.load(&key).await?;
            if rec.run_id != run
                || rec.discord_thread() != Some(room.as_str())
                || rec.opened_ms > id.sent_ms()
            {
                return Err("The work session changed before the command reached it.".into());
            }
            let receipt = self
                .send(
                    &key,
                    task,
                    Some(&revision_text(revision)),
                    Some(&request),
                    SendMode::Workflow(workflow),
                    true,
                )
                .await?;
            return Ok(format!("{key}: {receipt}"));
        }
        let config = self.cfg();
        let watched = crate::relay::discord::intake::with_bots(self.bots(), &config.discord);
        if !watched.follow_threads || !watched.channels.contains(&channel) {
            return Err(
                "A new workflow needs a watched channel with follow_threads enabled.".into(),
            );
        }
        let key = format!("{}-{id}", workflow.name());
        let input = OpenInput {
            key: key.clone(),
            title: key.clone(),
            brief: Some(task.to_owned()),
            checks: serde_json::json!([]),
            workflow: Some(workflow),
            ..OpenInput::default()
        };
        let valid = record::validate(&input, &config.lanes)?;
        self.check_workflow(&valid, &config).await?;
        let source = format!("discord:{channel}/{id}");
        let digest = record::open_digest(&input, &valid, Some(&source), None, None);
        let _opening = Opening::enter(&self.opening, &key)?;
        if let Some(bots) = self.bots() {
            bots.check_open(&key, None).await?;
        }
        let _request = Opening::enter(&self.open_requests, &request)?;
        if self
            .replayed_open(request.clone(), &digest, false)
            .await?
            .is_some()
        {
            return Ok(format!("{key}: already received"));
        }
        let (outcome, _) = self
            .open_one(
                valid,
                Some(request),
                digest,
                Some(ThreadStart::Command(&source)),
                None,
            )
            .await?;
        let (rec, _) = self.load(&key).await?;
        let thread = rec
            .discord_thread()
            .ok_or("The new work thread is unconfirmed.")?;
        Ok(format!("<#{thread}> {outcome}"))
    }
}
