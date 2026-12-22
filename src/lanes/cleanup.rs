//! Failed-start ownership: retain established runs and roll back only unused fresh allocations.

use super::Lanes;
use super::record::{Intent, Record, State};
use super::replies::Reply;
use super::startup::Ownership;
use super::supervisor;
use crate::host::startup::Cleanup;
use crate::host::{Runtime, StartError};
use crate::store::lanes::{LaneDone, LaneWrite, Revision};

impl<R: Runtime> Lanes<R> {
    /// A failed attempt cannot revoke an established run's identity or resources.
    pub(super) async fn start_failed(
        &self,
        mut rec: Record,
        mut rev: Revision,
        ownership: &Ownership,
        failure: StartError,
        reply: &mut Reply,
    ) -> String {
        if self
            .session(&rec.key)
            .is_none_or(|s| !crate::host::Control::alive(&*s))
        {
            self.drop_session(&rec.key);
        }
        let why = failure.to_string();
        let cleanup = supervisor::cleanup(&failure);
        if self
            .starts
            .stopping
            .load(std::sync::atomic::Ordering::Acquire)
            && !matches!(ownership, Ownership::FreshAttempt)
        {
            if let Err(error) = self
                .save(
                    &rec,
                    Some(rev),
                    Some("startup interrupted by hub shutdown; recovery retained".into()),
                )
                .await
            {
                crate::log::warn(
                    "lane shutdown recovery not saved",
                    &[("lane", &rec.key), ("error", &error)],
                );
            }
            return "interrupted by hub shutdown; recovery and work retained".into();
        }
        if matches!(ownership, Ownership::AfterExit(_)) && self.starts.cancelling(&rec.key) {
            // The waiting lifecycle action owns the outcome and the next owner notice.
            rec.lost = Some(why.clone());
            let _ = self.save(&rec, Some(rev), Some(why)).await;
            return "interrupted by a lane action".into();
        }
        match ownership {
            Ownership::ResumeExisting((id, file)) | Ownership::AfterExit((id, file)) => {
                rec.session_id = Some(id.clone());
                rec.session_file = Some(file.display().to_string());
                let target = format!("lane:{}", rec.key);
                if let Err(error) = self
                    .hold_episode(
                        &crate::host::startup::Recovery {
                            store: &self.env.store,
                            target: &target,
                        },
                        &why,
                    )
                    .await
                {
                    rec.receipt
                        .push(format!("recovery hold not recorded: {error}"));
                }
            }
            Ownership::FreshAttempt => {
                rec.startup_cleanup = Some(cleanup);
                // A bound attempt may already have background writers. It is not unused.
                if rec.empty_workspace.is_none() && rec.session_id.is_none() && cleanup.confirmed()
                {
                    rec.intent = Some(Intent {
                        outcome: "fresh-rollback".into(),
                        note: why.clone(),
                        condition: None,
                        checks: Vec::new(),
                        step: "rollback".into(),
                        receipt: Vec::new(),
                        lesson: None,
                        quiescence: cleanup,
                    });
                    match self
                        .save(&rec, Some(rev), Some(format!("fresh rollback: {why}")))
                        .await
                    {
                        Ok(saved) => {
                            rev = saved;
                            #[cfg(debug_assertions)]
                            crate::sys::fault::point("lane_after_fresh_rollback_intent");
                            if self.rollback_allocation(&mut rec, rev).await {
                                return format!("failed: {why}; unused allocation rolled back");
                            }
                        }
                        Err(error) => rec
                            .receipt
                            .push(format!("rollback authority not saved: {error}")),
                    }
                    rec.intent = None;
                }
            }
        }
        self.hold_start(
            rec,
            rev,
            &why,
            cleanup,
            cleanup.confirmed().then_some(reply),
        )
        .await
    }

    /// A hub that stopped between the fresh-rollback intent and its end runs the rollback again
    /// on the recorded authority, or holds the start as the failed start would have. The intent's
    /// outcome is never saved as a close outcome.
    pub(super) async fn resume_rollback(
        &self,
        mut rec: Record,
        rev: Revision,
        why: &str,
        cleanup: Cleanup,
    ) -> String {
        if self.rollback_allocation(&mut rec, rev).await {
            return format!("{why}; unused allocation rolled back");
        }
        rec.intent = None;
        self.hold_start(rec, rev, why, cleanup, None).await
    }

    async fn hold_start(
        &self,
        mut rec: Record,
        rev: Revision,
        why: &str,
        cleanup: Cleanup,
        reply: Option<&mut Reply>,
    ) -> String {
        hold_failed(&mut rec, why);
        rec.receipt.push(format!("startup cleanup: {cleanup:?}"));
        let next = if rec.retryable_empty_open() {
            "retry the original open (work.start if queued); retry requires proof OMP never spawned"
        } else {
            "reopen the work session"
        };
        let detail =
            format!("{why}; conversation and work retained; correct the cause then {next}");
        self.announce_hold_result(&rec, rev, &detail, reply).await;
        format!("failed: {detail}")
    }

    /// The fresh rollback deletes its record only when every owned worktree was removed.
    async fn rollback_allocation(&self, rec: &mut Record, rev: Revision) -> bool {
        let mut removed = true;
        for path in &rec.worktrees {
            match self.remove_worktree(rec, path).await {
                Ok(()) => rec.receipt.push(format!("worktree {path} removed")),
                Err(detail) => {
                    removed = false;
                    rec.receipt.push(format!("worktree {path} kept: {detail}"));
                }
            }
        }
        if removed {
            match self
                .env
                .store
                .lanes(LaneWrite::Delete {
                    key: rec.key.clone(),
                    expect: rev,
                })
                .await
            {
                Ok(LaneDone::Done) => return true,
                Ok(answer) => rec.receipt.push(format!("record retained: {answer:?}")),
                Err(error) => rec.receipt.push(format!("record retained: {error}")),
            }
        }
        false
    }

    pub(super) async fn announce_hold(&self, rec: &Record, rev: Revision, detail: &str) {
        self.announce_hold_result(rec, rev, detail, None).await;
    }

    pub(super) async fn announce_hold_result(
        &self,
        rec: &Record,
        rev: Revision,
        detail: &str,
        reply: Option<&mut Reply>,
    ) {
        if let Err(error) = self.save(rec, Some(rev), Some(detail.to_string())).await {
            self.alert(
                &rec.key,
                "failed start record not saved",
                &format!("{detail}; {error}"),
                true,
            )
            .await;
        } else if let Some(reply) = reply {
            self.alert_reopen_held(&rec.key, detail, reply).await;
        } else {
            self.alert(&rec.key, "start held", detail, true).await;
        }
    }
}

pub(super) fn hold_failed(rec: &mut Record, why: &str) {
    if rec.state != State::Held {
        rec.prev = Some(rec.state);
        rec.held_by = Some("hub".into());
    }
    rec.state = State::Held;
    rec.hold_reason.get_or_insert_with(|| why.to_string());
    rec.lost = Some(why.to_string());
    rec.start_note = Some("start failed; work retained".into());
}
