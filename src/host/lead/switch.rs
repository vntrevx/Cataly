//! An OMP transcript and an Antigravity conversation cannot resume one another.
//! Open the destination without input; only a verified binding can replace the lead.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{
    Control, HostWrite, Lead, LeadStart, LeadWrite, Runtime, RuntimeKind, Snapshot, Target,
    ownership,
};
use crate::config::{self, file};
use crate::host::{StartSpec, Started, StopRecord, agy, model, random_hex};
use crate::jobs::Jobs;
use crate::store::Store;
use crate::store::host::anchor::{SWITCH_UNDO, Switch};
use crate::store::relay::SwitchRoute;

struct ModelChange {
    before: file::Snapshot,
    edited: String,
    undo: file::ModelUndo,
}

async fn journal(store: &Store, value: String) -> Result<(), String> {
    store
        .lead(LeadWrite::Meta {
            key: SWITCH_UNDO.into(),
            value,
        })
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The binding transaction removes the undo record. If it remains, the old
/// conversation still owns the lead. Never roll back a later edit by the owner.
pub(crate) async fn recover_config(
    store: &Store,
    path: &Path,
    mut config: config::Config,
) -> Result<config::Config, String> {
    let pending = store
        .read(|r| r.meta(SWITCH_UNDO))
        .await
        .map_err(|e| e.to_string())?;
    let Some(value) = pending.filter(|s| !s.is_empty()) else {
        return Ok(config);
    };
    let undo: file::ModelUndo = serde_json::from_str(&value).map_err(|e| e.to_string())?;
    if config.source_digest.as_deref() == Some(undo.published()) {
        let restored = file::edit(path, "", |current| undo.restore(current.to_owned()))?;
        config = config::parse(&restored).map_err(|e| config::describe(&e))?;
    }
    journal(store, String::new()).await?;
    Ok(config)
}

async fn retire(session: &impl Control) -> Result<StopRecord, String> {
    let stop = session.retire().await?;
    if !stop.cleanup.confirmed() {
        return Err("lead process exit could not be confirmed".into());
    }
    Ok(stop)
}

impl Snapshot {
    pub(crate) fn changes_engine(&self, selector: &str) -> bool {
        agy::is_model(&self.requested_model) != agy::is_model(selector)
    }
}

impl<R: Runtime> Lead<R> {
    /// A hub can exit between committing the new binding and reaping its predecessor.
    /// An owner start and an automatic restart must finish the same retirement.
    pub(super) async fn finish_retirement(&self) -> Result<(), String> {
        let handles = self
            .env
            .store
            .read(crate::store::Reads::retiring_leads)
            .await
            .map_err(|e| e.to_string())?;
        for handle in handles {
            if !ownership::reconcile(&self.env.state_dir, &handle)
                .await?
                .confirmed()
            {
                return Err(format!("previous lead {handle} has not confirmed exit"));
            }
            self.mark_rolled_over(&handle).await?;
        }
        Ok(())
    }

    pub(crate) async fn switch_engine(
        self: &Arc<Self>,
        jobs: &Jobs,
        source: &Snapshot,
        selector: &str,
        note: Option<&str>,
        follow_up: Option<&str>,
        route: Option<SwitchRoute>,
    ) -> Result<String, String> {
        model::validate_selector(selector)?;
        let _start = self.starting.lock().await;
        self.startup_cancel.send_replace(false);
        let old = self.live()?;
        let idle = old.snapshot();
        if idle.view != source.view || idle.model != source.model || !idle.changes_engine(selector)
        {
            return Err("the lead changed before the engine switch".into());
        }
        if !idle.idle_for_memory() || self.shutting_down.load(Ordering::Acquire) {
            return Err("the lead is not idle for a handoff".into());
        }
        if idle.quota_blocked.is_some() || self.kept_quota().await?.is_some() {
            return Err("the lead is waiting for its quota to reset".into());
        }

        // This is a replacement, not another admitted session. Keep delivering to the old
        // lead during startup; if another turn begins, it retains the conversation.
        let (runtime, spec, settings) =
            self.replacement(&idle, selector, &jobs.ctx().config_file)?;
        let row = Self::starting_row(&spec, runtime.kind());
        let (next, started) =
            Box::pin(runtime.start_supervised(spec, self.startup_cancel.subscribe()))
                .await
                .map_err(|e| e.to_string())?;

        let result = async {
            let _flush = self.flushing.lock().await;
            let _edit = jobs
                .ctx()
                .config_edit
                .try_lock()
                .map_err(|_| "a configuration change is in progress")?;
            let current = old.snapshot();
            if current.view != idle.view
                || current.model != idle.model
                || current.turn_ended_ms != idle.turn_ended_ms
                || !current.idle_for_memory()
                || self.mailbox.unconfirmed().await
            {
                return Err(
                    "the lead received work during the switch; it is still in charge".into(),
                );
            }
            self.verify_replacement(&current, &started, next.as_ref())
                .await?;
            let handoff = self.engine_handoff(&current, note, follow_up).await?;
            let events = next.binding_events().map_err(|e| e.to_string())?;
            let handle = row.handle.clone();
            let change = Switch {
                previous: idle.handle.clone(),
                candidate: row,
                update: Self::binding(handle.clone(), &started, LeadStart::Asked)?,
                handoff,
                route,
            };
            if *self.startup_cancel.borrow() || self.shutting_down.load(Ordering::Acquire) {
                return Err("lead switch cancelled".into());
            }
            self.save_switch(jobs, settings, change).await?;
            // No new input or model changes can cross this point. The replacement
            // becomes usable only when the previous process has actually exited.
            self.closing.store(true, Ordering::Release);
            let stop = match retire(old.as_ref()).await {
                Ok(record) => record,
                Err(error) => {
                    *self
                        .current
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                    self.defer_resume(
                        (started.session_id.clone(), started.file.clone().into()),
                        &error,
                    );
                    return Err(error);
                }
            };
            self.record_stop(idle.handle.clone(), &stop).await;
            self.install(handle, &next, &started, LeadStart::Asked, events);
            self.wake.notify_one();
            Ok(())
        }
        .await;

        if let Err(error) = result {
            if let Err(reason) = retire(next.as_ref()).await {
                return Err(format!("{error}; candidate cleanup: {reason}"));
            }
            return Err(error);
        }
        Ok(selector.to_owned())
    }

    /// Do not abandon a resumable conversation for an in-memory-only replacement.
    async fn verify_replacement(
        &self,
        current: &Snapshot,
        started: &Started,
        next: &R::Session,
    ) -> Result<(), String> {
        if let Some(error) = started.held.clone().or_else(|| next.model_check()) {
            return Err(error);
        }
        let ready = next.snapshot();
        if !ready.idle_for_memory() || ready.fallback.is_some() || ready.model.is_none() {
            return Err("the requested lead did not become ready on its model".into());
        }
        super::transcript::verify_exact(
            started.file.clone().into(),
            super::lead_transcripts(&self.env.state_dir)?,
            started.session_id.clone(),
            super::Folder::Recorded(current.cwd.clone().into()),
        )
        .await
        .map(|_| ())
        .map_err(|e| format!("the new lead could not save its conversation: {e}"))
    }

    fn replacement(
        &self,
        source: &Snapshot,
        selector: &str,
        path: &Path,
    ) -> Result<(R, StartSpec, ModelChange), String> {
        let before = file::snapshot(path)?;
        let loaded = self.env.config.borrow();
        if loaded.source_digest.as_ref() != Some(&before.digest()) {
            return Err("the config changed; reload before switching engines".into());
        }
        if loaded
            .lead
            .as_ref()
            .ok_or("no lead configured")?
            .session_id
            .is_some()
        {
            return Err("a pinned session_id cannot move to another engine".into());
        }
        let original = before.bytes.as_deref().ok_or("no lead configuration")?;
        let text = std::str::from_utf8(original).map_err(|e| e.to_string())?;
        let (edited, undo) = file::ModelUndo::prepare(text, selector)?;
        let config = config::parse(&edited).map_err(|e| config::describe(&e))?;
        let settings = config.lead.as_ref().ok_or("no lead configured")?;
        if source.runtime != RuntimeKind::Headless.name()
            || config.sessions.runtime != RuntimeKind::Headless
        {
            return Err("an Antigravity handoff needs a local headless lead".into());
        }
        let exe = self.executable(&config)?;
        if !agy::is_model(selector) {
            self.overlay(&config)?;
        }
        let runtime = (self.env.make)(&config, &exe, RuntimeKind::Headless);
        let spec = super::lead_spec(
            random_hex(8),
            settings,
            source.cwd.clone().into(),
            Target::Fresh(super::lead_transcripts(&self.env.state_dir)?),
            None,
            None,
        );
        Ok((
            runtime,
            spec,
            ModelChange {
                before,
                edited,
                undo,
            },
        ))
    }

    /// Hold the edit lock through readback and binding. Only undo our own file change.
    async fn save_switch(
        &self,
        jobs: &Jobs,
        settings: ModelChange,
        change: Switch,
    ) -> Result<(), String> {
        let path = &jobs.ctx().config_file;
        let ModelChange {
            before,
            edited,
            undo,
        } = settings;
        let store = &self.env.store;
        journal(
            store,
            serde_json::to_string(&undo).map_err(|e| e.to_string())?,
        )
        .await?;
        let result = async {
            file::publish(path, &before, edited.as_bytes())?;
            jobs.reload().await?;
            if self.env.config.borrow().source_digest.as_deref() != Some(undo.published()) {
                return Err("the lead configuration changed during the switch".into());
            }
            store
                .host(HostWrite::SwitchLead(Box::new(change)))
                .await
                .map_err(|e| e.to_string())?;
            Ok(())
        }
        .await;
        if result.is_err() {
            let saved = file::snapshot(path)?;
            if saved.bytes.as_deref() == Some(edited.as_bytes()) {
                file::publish(
                    path,
                    &saved,
                    before.bytes.as_deref().ok_or("missing original config")?,
                )?;
                jobs.reload().await?;
            }
            journal(store, String::new()).await?;
        }
        result
    }
}
