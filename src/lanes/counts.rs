//! Open work sessions for unified status, quota scheduling, voice and the live panel.

use super::record::Record;
use super::{Lanes, ThreadStatus};
use crate::host::{Control, Runtime};
use std::fmt::Write as _;

/// The lanes as the ops panel counts them, by the status their threads show ([`ThreadStatus`]).
#[derive(Debug, Default)]
pub(crate) struct OpsCounts {
    /// Open lanes in progress.
    pub(crate) running: usize,
    /// The other open lanes: they need the owner.
    pub(crate) waiting: usize,
    /// The model of each live lane session (`provider/id`, or the requested selector until OMP
    /// names one).
    pub(crate) models: Vec<String>,
    /// Per worker: its open lanes, and how many of them are lost and wait for it to come back.
    pub(crate) workers: std::collections::HashMap<String, (usize, usize)>,
    pub(crate) work: Vec<crate::jobs::ops::work::Line>,
    pub(crate) work_error: Option<String>,
}

impl<R: Runtime> Lanes<R> {
    /// Lanes for the ops panel.
    pub(crate) async fn ops_counts(&self) -> OpsCounts {
        let rows = match self.env.store.read(|r| r.lanes(true)).await {
            Ok(rows) => rows,
            Err(error) => {
                return OpsCounts {
                    work_error: Some(error.to_string()),
                    ..OpsCounts::default()
                };
            }
        };
        let mut counts = OpsCounts::default();
        for row in rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                counts.work_error =
                    Some(format!("work session {} has an unreadable record", row.key));
                continue;
            };
            let status = ThreadStatus::of(rec.state);
            let snapshot = self.session(&rec.key).map(|session| session.snapshot());
            let progress = snapshot
                .as_deref()
                .filter(|s| s.session_id.is_some() && s.session_id == rec.session_id)
                .and_then(|s| s.progress.as_ref());
            counts.work.push(crate::jobs::ops::work::Line {
                key: rec.key,
                run: rec.run_id,
                title: rec.title,
                status,
                todo_counts: progress
                    .and_then(|p| p.todos.as_ref())
                    .map(|todos| (todos.done, todos.total)),
                context_percent: progress.and_then(|p| p.context_percent),
            });
            if status == ThreadStatus::Working {
                counts.running += 1;
            } else {
                counts.waiting += 1;
            }
            if let Some(worker) = rec.worker {
                let on = counts.workers.entry(worker).or_default();
                on.0 += 1;
                on.1 += usize::from(rec.lost.is_some());
            }
        }
        match self.bot_lines().await {
            Ok(lines) => {
                for line in lines {
                    if line.status == ThreadStatus::Working {
                        counts.running += 1;
                    } else {
                        counts.waiting += 1;
                    }
                    counts.work.push(line);
                }
            }
            Err(error) => counts.work_error = Some(error),
        }
        counts.models = self
            .live_map()
            .values()
            .filter(|s| s.alive())
            .map(|s| {
                let snap = s.snapshot();
                snap.model
                    .clone()
                    .unwrap_or_else(|| snap.requested_model.clone())
            })
            .collect();
        counts
    }

    async fn bot_lines(&self) -> Result<Vec<crate::jobs::ops::work::Line>, String> {
        match self.bots() {
            Some(bots) => bots.lines().await,
            None => Ok(Vec::new()),
        }
    }

    /// Voice's lane status read (VOICE req. 69): every open lane with its live state and since
    /// when, then the sessions that are not lanes (`others`).
    pub(crate) async fn status_lines(&self, others: &[String]) -> Result<String, String> {
        let rows = self
            .env
            .store
            .read(|r| r.lanes(true))
            .await
            .map_err(|e| e.to_string())?;
        let mut text = String::new();
        for row in &rows {
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                let _ = writeln!(text, "{}: record damaged", row.key);
                continue;
            };
            let line = match self.session(&rec.key).map(|s| s.snapshot()) {
                Some(s) => format!(
                    "{}: {}, agent {} since {}{}",
                    rec.key,
                    rec.status(self.cfg().hub.language),
                    format!("{:?}", s.status).to_lowercase(),
                    crate::jobs::instant_text(s.updated_ms),
                    if s.dialogs.is_empty() {
                        ""
                    } else {
                        ", approval pending"
                    }
                ),
                None => format!(
                    "{}: {}, no live agent, opened {}",
                    rec.key,
                    rec.status(self.cfg().hub.language),
                    crate::jobs::instant_text(rec.opened_ms)
                ),
            };
            let _ = writeln!(text, "{line}");
        }
        let bots = self.bot_lines().await?;
        for line in &bots {
            let status = line.status.word(self.cfg().hub.language);
            let _ = writeln!(text, "{}: {status}, bot {}", line.key, line.title);
        }
        if rows.is_empty() && bots.is_empty() {
            text.push_str("no open work sessions\n");
        }
        for other in others {
            let _ = writeln!(text, "{other}");
        }
        Ok(text.trim_end().to_string())
    }

    /// Voice's report read (VOICE req. 69): the newest current-run report of up to `count` open
    /// lanes, newest first, each cut to `each` characters.
    pub(crate) async fn newest_reports(&self, count: usize, each: usize) -> Result<String, String> {
        let newest = self
            .env
            .store
            .read(crate::store::Reads::newest_open_reports)
            .await
            .map_err(|e| e.to_string())?;
        let lines: Vec<String> = newest
            .iter()
            .take(count)
            .map(|r| {
                format!(
                    "{} ({}, {}): {}",
                    r.key,
                    r.kind,
                    crate::jobs::instant_text(r.at_ms),
                    super::evidence::cut(&super::evidence::display(&r.text), each)
                )
            })
            .collect();
        Ok(if lines.is_empty() {
            "no reports yet".into()
        } else {
            lines.join("\n")
        })
    }
}
