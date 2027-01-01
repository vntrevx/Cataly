//! Accept the reopen before interrupting a writer. Commit the new run only after binding.

use super::{Lanes, Pending, Step};
use crate::host::Runtime;
use crate::hub::owner::{self, Word};
use crate::lanes::record::{Record, State, Watch};
use crate::store::lanes::{LaneWrite, Revision};
use crate::sys::now_ms;

impl<R: Runtime> Lanes<R> {
    pub(super) async fn accept_reopen(
        &self,
        rec: &mut Record,
        rev: Revision,
        session_id: &str,
        note: Option<&str>,
        word: Option<&Word>,
    ) -> Result<Revision, String> {
        let owner = if let Some(word) = word {
            let op = format!("lane.reopen:{}", rec.key);
            owner::preflight(&self.env.store, word, &op).await?;
            Some(word.admission(&op))
        } else {
            None
        };
        // A retry keeps the note and run it owns. The clock must move with
        // the record or a refused save would orphan the previous recovery.
        let started_ms = now_ms();
        if let Some(pending) = &mut rec.pending_reopen {
            pending.episode_ms = started_ms;
            pending.owner |= owner.is_some();
        } else {
            rec.pending_reopen = Some(Pending {
                episode_ms: started_ms,
                note: note.map(str::to_string),
                step: Step::Starting {
                    run_id: crate::host::random_hex(8),
                },
                owner: owner.is_some(),
            });
        }
        // An explicit reopen of a retired conversation is a manual lane, not an orphan.
        if rec.desk_draft.is_some() {
            rec.desk_draft = self.assigned(&rec.key).then_some(false);
        }
        rec.intent = None;
        rec.prev = Some(State::Running);
        rec.state = State::Held;
        rec.held_by = Some("reopen".into());
        rec.hold_reason = None;
        rec.start_note = None;
        let save = Self::record_save(
            rec,
            Some(rev),
            Some("reopen accepted; intent recorded before startup".into()),
            owner,
        )?;
        self.commit_record(
            rec,
            LaneWrite::BeginReopen {
                save: Box::new(save),
                session_id: session_id.into(),
                started_ms,
            },
        )
        .await
    }

    pub(super) async fn commit_reopen(
        &self,
        rec: &mut Record,
        rev: Revision,
    ) -> Result<Revision, String> {
        let pending = rec
            .pending_reopen
            .as_mut()
            .ok_or("no pending reopen intent")?;
        let Step::Starting { run_id } = std::mem::replace(&mut pending.step, Step::RunCommitted)
        else {
            return Err("the reopened run is already committed".into());
        };
        new_run(rec, now_ms(), run_id);
        self.save(
            rec,
            Some(rev),
            Some(format!("reopened with run {}", rec.run_id)),
        )
        .await
    }
}

fn new_run(rec: &mut Record, now: i64, run_id: String) {
    rec.opened_ms = now;
    rec.closed_ms = None;
    rec.run_id = run_id;
    rec.model_request = None;
    rec.claim = None;
    rec.objection.clear();
    rec.receipt.clear();
    rec.intent = None;
    rec.outcome = None;
    rec.lost = None;
    rec.doubt = None;
    rec.spend = None;
    rec.start_note = None;
    rec.prev = Some(State::Running);
    rec.state = State::Held;
    rec.held_by = Some("reopen".into());
    rec.watch = Watch::default();
}
