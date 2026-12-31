//! The lane's operational status, including unresolved delivery outcomes.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::record::Record;
use super::{Lanes, State, ThreadStatus, evidence, revision_text};
use crate::config::Language;
use crate::host::{Control, Runtime, Snapshot};
use crate::hub::dispatch::waits::At;
use crate::jobs::ops::work;
use crate::proto::Wait;
use crate::store::host::{InboxStatus, episode::Episode};
use crate::store::lanes::{LaneRow, LatestReport};
use crate::store::{Reads, StoreError};

struct Stored {
    inbox: InboxStatus,
    since: Option<i64>,
    episode: Option<Episode>,
    report: rusqlite::Result<Option<LatestReport>>,
}

type Batch = HashMap<String, Result<Stored, StoreError>>;

impl Stored {
    fn clocks(r: &Reads, key: &str, held: bool) -> rusqlite::Result<Self> {
        Ok(Self {
            since: if held { r.held_since(key)? } else { None },
            inbox: r.inbox_status(key)?,
            episode: None,
            report: Ok(None),
        })
    }
}

/// Read list facts on one snapshot. A malformed report or recovery row must
/// only fail its own lane: use the individual reads if a batch cannot decode.
fn listing(r: &Reads, open_only: bool) -> rusqlite::Result<(Vec<LaneRow>, Batch)> {
    let snapshot = r.0.unchecked_transaction()?;
    let rows = r.lanes(open_only)?;
    let mut batch = Batch::new();
    if rows.len() > 1
        && let Ok(reports) = r.newest_reports(open_only)
        && let Ok(episodes) = r.startup_episodes()
    {
        batch.reserve(rows.len());
        for row in &rows {
            let clocks = Stored::clocks(r, &row.key, row.state == State::Held.name());
            batch.insert(row.key.clone(), clocks.map_err(StoreError::from));
        }
        for report in reports {
            if let Some(Ok(stored)) = batch.get_mut(&report.key) {
                stored.report = Ok(Some(report));
            }
        }
        for episode in episodes {
            if let Some(key) = episode.target.strip_prefix("lane:")
                && let Some(Ok(stored)) = batch.get_mut(key)
            {
                stored.episode = Some(episode);
            }
        }
    }
    snapshot.commit()?;
    Ok((rows, batch))
}

struct Details {
    report: Result<Option<Value>, String>,
    delivery: Option<String>,
    waits: Vec<Wait>,
    recovering: bool,
}

impl Details {
    fn display(&self, rec: &Record, language: Language) -> (ThreadStatus, String) {
        if !self.recovering {
            return (ThreadStatus::of(rec.state), rec.status(language));
        }
        let text = match language {
            Language::Korean => "같은 세션에서 자동 복구 중",
            Language::English => "Recovering the same session automatically",
        };
        (ThreadStatus::Working, text.into())
    }
}

impl<R: Runtime> Lanes<R> {
    /// Asks the live session for its current OMP roster.
    pub(super) async fn subagents(&self, key: &str) -> Result<Value, String> {
        let session = self
            .session(key)
            .ok_or_else(|| format!("no live session for work session '{key}'"))?;
        let roster = session.subagents().await?;
        serde_json::to_value(roster).map_err(|e| e.to_string())
    }

    /// Stored and live status together, for an open list, all lanes, or an exact key.
    pub(crate) async fn status(&self, key: Option<&str>, all: bool) -> Result<Value, String> {
        let (rows, mut batch) = match key {
            Some(k) => (self.row(k).await?.into_iter().collect(), Batch::new()),
            None => self
                .env
                .store
                .read(move |r| listing(r, !all))
                .await
                .map_err(|e| e.to_string())?,
        };
        let language = self.cfg().hub.language;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                out.push(json!({ "key": row.key, "state": "damaged" }));
                continue;
            };
            let session = self.session(&rec.key);
            let snap = session.as_ref().map(|s| s.snapshot());
            let details = self
                .details(&rec, snap.as_deref(), batch.remove(&rec.key))
                .await;
            let (tag, status) = details.display(&rec, language);
            let agent = match &snap {
                Some(s) => format!("{:?}", s.status).to_lowercase(),
                None if details.recovering => "recovering".into(),
                None => "gone".into(),
            };
            let goal = match snap.as_ref().and_then(|s| s.goal.as_ref()) {
                Some(g) => format!("{:?}", g.status).to_lowercase(),
                None => "unknown".into(),
            };
            let dialogs = dialog_summaries(snap.as_deref());
            let (next, queue_error) = self.next_step(&rec, details.recovering).await;
            let mut entry = json!({
                "key": rec.key,
                "title": rec.title,
                "summary": work::summary(&rec.title, tag, language),
                "origin": rec.origin,
                "thread": rec.thread,
                "worker": rec.worker,
                "cwd": rec.cwd,
                "worktrees": rec.worktrees,
                "state": rec.state.name(),
                "status": status,
                "recovering": details.recovering,
                "outcome": rec.outcome,
                "opened_ms": rec.opened_ms,
                "closed_ms": rec.closed_ms,
                "revision": revision_text((row.opened_ms, row.revision)),
                "run_id": rec.run_id,
                "session_id": rec.session_id,
                "session_file": rec.session_file,
                "pid": rec.pid,
                "held_by": rec.held_by,
                "reason": rec.hold_reason.as_ref().or(rec.intent.as_ref().map(|i| &i.note)),
                "resume_condition": rec.intent.as_ref().and_then(|i| i.condition.as_ref()),
                "continue_with": next,
                "lost": rec.lost,
                "claim": rec.claim,
                "objection": rec.objection,
                "receipt": rec.receipt,
                "doubt": rec.doubt,
                "live": snap.is_some(),
                "agent": agent,
                "model_check": self.model_finding(&rec.key),
                "goal": goal,
                "progress": snap.as_ref().and_then(|s| s.progress.as_ref()),
                "approvals": dialogs.len(),
                "dialogs": dialogs,
                "last_report": details.report.as_ref().ok(),
                "delivery_doubt": details.delivery,
                "waits": details.waits,
            });
            mark_model(&mut entry, &rec, snap.as_deref());
            mark_empty(&mut entry, &rec, queue_error);
            if key.is_some() {
                if let Some(submission) = rec.submission_status()
                    && let Some(object) = entry.as_object_mut()
                {
                    object.insert("submission".into(), submission);
                }
                mark_workflows(&mut entry, &rec, session.as_deref()).await;
            }
            if let (Err(error), Some(object)) = (details.report, entry.as_object_mut()) {
                object.insert("report_error".into(), json!(error));
            }
            out.push(entry);
        }
        Ok(Value::Array(self.and_bots(out, key, all).await?))
    }

    /// The bots' tasks after the sessions; an exact key is one or the other.
    async fn and_bots(
        &self,
        mut rows: Vec<Value>,
        key: Option<&str>,
        all: bool,
    ) -> Result<Vec<Value>, String> {
        if let Some(bots) = self.bots()
            && (key.is_none() || rows.is_empty())
        {
            rows.extend(bots.status(key, all).await?);
        }
        Ok(rows)
    }

    /// A failed read must not make an empty inbox look confirmed or hide a live turn.
    async fn details(
        &self,
        rec: &Record,
        snap: Option<&Snapshot>,
        stored: Option<Result<Stored, StoreError>>,
    ) -> Details {
        let held = rec.state == State::Held;
        // A pending reopen retains its old state and run until the exact
        // conversation binds. A historical episode never overrides a stop or close.
        let unbound = snap.is_none()
            && rec.open()
            && rec.intent.is_none()
            && rec.session_id.is_some()
            && (!held || rec.pending_reopen.is_some());
        let result = if let Some(stored) = stored {
            stored
        } else {
            let (k, run) = (rec.key.clone(), rec.run_id.clone());
            self.env
                .store
                .read(move |r| {
                    let mut stored = Stored::clocks(r, &k, held)?;
                    if unbound {
                        stored.episode = r.startup_episode(&format!("lane:{k}"))?;
                    }
                    stored.report = r
                        .reports(&k, Some(&run), 1)
                        .map(|mut rows| rows.pop().map(LatestReport::from));
                    Ok(stored)
                })
                .await
        };
        let delivery = super::preservation::delivery_note(
            rec,
            result
                .as_ref()
                .map(|s| i64::try_from(s.inbox.in_doubt).unwrap_or(i64::MAX)),
        );
        let (inbox, since, report, episode) = match result {
            Ok(s) => (
                Some(s.inbox),
                s.since,
                s.report.map_err(|e| e.to_string()),
                s.episode,
            ),
            Err(e) => (None, None, Err(e.to_string()), None),
        };
        let active = episode.filter(|e| {
            unbound
                && e.state == "active"
                && rec.session_id.as_ref() == Some(&e.session_id)
                && rec
                    .pending_reopen
                    .as_ref()
                    .is_none_or(|p| p.episode_ms == e.started_ms)
        });
        let recovering =
            active.is_some() || (unbound && self.starts.scheduled(&rec.key, &rec.run_id));
        let at = At(crate::sys::now_ms());
        let mut waits = at.session(snap, inbox.as_ref());
        if recovering {
            waits.push(at.wait("startup", "recovering", active.map(|e| e.started_ms)));
        } else if held {
            waits.push(at.wait("blocked", "work_held", since));
        } else if rec.lost.is_some() && rec.open() {
            waits.push(at.wait("blocked", "session_lost", None));
        }
        if let Some(idle) = rec
            .watch
            .goal_idle
            .filter(|_| rec.open() && snap.is_some_and(Snapshot::settled_idle))
        {
            waits.push(at.wait("goal", "idle", Some(idle.since)));
        }
        let report = report.map(|report| {
            report.filter(|r| r.run_id == rec.run_id).map(|r| {
                json!({
                    "at_ms": r.at_ms,
                    "text": evidence::cut(&evidence::display(&r.text), 120),
                })
            })
        });
        Details {
            report,
            delivery,
            waits,
            recovering,
        }
    }

    /// How the owner continues a work session, and why its queued retry is unreadable if it is.
    /// An empty workspace whose open failed before OMP spawned retries that open (or its queued
    /// start); one held with a recorded close finishes the close.
    async fn next_step(
        &self,
        rec: &Record,
        recovering: bool,
    ) -> (Option<&'static str>, Option<String>) {
        if recovering {
            return (None, None);
        }
        if rec.state == State::Held && rec.empty_workspace.is_some() {
            if rec.intent.is_some() {
                return (Some("close"), None);
            }
            if rec.retryable_empty_open() {
                return match self.empty_retry_action(&rec.key).await {
                    Ok(action) => (Some(action), None),
                    Err(error) => (None, Some(error)),
                };
            }
        }
        if rec.state == State::Running && rec.lost.is_some() && rec.intent.is_none() {
            return (Some("reopen"), None);
        }
        (continue_with(rec.state), None)
    }

    /// One pending dialog, kept separate from list rows so large prompts cannot fill the list.
    pub(crate) fn dialog(&self, key: &str, id: &str) -> Result<String, String> {
        let session = self
            .session(key)
            .ok_or_else(|| format!("no live session for work session '{key}'"))?;
        let snapshot = session.snapshot();
        let dialog = snapshot
            .dialogs
            .iter()
            .find(|dialog| dialog.id == id)
            .ok_or_else(|| format!("no such pending dialog '{id}'"))?;
        serde_json::to_string(dialog).map_err(|e| e.to_string())
    }
}

fn dialog_summaries(snap: Option<&Snapshot>) -> Vec<Value> {
    snap.into_iter()
        .flat_map(|s| &s.dialogs)
        .map(|dialog| {
            json!({
                "id": dialog.id,
                "kind": dialog.kind,
                "title": dialog.title.as_deref().map(|title| evidence::cut(title, 120)),
            })
        })
        .collect()
}

async fn mark_workflows<S: Control>(entry: &mut Value, rec: &Record, session: Option<&S>) {
    if rec.open()
        && rec.state != State::Held
        && rec.intent.is_none()
        && let Some(session) = session
        && let Some(object) = entry.as_object_mut()
    {
        let workflows = session.workflows().await;
        if !workflows.is_empty() {
            object.insert("workflows".into(), json!(workflows));
        }
    }
}

/// The restart pin, OMP's readback and a queued request can all differ.
pub(super) fn mark_model(entry: &mut Value, rec: &Record, snap: Option<&Snapshot>) {
    let Some(object) = entry.as_object_mut() else {
        return;
    };
    let pending = rec.model_request.as_ref();
    object.insert("model".into(), json!(rec.model));
    object.insert("thinking".into(), json!(rec.thinking));
    object.insert(
        "live_model".into(),
        Value::from(snap.and_then(Snapshot::routed_model)),
    );
    object.insert(
        "live_thinking".into(),
        json!(snap.and_then(|s| s.thinking.as_ref())),
    );
    if let Some(armed) = &rec.watch.on_failure {
        object.insert("model_on_failure".into(), json!(armed.change.selector));
        if let Some(check) = &armed.check {
            object.insert("failure_check".into(), json!(check));
        }
    }
    object.insert("pending_model".into(), json!(pending.map(|q| &q.selector)));
    object.insert(
        "pending_immediate".into(),
        json!(pending.is_some_and(|q| q.immediate)),
    );
}

/// Marks an empty-workspace row and names an unreadable queued retry.
fn mark_empty(entry: &mut Value, rec: &Record, queue_error: Option<String>) {
    if rec.empty_workspace.is_some() {
        crate::params::WORKSPACE.set(entry, json!(super::record::WorkspaceMode::Empty));
    }
    if let (Some(error), Some(object)) = (queue_error, entry.as_object_mut()) {
        object.insert("queue_error".into(), json!(error));
    }
}

/// The usual next step, after record-specific close, retry and loss cases: a held or closed lane
/// is reopened (U09: stop and reopen replaced pause and resume); a healthy running one needs nothing.
fn continue_with(state: State) -> Option<&'static str> {
    matches!(state, State::Held | State::Closed).then_some("reopen")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_and_closed_lanes_continue_by_reopen_only() {
        assert_eq!(continue_with(State::Held), Some("reopen"));
        assert_eq!(continue_with(State::Closed), Some("reopen"));
        assert_eq!(continue_with(State::Running), None);
    }
}
