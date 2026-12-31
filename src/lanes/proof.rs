//! A submission is durable before proof runs. Only its current run can settle it, and the
//! Discord receipt belongs to the submission, not the next run of the same lane.

use serde::{Deserialize, Serialize};

use super::checks::Outcome;
use super::record::{Record, State};
use super::{Category, Lanes, evidence};
use crate::config::{Config, Language};
use crate::host::{Control, Runtime};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::sys::now_ms;

const OWNER_REVIEW: &str = "owner review";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ProofRender {
    Review,
    Waiting,
    Closing,
    /// A terminal display, not necessarily a passing proof.
    Result,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProofReceipt {
    pub(crate) channel: String,
    pub(crate) message: String,
    pub(crate) render: ProofRender,
    /// A policy change can require editing a card even when its buttons are unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) quiet: bool,
}

/// The submission's current display state, independent of the recorded Discord render.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProofStatus {
    Review,
    Finished,
    Closing,
    Progress,
    Superseded,
}

pub(crate) struct ProofCard {
    pub(crate) key: String,
    pub(crate) run: String,
    pub(crate) id: String,
    pub(crate) thread: Option<String>,
    pub(crate) body: String,
    pub(crate) quiet: bool,
    pub(crate) status: ProofStatus,
    pub(crate) created_at_ms: i64,
    pub(crate) attempt_room: Option<String>,
    pub(crate) receipt: Option<ProofReceipt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Queued,
    Checking,
    Owner,
    Ready,
    Return,
    Returned,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Submission {
    id: String,
    run: String,
    created_at_ms: i64,
    note: String,
    phase: Phase,
    results: Vec<Outcome>,
    attempt_room: Option<String>,
    receipt: Option<ProofReceipt>,
    /// Keep a submission made in Cataly's thread private even after a change of mode.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    quiet: bool,
    /// The first idle stretch after return. Continue consumes it silently; a failed proof
    /// consumes it when its notice is reserved. Later turns belong to the active-goal watch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rejected_idle: Option<super::record::GoalIdle>,
}

/// The checks' results for the lead, the work session and the close note: English marks.
pub(super) fn lines(results: &[Outcome]) -> Vec<String> {
    marked(results, Language::English, false)
}

/// The checks' results, each marked pass or fail in `language`; an owner item still to confirm is
/// named as such, without its signal (which only repeats it).
fn marked(results: &[Outcome], language: Language, quiet: bool) -> Vec<String> {
    results
        .iter()
        .map(|o| {
            let detail = || evidence::thread_text(&o.detail);
            let mark = match (language, o.pass, o.owner) {
                (Language::English, false, true) => {
                    return format!("owner confirmation: {}", detail());
                }
                (Language::Korean, false, true) => return format!("소유자 확인: {}", detail()),
                (Language::English, true, _) => "pass",
                (Language::English, false, false) => "fail",
                (Language::Korean, true, _) => "통과",
                (Language::Korean, false, false) => "실패",
            };
            let signal = evidence::thread_text(&o.signal);
            if quiet {
                format!("{mark} {signal}")
            } else {
                format!("{mark} {signal}: {}", detail())
            }
        })
        .collect()
}

/// What the owner still has to confirm.
pub(super) fn owner_items(results: &[Outcome]) -> String {
    results
        .iter()
        .filter(|o| o.owner && !o.pass)
        .map(|o| evidence::thread_text(&o.detail))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Where the current run's submission stands, for a close by the lead.
pub(super) enum Standing<'a> {
    /// No submission of this run is in proof: a close runs the checks.
    Open,
    /// The proof is still running, or returning the work.
    Proving,
    /// Every command check passed; its owner items wait for his confirmation.
    Owner(&'a [Outcome]),
    /// Proved and confirmed: these results stand.
    Ready(&'a [Outcome]),
}

impl Submission {
    fn new(run: String, note: &str, quiet: bool) -> Self {
        Self {
            id: crate::host::random_hex(16),
            run,
            created_at_ms: now_ms(),
            note: evidence::thread_text(note),
            phase: Phase::Queued,
            results: Vec::new(),
            attempt_room: None,
            receipt: None,
            quiet,
            rejected_idle: None,
        }
    }

    /// The owner chose Continue; otherwise a returned submission failed its proof.
    fn owner_continued(&self) -> bool {
        self.results.iter().any(|o| o.signal == OWNER_REVIEW)
    }

    fn body(&self) -> String {
        self.body_in(Language::English, false)
    }

    /// In Cataly's thread only pending owner items need their detail. The note and outputs
    /// reach Cataly in `work.submitted`, never in the card or its attachment.
    fn body_in(&self, language: Language, quiet: bool) -> String {
        if self.results.is_empty() {
            if !quiet && !self.note.is_empty() {
                return self.note.clone();
            }
            return match language {
                Language::English => "No checks requested.",
                Language::Korean => "요청된 확인 항목이 없습니다.",
            }
            .into();
        }
        let items = marked(&self.results, language, quiet).join("\n");
        if quiet || self.note.is_empty() {
            items
        } else {
            format!("{items}\n{}", self.note)
        }
    }
}

impl Record {
    fn needs_proof_card(&self) -> bool {
        // Queue candidates without a category lookup under the queue lock. Resolve the
        // current mode when rendering, including after a config reload.
        self.submissions.iter().any(|s| self.shows_card(s))
    }

    fn current_submission(&self, s: &Submission) -> bool {
        s.run == self.run_id && self.submissions.last().is_some_and(|last| last.id == s.id)
    }

    pub(super) fn submission_status(&self) -> Option<serde_json::Value> {
        let s = self
            .submissions
            .last()
            .filter(|s| self.current_submission(s))?;
        Some(serde_json::json!({
            "phase": s.phase,
            "evidence": s.note,
            "checks": lines(&s.results),
        }))
    }

    /// A work session without a thread posts no proof result in the owner's home room: Cataly
    /// hears it (`work.submitted`). Only a card the owner must answer goes there, and a card
    /// already posted (or whose create was attempted) is kept up to date. The same applies
    /// when Cataly takes the thread now or took it at submission.
    fn shows_card(&self, s: &Submission) -> bool {
        !matches!(s.phase, Phase::Queued | Phase::Checking)
            && !s
                .receipt
                .as_ref()
                .is_some_and(|r| r.render == ProofRender::Result)
            && ((self.thread.is_some() && !s.quiet)
                || s.receipt.is_some()
                || s.attempt_room.is_some()
                || (s.phase == Phase::Owner && self.current_submission(s)))
    }

    /// Where the current run's submission stands. A claimed lane is in proof until its submission
    /// settles; one whose work was returned, or that never submitted, is open.
    pub(super) fn standing(&self) -> Standing<'_> {
        if self.state != State::Claimed || self.intent.is_some() {
            return Standing::Open;
        }
        match self.submissions.last().filter(|s| s.run == self.run_id) {
            Some(s) if s.phase == Phase::Owner => Standing::Owner(&s.results),
            Some(s) if s.phase == Phase::Ready => Standing::Ready(&s.results),
            Some(s) if s.phase == Phase::Returned => Standing::Open,
            _ => Standing::Proving,
        }
    }

    fn submission(&mut self) -> Result<&mut Submission, String> {
        self.submissions
            .last_mut()
            .filter(|s| s.run == self.run_id)
            .ok_or_else(|| "no submission for the current run".into())
    }

    fn returned(&mut self) -> Option<&mut Submission> {
        if self.state != State::Rejected {
            return None;
        }
        self.submission()
            .ok()
            .filter(|s| s.phase == Phase::Returned)
    }

    /// Only a failed proof, never the owner's Continue, can raise a rejected-idle notice.
    pub(super) fn rejected_idle(&mut self) -> Option<&mut Option<super::record::GoalIdle>> {
        let s = self.returned()?;
        (!s.owner_continued()).then_some(&mut s.rejected_idle)
    }

    /// Continue asks the session to wait. Remember that wait, not a permanent exemption
    /// from watching its goal: sending fresh instructions does not change the lane state.
    pub(super) fn continued_idle(&mut self) -> Option<&mut Option<super::record::GoalIdle>> {
        let s = self.returned()?;
        s.owner_continued().then_some(&mut s.rejected_idle)
    }
}

fn failure(signal: &str, detail: &str) -> Outcome {
    Outcome {
        signal: signal.into(),
        pass: false,
        owner: false,
        command_failed: false,
        detail: evidence::cut(&evidence::thread_text(detail), 300),
    }
}

/// A failed lookup must not authorize a full card via the global `work` default.
fn quiet_proof(config: &Config, category: Category) -> bool {
    match category {
        Category::Known(id) => config.lead_takes_lane_threads(id),
        Category::Unresolved => true,
    }
}

impl<R: Runtime> Lanes<R> {
    async fn proof_is_quiet(&self, rec: &Record) -> bool {
        let category = self.thread_category(rec.discord_thread()).await;
        quiet_proof(&self.cfg(), category)
    }

    pub(super) async fn submit(
        &self,
        key: &str,
        run: Option<&str>,
        note: Option<&str>,
    ) -> Result<String, String> {
        let note = note.unwrap_or_default();
        if note.chars().count() > 4000 {
            return Err("submission evidence exceeds 4000 characters".into());
        }
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        if run.is_some_and(|r| r != rec.run_id)
            || rec.intent.is_some()
            || !matches!(rec.state, State::Running | State::Rejected)
        {
            return Err(format!(
                "a {} work session cannot submit this run",
                rec.state.name()
            ));
        }
        rec.submissions.retain(|s| {
            !s.receipt
                .as_ref()
                .is_some_and(|r| r.render == ProofRender::Result)
        });
        let quiet = self.proof_is_quiet(&rec).await;
        rec.submissions
            .push(Submission::new(rec.run_id.clone(), note, quiet));
        rec.state = State::Claimed;
        rec.claim = None;
        rec.objection.clear();
        // The lane pass does not look at a claimed lane, so an earlier stretch would outlive it.
        rec.watch.goal_idle = None;
        let accepted = if rec.checks.is_empty() {
            "submitted"
        } else {
            "submitted for proof"
        };
        self.save(&rec, Some(rev), Some(accepted.into())).await?;
        self.nudge.notify_one();
        Ok(accepted.into())
    }

    pub(super) async fn workspace_proof(&self, rec: &Record) -> Result<(), Outcome> {
        self.verify_empty_workspace(rec)
            .await
            .map_err(|why| failure("empty workspace", &why))
    }

    pub(super) async fn ready_to_close(&self, rec: &Record) -> bool {
        rec.lost.is_none()
            && self.undelivered(&rec.key).await == 0
            && self
                .session(&rec.key)
                .is_some_and(|s| s.snapshot().idle_for_close())
    }

    pub(super) fn start_proof(self: &std::sync::Arc<Self>, rec: &Record) {
        if rec
            .submissions
            .last()
            .is_some_and(|s| s.run == rec.run_id && s.phase == Phase::Owner)
        {
            return;
        }
        let key = rec.key.clone();
        if !self
            .proving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone())
        {
            return;
        }
        let lanes = std::sync::Arc::clone(self);
        crate::sys::spawn_detached(async move {
            if let Err(error) = lanes.advance_submission(&key).await {
                crate::log::warn(
                    "submission not settled",
                    &[("lane", &key), ("error", &error)],
                );
            }
            lanes
                .proving
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
        });
    }

    /// A quiet result can retire its only card. Commit the lead's notice in the same
    /// revision so the stream cursor can recover it even if the hub dies before the wake.
    async fn tell_submission(
        &self,
        rec: &Record,
        rev: super::Revision,
        note: &str,
        body: Option<String>,
    ) -> Result<super::Revision, String> {
        let save = Self::record_save(rec, Some(rev), Some(note.into()), None)?;
        let Some(body) = body else {
            return self.commit_record(rec, save).await;
        };
        let emit = Emit::new(EventKind::WorkSubmitted, Severity::Info, true, &rec.key)
            .with("lane", &rec.key)
            .with("run_id", &rec.run_id)
            .with("proof", body);
        let write = super::LaneWrite::SaveWithNotice {
            save: Box::new(save),
            notice: crate::jobs::event::build("hub", emit, &[], false, &[], now_ms()),
        };
        let rev = self.commit_record(rec, write).await?;
        #[cfg(debug_assertions)]
        crate::sys::fault::point("lane_after_proof_commit");
        self.env.event_stream.wake_after_commit();
        Ok(rev)
    }

    /// After a worker call, only the same submission of the same run can use its result.
    async fn submission_turn(
        &self,
        key: &str,
        expected: Option<&Submission>,
    ) -> Result<Option<(super::OwnedMutexGuard<()>, Record, super::Revision)>, String> {
        let turn = self.turn(key).await?;
        let (rec, rev) = self.load(key).await?;
        if rec.state != State::Claimed
            || rec.intent.is_some()
            || expected.is_some_and(|s| !rec.current_submission(s))
        {
            return Ok(None);
        }
        Ok(Some((turn, rec, rev)))
    }

    pub(super) async fn advance_submission(&self, key: &str) -> Result<(), String> {
        let Some((mut turn, mut rec, mut rev)) = self.submission_turn(key, None).await? else {
            return Ok(());
        };
        let upgrading = rec.submissions.last().is_none_or(|s| s.run != rec.run_id);
        if upgrading {
            // Finish a submission that was pending when the hub was upgraded.
            let note = rec.claim.take().map_or_else(String::new, |c| c.evidence);
            let quiet = self.proof_is_quiet(&rec).await;
            rec.submissions
                .push(Submission::new(rec.run_id.clone(), &note, quiet));
        }
        let phase = rec.submission()?.phase;
        if matches!(phase, Phase::Queued | Phase::Checking) {
            let (results, ticket) = if phase == Phase::Checking {
                // A command may already have run; never repeat its effects on restart.
                let interrupted = failure(
                    "proof interrupted",
                    "The hub stopped before recording the result. Inspect the work before submitting again.",
                );
                (vec![interrupted], None)
            } else if rec.checks.is_empty() && rec.empty_workspace.is_none() {
                (Vec::new(), None)
            } else {
                // Identity alone is safe to retry. Leave it queued, persisting a legacy
                // submission's new ID before releasing the turn.
                let ticket = if rec.checks.is_empty() {
                    None
                } else {
                    rec.submission()?.phase = Phase::Checking;
                    // A change armed or replaced while the checks run belongs to a later failure.
                    rec.failure_ticket(None).map(str::to_owned)
                };
                if upgrading || !rec.checks.is_empty() {
                    self.save(&rec, Some(rev), None).await?;
                }
                drop(turn);
                let results = match self.workspace_proof(&rec).await {
                    Ok(()) => self.read_checks(&rec).await,
                    Err(failure) => vec![failure],
                };
                let Some(current) = self.submission_turn(key, rec.submissions.last()).await? else {
                    return Ok(());
                };
                (turn, rec, rev) = current;
                (results, ticket)
            };
            rev = self
                .record_proof(&mut rec, rev, results, ticket.as_deref())
                .await?;
        }
        if rec.submission()?.phase == Phase::Ready {
            // The directory may have changed while the session was busy or awaiting its owner.
            let mut identity = Ok(());
            if rec.empty_workspace.is_some() {
                if !self.ready_to_close(&rec).await {
                    return Ok(());
                }
                drop(turn);
                identity = self.verify_empty_workspace(&rec).await;
                let Some(current) = self.submission_turn(key, rec.submissions.last()).await? else {
                    return Ok(());
                };
                (turn, rec, rev) = current;
            }
            let Err(why) = identity else {
                let gate = self.inboxes.gate(key);
                let Some(writer) = self.close_guard(&rec, &gate).await else {
                    return Ok(());
                };
                let receipt = lines(&rec.submission()?.results);
                let note = if receipt.is_empty() {
                    "work submitted"
                } else {
                    "proof passed"
                };
                self.commit_close(rec, rev, note, receipt, Some(writer))
                    .await?;
                self.approvals.notify_one();
                return Ok(());
            };
            let quiet = rec.submission()?.quiet || self.proof_is_quiet(&rec).await;
            let pending = rec.submission()?;
            pending.results.push(failure("empty workspace", &why));
            pending.phase = Phase::Return;
            pending.quiet = quiet;
            // Cataly heard the submission, but a quiet card cannot explain this return.
            let correction = quiet.then(|| pending.body());
            rev = self
                .tell_submission(&rec, rev, "workspace identity not verified", correction)
                .await?;
        }
        if rec.submission()?.phase == Phase::Return {
            self.return_submission(key, rec, rev).await?;
        }
        drop(turn);
        Ok(())
    }

    async fn record_proof(
        &self,
        rec: &mut Record,
        rev: super::Revision,
        results: Vec<Outcome>,
        ticket: Option<&str>,
    ) -> Result<super::Revision, String> {
        // Checks can run across a config reload. Capture the stricter policy before
        // recording the result, including results that will never need a card.
        let quiet = rec.submission()?.quiet || self.proof_is_quiet(rec).await;
        let s = rec.submission()?;
        s.quiet = quiet;
        s.phase = if results.iter().any(|o| !o.pass && !o.owner) {
            Phase::Return
        } else if results.iter().any(|o| o.owner && !o.pass) {
            Phase::Owner
        } else {
            Phase::Ready
        };
        s.results = results;
        // Settle a result with no Discord post as terminal. Even an older hub will
        // skip it on restart and retire it on the next submission.
        if s.quiet && s.phase != Phase::Owner {
            s.receipt = Some(ProofReceipt {
                channel: String::new(),
                message: String::new(),
                render: ProofRender::Result,
                quiet: true,
            });
        }
        let body = s.body();
        if let Some(ticket) = ticket
            && s.results.iter().any(|o| o.command_failed)
        {
            self.activate_failure(rec, ticket).await;
        }
        let rev = self
            .tell_submission(rec, rev, "submission recorded", Some(body))
            .await?;
        self.status_word(rec).await;
        self.approvals.notify_one();
        Ok(rev)
    }

    async fn return_submission(
        &self,
        key: &str,
        mut rec: Record,
        rev: super::Revision,
    ) -> Result<(), String> {
        let s = rec.submission()?;
        let instruction = if s.owner_continued() {
            "[proof] The owner chose Continue without requesting a specific change. \
             Wait for the owner's instructions before doing more work or submitting again."
        } else {
            "[proof] Continue this work before submitting again:"
        };
        let text = format!("{instruction}\n{}", s.body());
        let id = format!("proof:{}", s.id);
        let message = crate::host::inbox::Message {
            sender: crate::host::inbox::LEAD.into(),
            text,
            urgent: true,
            owner: false,
            identity: None,
            request_id: Some(id),
        };
        let session = self.session(key);
        if let Some(session) = session.as_deref() {
            self.resume_for_answer(key, session, true, true).await;
        }
        let (_, _, notes) = self
            .inboxes
            .deliver(&self.mailbox(key), &message, session.as_deref())
            .await?;
        rec.state = State::Rejected;
        rec.submission()?.phase = Phase::Returned;
        self.save(&rec, Some(rev), Some("returned to work".into()))
            .await?;
        self.noted(key, notes, true).await;
        self.status_word(&rec).await;
        self.approvals.notify_one();
        Ok(())
    }

    pub(super) async fn track_proof(&self, rec: &Record) {
        if let Some(keys) = self.proof_queue.lock().await.as_mut() {
            if rec.needs_proof_card() {
                keys.insert(rec.key.clone());
            } else {
                keys.remove(&rec.key);
            }
        }
    }

    /// Never render a newly private card until that decision survives a restart.
    /// Take the lane turn only on the transition and re-read after the category lookup.
    async fn protect_proofs(&self, key: &str) -> Result<Record, String> {
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        let mut changed = false;
        for s in &mut rec.submissions {
            if !s.quiet
                && !s
                    .receipt
                    .as_ref()
                    .is_some_and(|r| r.render == ProofRender::Result)
            {
                s.quiet = true;
                changed = true;
            }
        }
        if changed {
            self.save(&rec, Some(rev), None).await?;
        }
        Ok(rec)
    }

    async fn proof_candidates(&self) -> Vec<Record> {
        fn candidate(row: &crate::store::lanes::LaneRow) -> Option<Record> {
            let rec: Record = serde_json::from_str(&row.record).ok()?;
            rec.needs_proof_card().then_some(rec)
        }

        let mut queue = self.proof_queue.lock().await;
        let records = if let Some(keys) = queue.as_ref() {
            let keys = keys.clone();
            drop(queue);
            if keys.is_empty() {
                return Vec::new();
            }
            self.env
                .store
                .read(move |r| {
                    let mut records = Vec::new();
                    for key in keys {
                        if let Some(rec) = r.lane(&key)?.as_ref().and_then(candidate) {
                            records.push(rec);
                        }
                    }
                    Ok(records)
                })
                .await
        } else {
            // Even a closed lane can still owe Discord its final edit.
            let records = self
                .env
                .store
                .read(|r| {
                    let rows = r.lanes(false)?;
                    Ok(rows
                        .into_iter()
                        .filter_map(|row| candidate(&row))
                        .collect::<Vec<_>>())
                })
                .await;
            if let Ok(records) = &records {
                *queue = Some(records.iter().map(|rec| rec.key.clone()).collect());
            }
            drop(queue);
            records
        };
        records.unwrap_or_else(|error| {
            crate::log::warn("could not read proof candidates", &[("error", &error)]);
            Vec::new()
        })
    }

    pub(crate) async fn proof_cards(&self) -> Vec<ProofCard> {
        let mut cards = Vec::new();
        let language = self.cfg().hub.language;
        for mut rec in self.proof_candidates().await {
            let mut unresolved = false;
            if rec
                .submissions
                .iter()
                .any(|s| !s.quiet && rec.shows_card(s))
            {
                match self.thread_category(rec.discord_thread()).await {
                    Category::Unresolved => unresolved = true,
                    Category::Known(id) if self.cfg().lead_takes_lane_threads(id) => {
                        rec = match self.protect_proofs(&rec.key).await {
                            Ok(protected) => protected,
                            Err(why) => {
                                crate::log::warn(
                                    "could not protect proof",
                                    &[("lane", &rec.key), ("error", &why)],
                                );
                                continue;
                            }
                        };
                    }
                    Category::Known(_) => {}
                }
            }
            for s in &rec.submissions {
                if !rec.shows_card(s) {
                    continue;
                }
                let status = if !rec.current_submission(s) {
                    ProofStatus::Superseded
                } else if rec.state == State::Claimed
                    && rec.intent.is_none()
                    && s.phase == Phase::Owner
                {
                    ProofStatus::Review
                } else if rec.state == State::Closed {
                    ProofStatus::Finished
                } else if s.phase == Phase::Ready {
                    ProofStatus::Closing
                } else {
                    ProofStatus::Progress
                };
                // A cold cache must not permanently reclassify earlier work. Keep
                // review buttons usable, but defer final public posts until resolved.
                if unresolved && !s.quiet && !matches!(status, ProofStatus::Review) {
                    continue;
                }
                let quiet = s.quiet || unresolved;
                cards.push(ProofCard {
                    key: rec.key.clone(),
                    run: s.run.clone(),
                    id: s.id.clone(),
                    thread: rec.thread.clone(),
                    body: s.body_in(language, quiet),
                    quiet,
                    status,
                    created_at_ms: s.created_at_ms,
                    attempt_room: s.attempt_room.clone(),
                    receipt: s.receipt.clone(),
                });
            }
        }
        cards
    }

    pub(crate) async fn proof_room(
        &self,
        key: &str,
        id: &str,
        channel: &str,
    ) -> Result<(), String> {
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        let proof = rec
            .submissions
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or("unknown submission")?;
        if let Some(bound) = &proof.attempt_room {
            return if bound == channel {
                Ok(())
            } else {
                Err("submission belongs to another room".into())
            };
        }
        proof.attempt_room = Some(channel.into());
        self.save(&rec, Some(rev), None).await.map(|_| ())
    }

    pub(crate) async fn proof_posted(
        &self,
        key: &str,
        id: &str,
        receipt: ProofReceipt,
    ) -> Result<(), String> {
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        let proof = rec
            .submissions
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or("unknown submission")?;
        if proof.attempt_room.as_ref() != Some(&receipt.channel)
            || proof.receipt.as_ref().is_some_and(|r| {
                r.message != receipt.message
                    || r.render == ProofRender::Result && receipt.render != ProofRender::Result
            })
        {
            return Err("submission receipt mismatch".into());
        }
        proof.receipt = Some(receipt);
        self.save(&rec, Some(rev), None).await.map(|_| ())
    }

    pub(crate) async fn answer_proof(
        &self,
        key: &str,
        id: &str,
        finish: bool,
    ) -> Result<String, String> {
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        let s = rec
            .submissions
            .last_mut()
            .filter(|s| s.id == id && s.run == rec.run_id && s.phase == Phase::Owner)
            .ok_or("this submission is no longer awaiting confirmation")?;
        if rec.intent.is_some() || rec.state != State::Claimed {
            return Err("this submission is closed".into());
        }
        let outcome = if finish {
            for o in s.results.iter_mut().filter(|o| o.owner) {
                o.pass = true;
            }
            s.phase = Phase::Ready;
            "confirmed by owner"
        } else {
            s.results.push(failure(
                OWNER_REVIEW,
                "The owner did not confirm this submission.",
            ));
            s.phase = Phase::Return;
            "owner returned without confirmation"
        };
        self.save(&rec, Some(rev), Some(outcome.into())).await?;
        self.dialogs_changed();
        Ok(outcome.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lanes::record::{OpenInput, validate};
    use crate::relay::discord::Snowflake;

    #[tokio::test]
    async fn a_budget_blocked_lane_closes_only_after_omp_settles() {
        use crate::host::Status;
        use crate::host::testing::{Fake, spec};
        use crate::lanes::checks::Signal;

        for submitted in [false, true] {
            let (store, _writer, dir) = crate::store::tests::open_temp("lane-budget-close");
            let (lanes, mut rec) = super::super::tests::registration_lane(store, &dir).await;
            let fake = Fake::start();
            let (session, _) = fake.bind(spec("handle", None)).await.unwrap();
            rec.session_id = Some(fake.session_id());
            rec.checks.clear();
            if submitted {
                rec.checks.push(Signal::Owner {
                    text: "Review the result".into(),
                });
            }
            let (_, rev) = lanes.load(&rec.key).await.unwrap();
            lanes.save(&rec, Some(rev), None).await.unwrap();
            lanes.live_map().insert(rec.key.clone(), session.clone());

            fake.set(|s| {
                s.goal = Some(omp_rpc::GoalStatus::BudgetLimited.as_str());
                s.streaming = true;
            });
            session.refresh().await.unwrap();
            assert_eq!(session.snapshot().status, Status::Blocked);
            let close = || lanes.close(&rec.key, "done", None);
            let refusal = close().await.unwrap_err();
            let reason = if submitted {
                "the owner confirms"
            } else {
                "busy"
            };
            assert!(refusal.contains(reason), "{refusal}");

            fake.set(|s| {
                s.streaming = false;
                s.awaiting = true;
            });
            session.refresh().await.unwrap();
            if submitted {
                lanes.submit(&rec.key, None, None).await.unwrap();
                Box::pin(lanes.advance_submission(&rec.key)).await.unwrap();
                let (mut pending, _) = lanes.load(&rec.key).await.unwrap();
                let id = &pending.submission().unwrap().id;
                lanes.answer_proof(&rec.key, id, true).await.unwrap();
                Box::pin(lanes.advance_submission(&rec.key)).await.unwrap();
                let (waiting, _) = lanes.load(&rec.key).await.unwrap();
                assert!(matches!(waiting.standing(), Standing::Ready(_)));
            } else {
                assert!(close().await.unwrap_err().contains("busy"));
            }

            fake.set(|s| s.awaiting = false);
            session.refresh().await.unwrap();
            let settled = session.snapshot();
            assert_eq!(settled.status, Status::Blocked);
            assert!(!settled.takes_input());
            if submitted {
                Box::pin(lanes.advance_submission(&rec.key)).await.unwrap();
            } else {
                close().await.unwrap();
            }
            let (closed, _) = lanes.load(&rec.key).await.unwrap();
            assert_eq!(closed.state, State::Closed);
            assert_eq!(closed.outcome.as_deref(), Some("completed"));
            assert_eq!(fake.seen("goal"), [] as [serde_json::Value; 0]);
        }
    }

    #[test]
    fn unchecked_submission_shares_the_note_without_claiming_a_pass() {
        let mut submission = Submission::new("run".into(), "Draft in /home/alice/test.log", false);
        submission.phase = Phase::Ready;
        assert_eq!(submission.body(), "Draft in [path removed]");
        assert!(
            !submission
                .body_in(Language::English, true)
                .contains("Draft")
        );
        submission.note.clear();
        assert!(!submission.body().contains("pass"));
        assert_eq!(lines(&submission.results), Vec::<String>::new());
    }

    #[test]
    fn proof_requires_a_known_category_before_showing_details() {
        let lookups = [
            Category::Unresolved,
            Category::Known(None),
            Category::Known(Snowflake::parse("7")),
            Category::Known(Snowflake::parse("8")),
        ];
        // Global, category 7, expected quiet for unknown, absent, matching and other.
        let cases = [
            ("work", "work", [true, false, false, false]),
            ("work", "cataly", [true, false, true, false]),
            ("cataly", "work", [true, true, false, true]),
            ("cataly", "cataly", [true, true, true, true]),
        ];
        for (global, local, expected) in cases.into_iter().chain(cases.into_iter().rev()) {
            let config = crate::config::parse(&format!(
                "[cataly]\nmodel = 'a/b'\nwork_threads = '{global}'\n\
                 [cataly.categories.7]\nwork_threads = '{local}'\n"
            ))
            .unwrap();
            let rows = lookups.into_iter().zip(expected);
            for (category, quiet) in rows.clone().chain(rows.rev()) {
                assert_eq!(
                    quiet_proof(&config, category),
                    quiet,
                    "{global} {local} {category:?}"
                );
            }
        }
    }

    fn proof_record() -> Record {
        let config = crate::config::parse("").unwrap();
        let input = OpenInput {
            key: "proof".into(),
            title: "Check proof".into(),
            brief: Some("Check it".into()),
            model: Some("fake/primary".into()),
            cwd: Some(std::env::current_dir().unwrap().display().to_string()),
            checks: serde_json::json!([{ "kind": "command", "argv": ["true"] }]),
            ..OpenInput::default()
        };
        let valid = validate(&input, &config.lanes).unwrap();
        Lanes::<crate::host::headless::Headless>::build(&valid, &config, "run".into())
    }

    #[tokio::test]
    async fn a_closed_lane_keeps_its_pending_card_until_the_final_receipt() {
        let (store, _writer, dir) = crate::store::tests::open_temp("closed-proof");
        let (lanes, mut rec) = super::super::tests::registration_lane(store, &dir).await;
        let (_, rev) = lanes.load(&rec.key).await.unwrap();
        rec.state = State::Closed;
        rec.closed_ms = Some(now_ms());
        rec.outcome = Some("completed".into());
        let mut s = Submission::new(rec.run_id.clone(), "done", true);
        s.phase = Phase::Ready;
        s.attempt_room = Some("7".into());
        rec.submissions.push(s);
        lanes.save(&rec, Some(rev), None).await.unwrap();

        let cold = lanes.proof_cards().await;
        assert!(matches!(cold.as_slice(), [card] if card.status == ProofStatus::Finished));
        let id = &cold[0].id;
        let mut receipt = ProofReceipt {
            channel: "7".into(),
            message: "8".into(),
            render: ProofRender::Closing,
            quiet: true,
        };
        lanes
            .proof_posted(&rec.key, id, receipt.clone())
            .await
            .unwrap();
        let warm = lanes.proof_cards().await;
        assert!(matches!(warm.as_slice(), [card] if card.receipt.as_ref() == Some(&receipt)));

        receipt.render = ProofRender::Result;
        lanes.proof_posted(&rec.key, id, receipt).await.unwrap();
        assert!(lanes.proof_cards().await.is_empty());
    }

    #[test]
    fn only_a_current_failed_check_can_start_a_rejected_idle_notice() {
        let mut rec = proof_record();
        rec.state = State::Rejected;
        let mut s = Submission::new(rec.run_id.clone(), "note", true);
        s.phase = Phase::Returned;
        s.results.push(failure("command", "failed"));
        rec.submissions.push(s);
        assert_eq!(rec.rejected_idle().as_deref(), Some(&None));

        let mut continued = rec.clone();
        continued.submission().unwrap().results = vec![failure(OWNER_REVIEW, "wait")];
        assert!(continued.rejected_idle().is_none());
        for state in [State::Claimed, State::Held, State::Closing, State::Closed] {
            rec.state = state;
            assert!(rec.rejected_idle().is_none());
        }
        rec.state = State::Rejected;
        rec.run_id = "another run".into();
        assert!(rec.rejected_idle().is_none());
    }

    #[test]
    fn proof_visibility_across_mode_changes_and_recovery() {
        let mut rec = proof_record();
        let original = Submission::new(rec.run_id.clone(), "note", false);
        let old = serde_json::to_value(&original).unwrap();
        assert!(old.get("quiet").is_none());
        assert_eq!(serde_json::from_value::<Submission>(old).unwrap(), original);

        let phases = [
            Phase::Queued,
            Phase::Checking,
            Phase::Owner,
            Phase::Ready,
            Phase::Return,
            Phase::Returned,
        ];
        let renders = [
            None,
            Some(ProofRender::Review),
            Some(ProofRender::Waiting),
            Some(ProofRender::Closing),
            Some(ProofRender::Result),
        ];
        let mut cases = Vec::new();
        for phase in phases {
            for render in renders {
                for bits in 0..32 {
                    cases.push((phase, render, bits));
                }
            }
        }
        for &(phase, render, bits) in cases.iter().chain(cases.iter().rev()) {
            let [thread, quiet, attempted, same_run, latest] =
                [1, 2, 4, 8, 16].map(|flag| bits & flag != 0);
            rec.thread = thread.then(|| "discord:thread".into());
            let mut s = original.clone();
            s.phase = phase;
            s.quiet = quiet;
            if !same_run {
                s.run = "previous".into();
            }
            s.attempt_room = attempted.then(|| "room".into());
            s.receipt = render.map(|render| ProofReceipt {
                channel: "room".into(),
                message: "message".into(),
                render,
                quiet,
            });
            rec.submissions = vec![s.clone()];
            if !latest {
                rec.submissions
                    .push(Submission::new(rec.run_id.clone(), "", false));
            }
            let expected = match (phase, render) {
                (Phase::Queued | Phase::Checking, _) | (_, Some(ProofRender::Result)) => false,
                (_, Some(_)) => true,
                (_, None) if attempted => true,
                (Phase::Owner, None) if same_run && latest => true,
                _ => thread && !quiet,
            };
            assert_eq!(rec.shows_card(&s), expected, "{phase:?} {render:?} {bits}");
            if expected {
                assert!(rec.needs_proof_card());
            }
        }
    }
}
