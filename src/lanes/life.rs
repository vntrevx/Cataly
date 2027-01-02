//! Work-session lifecycle: stop while preserving the conversation, crash-safe completion,
//! reopening the exact session file, and detecting a process exit.

use std::sync::Arc;
use std::time::Duration;

use super::Lanes;
use super::proof::{Standing, owner_items};
use super::record::{Intent, Record, State, Watch};
use crate::host::continuation::Continuation;
use crate::host::dialogs::GoalStatus;
use crate::host::inbox::LEAD;
use crate::host::{Control, Role, Runtime, SessionEvent, Snapshot, Status};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::store::host::InboxRow;
use crate::store::lanes::Revision;
use crate::store::lead::OwnerAdmission;
use crate::sys::now_ms;

/// How often a lane's unconfirmed batch is checked against its session file.
const CONFIRM_BEAT: Duration = Duration::from_secs(5);
/// The alert when a held lane starts a turn by itself.
const HELD_ACTIVE: &str = "a held work session started a turn; it stays held until you continue it";
const CLOSE_BUSY: &str =
    "not closed: messages are undelivered or the work session is busy; try again";

/// Goal states that count as stopped for a hold (LANE req. 44).
const STOPPED: [GoalStatus; 4] = [
    GoalStatus::Paused,
    GoalStatus::None,
    GoalStatus::Complete,
    GoalStatus::Dropped,
];
/// Goal states a continue accepts (LANE req. 45).
const GOING: [GoalStatus; 4] = [
    GoalStatus::Active,
    GoalStatus::None,
    GoalStatus::Complete,
    GoalStatus::Dropped,
];
/// How long a goal change is retried while OMP refuses it but the goal still reads back in the
/// state the change acts on: a session resumed a moment ago restores its goal after it connects.
const GOAL_SETTLE: Duration = Duration::from_secs(10);
const GOAL_SETTLE_STEP: Duration = Duration::from_millis(200);

/// Whether the session is idle after a turn-end event. Every such event makes the snapshot stale
/// and queues a readback, and only that readback can show the session idle; it emits no event of
/// its own, so the answer waits for the next fresh snapshot (bounded by the rpc response time).
/// A snapshot read at once could still be the stale one, and the end of the active stretch would
/// then be missed for good.
async fn idle_after_readback<S: Control>(session: &S, event: u64) -> bool {
    let mut states = session.states();
    let fresh = tokio::time::timeout(
        crate::omp::rpc::RESPONSE_TIMEOUT,
        states.wait_for(|s| (s.last_event >= event && s.fresh) || s.stop.is_some()),
    )
    .await;
    matches!(fresh, Ok(Ok(s)) if s.status == Status::Idle)
}

/// A turn that ended with words and no report decided yet: its reports are those recorded after
/// `after` and no later than `until`, both on the hub's clock.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Turn {
    pub(super) after: i64,
    pub(super) until: i64,
    pub(super) words: String,
    pub(super) assistant: Option<crate::host::AssistantMessage>,
}

/// A lane's turns as its watch follows them. A turn runs from the previous turn end the session
/// read (or the watch's start) to its own end, so a report counts for the turn it was made in
/// whatever the order in which the watch reads the events around it.
struct Spoken {
    /// Where the running turn begins.
    since: i64,
    /// The last turn end the session read, for an end told only by `Quiet`.
    ended: i64,
    /// Whether the watch saw the running turn start; a turn it did not see is not followed.
    following: bool,
    /// One observed terminal turn awaiting settlement, even if it spoke only through a report.
    finished: Option<(i64, i64)>,
    /// The followed turn's last words so far.
    words: Option<(String, Option<crate::host::AssistantMessage>)>,
}

impl Spoken {
    fn new(since: i64) -> Self {
        Self {
            since,
            ended: since,
            following: false,
            finished: None,
            words: None,
        }
    }

    /// Follows a session event; at the end of a turn that said something, once, that turn.
    fn follow(&mut self, event: &SessionEvent) -> Option<Turn> {
        let until = match event {
            SessionEvent::TurnStarted => {
                self.following = true;
                self.finished = None;
                return None;
            }
            SessionEvent::Message {
                role,
                text,
                assistant,
                final_answer: true,
                ..
            } if self.following && role == "assistant" && !text.trim().is_empty() => {
                self.words = Some((text.clone(), assistant.clone()));
                return None;
            }
            SessionEvent::TurnFailed { .. } => {
                self.following = false;
                self.words = None;
                return None;
            }
            SessionEvent::TurnEnded {
                at_ms,
                will_continue,
                ..
            } => {
                self.ended = *at_ms;
                if self.following && !will_continue {
                    self.finished = Some((self.since, *at_ms));
                }
                *at_ms
            }
            // A duplicate Quiet can reach the watch after the next turn has already
            // reported. It must not move the report window past that receipt.
            SessionEvent::Quiet if !self.following => return None,
            // Quiet without a turn end read in this turn ends it now.
            SessionEvent::Quiet if self.ended > self.since => self.ended,
            SessionEvent::Quiet => now_ms(),
            _ => return None,
        };
        if !event.ends_turn() {
            return None;
        }
        let after = self.since;
        self.since = until.max(after);
        self.following = false;
        let (words, assistant) = self.words.take()?;
        Some(Turn {
            after,
            until,
            words,
            assistant,
        })
    }
}

/// Runs a goal operation; when OMP refuses it (no goal, already in that state), the readback
/// decides. `Ok` only when the goal reads back in one of `ok`. A refusal that the readback
/// contradicts (a pause refused while the goal reads active, a resume refused while it reads
/// paused) is retried for [`GOAL_SETTLE`]: OMP restores a resumed session's goal after the
/// session connects, and refuses the change until then.
pub(super) async fn goal_to<S: Control>(
    session: &S,
    op: &str,
    ok: &[GoalStatus],
) -> Result<GoalStatus, String> {
    settle_goal(session, op, ok, GOAL_SETTLE).await
}

async fn settle_goal<S: Control>(
    session: &S,
    op: &str,
    ok: &[GoalStatus],
    window: Duration,
) -> Result<GoalStatus, String> {
    let from = match op {
        "pause" => Some(GoalStatus::Active),
        "resume" => Some(GoalStatus::Paused),
        _ => None,
    };
    let until = tokio::time::Instant::now() + window;
    loop {
        let (goal, refused) = match session.goal(op, None).await {
            Ok(g) => (g, None),
            Err(why) => {
                // The same in-flight change can keep the readback out too. Wait to read what
                // it left; never reissue a mutation merely because its readback was busy.
                let goal = loop {
                    match session.goal("get", None).await {
                        Err(e)
                            if e == crate::host::CHANGE_IN_FLIGHT
                                && tokio::time::Instant::now() < until =>
                        {
                            tokio::time::sleep(GOAL_SETTLE_STEP).await;
                        }
                        result => break result?,
                    }
                };
                (goal, Some(why))
            }
        };
        if ok.contains(&goal.status) {
            return Ok(goal.status);
        }
        let status = format!("{:?}", goal.status).to_lowercase();
        match refused {
            Some(_) if Some(goal.status) == from && tokio::time::Instant::now() < until => {
                tokio::time::sleep(GOAL_SETTLE_STEP).await;
            }
            Some(why) => {
                return Err(format!(
                    "the goal reads back {status} ({op} refused: {why})"
                ));
            }
            None => return Err(format!("the goal reads back {status}")),
        }
    }
}

/// An incoming answer can signal the watcher. A scheduled continuation still
/// needs its exact conversation and run checked under the lane turn before resume.
pub(super) fn is_answer(sender: &str, urgent: bool, owner: bool, identity: Option<&str>) -> bool {
    owner
        || (urgent
            && (sender == LEAD || crate::host::inbox::sender_workflow(sender).is_some())
            && identity.is_none())
        || (urgent
            && sender == crate::host::inbox::HUB_SENDER
            && identity.and_then(Continuation::binding).is_some())
}

/// A pending inbox row that [`is_answer`].
pub(super) fn answers(row: &InboxRow, rec: &Record, snap: &Snapshot) -> bool {
    row.state == "pending"
        && is_answer(&row.sender, row.urgent, row.owner, row.identity.as_deref())
        && row
            .identity
            .as_deref()
            .and_then(Continuation::binding)
            .is_none_or(|binding| {
                !snap.input_blocked && Continuation::matches_notice(binding, snap, Some(rec))
            })
}

impl<R: Runtime> Lanes<R> {
    /// Resolves the exact thread before the interaction is acknowledged. Capture the live
    /// conversation, not just the lane key: a reopen or Tern switch can change its target.
    pub(crate) async fn paused_thread_target(
        &self,
        room: &str,
        sent_ms: i64,
    ) -> Result<(String, Arc<Snapshot>), String> {
        let key = self
            .owner("discord", room)
            .await?
            .ok_or("this Discord thread has no open work session")??;
        let (_, snap) = self.paused_thread_session(&key, room).await?;
        if snap.started_ms > sent_ms {
            return Err("the live work session started after this command was sent".into());
        }
        Ok((key, snap))
    }

    async fn paused_thread_session(
        &self,
        key: &str,
        room: &str,
    ) -> Result<(Arc<R::Session>, Arc<Snapshot>), String> {
        let (rec, _, session) = self.control_session(key, None).await?;
        let snap = session.snapshot();
        if rec.thread.as_deref() != Some(format!("discord:{room}").as_str())
            || rec.runtime != crate::config::session::RuntimeKind::Tern
            || !matches!(rec.state, State::Running | State::Rejected | State::Claimed)
            || rec.intent.is_some()
            || rec.pending_reopen.is_some()
            || rec.handle.as_deref() != Some(snap.handle.as_str())
            || rec.session_id.is_none()
            || rec.session_id != snap.session_id
            || rec.session_file.is_none()
            || rec.session_file != snap.session_file
        {
            return Err("this thread has no eligible live Tern work session".into());
        }
        if !snap.fresh
            || snap.status != Status::Idle
            || snap.input_blocked
            || snap.quota_blocked.is_some()
            || snap.background_pending
            || !snap
                .goal
                .as_ref()
                .is_some_and(|g| g.status == GoalStatus::Paused)
        {
            return Err("this Tern goal is not idle and paused".into());
        }
        Ok((session, snap))
    }

    /// Runs after Discord has taken the interaction. Serialize against lane transitions and
    /// new lane registrations while rechecking the selection and changing the goal.
    pub(crate) async fn resume_paused_thread(
        &self,
        room: &str,
        key: &str,
        target: &Snapshot,
    ) -> Result<(), String> {
        let _turn = self.turn(key).await?;
        let reservations = self.worktree_use.write().await;
        if self.owner("discord", room).await?.transpose()?.as_deref() != Some(key) {
            return Err("the Discord thread's work session changed".into());
        }
        let (session, _) = self.paused_thread_session(key, room).await?;
        // Unlike goal_to's lifecycle transition, this one-use owner control never retries a
        // possibly applied mutation or accepts a different goal state.
        let goal = session.resume_paused_goal(target).await?;
        if goal.status != GoalStatus::Active {
            return Err(format!("the goal reads back {:?}", goal.status).to_lowercase());
        }
        drop(reservations);
        self.flush_inbox(key, &session, true).await;
        Ok(())
    }

    pub(super) async fn resume_locked(
        &self,
        mut rec: Record,
        rev: Revision,
    ) -> Result<String, String> {
        if rec.state != State::Held {
            return Err(format!(
                "only a held work session continues; this one is {}",
                rec.state.name()
            ));
        }
        if rec.intent.is_some() {
            return Err("a close is in progress".into());
        }
        let session = self
            .session(&rec.key)
            .ok_or("the work session has no live session; reopen it")?;
        let goal = goal_to(&*session, "resume", &GOING).await?;
        rec.state = rec.prev.take().unwrap_or(State::Running);
        rec.held_by = None;
        rec.hold_reason = None;
        rec.start_note = None;
        rec.watch = Watch::default();
        self.save(
            &rec,
            Some(rev),
            Some(format!("continued; goal {goal:?}").to_lowercase()),
        )
        .await?;
        self.flush_inbox(&rec.key, &session, true).await;
        self.status_word(&rec).await;
        self.nudge.notify_one();
        Ok("continued".into())
    }

    /// A headless lane's unheld pause is its own; owner pauses through the hub are recorded
    /// holds. Tern has no pause provenance, so its terminal pauses require explicit resume.
    /// Only an owner/lead answer or the owner's bound reset continuation may resume it.
    /// `locked` means the caller holds the lane's turn.
    pub(super) async fn resume_for_answer(
        &self,
        key: &str,
        session: &R::Session,
        incoming: bool,
        locked: bool,
    ) {
        let paused = || {
            session
                .snapshot()
                .goal
                .as_ref()
                .is_some_and(|g| g.status == GoalStatus::Paused)
        };
        if !paused() {
            return;
        }
        // The turn keeps a hold from landing between the state read and the resume.
        let _turn = if locked {
            None
        } else {
            match self.turn(key).await {
                Ok(turn) => Some(turn),
                Err(_) => return,
            }
        };
        let Ok((rec, _)) = self.load(key).await else {
            return;
        };
        if !matches!(rec.state, State::Running | State::Rejected | State::Claimed)
            || rec.intent.is_some()
            || rec.model_request.is_some()
            || rec.pending_reopen.is_some()
            || rec.runtime != crate::config::session::RuntimeKind::Headless
            || !paused()
            || (!incoming
                && !self.mailbox(key).list().await.is_ok_and(|rows| {
                    let snap = session.snapshot();
                    rows.iter().any(|(_, row)| answers(row, &rec, &snap))
                }))
        {
            return;
        }
        // Once the restoration window ran out, a later pass gets one read-backed
        // attempt, not another burst of mutations or repeated warnings.
        let window = if rec.watch.held_back.is_some() {
            // The last operation's readback may itself have failed. Never
            // reissue it on the strength of the old paused snapshot alone.
            if !session
                .goal("get", None)
                .await
                .is_ok_and(|goal| goal.status == GoalStatus::Paused)
            {
                return;
            }
            Duration::ZERO
        } else {
            GOAL_SETTLE
        };
        match settle_goal(session, "resume", &GOING, window).await {
            Ok(_) => {
                self.alert(
                    key,
                    "goal resumed",
                    "the work session had paused its own goal to wait; a message from the owner or \
                     Cataly resumed it and is delivered",
                    false,
                )
                .await;
            }
            Err(e) if !window.is_zero() => {
                crate::log::warn(
                    "the lane's own paused goal was not resumed",
                    &[("lane", &key), ("error", &e)],
                );
            }
            Err(_) => {}
        }
    }

    /// Stops one run while retaining its conversation and worktrees for an explicit reopen.
    /// A card identifies its run so an old button cannot stop a later run with the same key.
    pub(crate) async fn stop(
        &self,
        key: &str,
        run: Option<&str>,
        reason: &str,
    ) -> Result<String, String> {
        if let Some(bots) = self.bots()
            && let Some(stopped) = bots.press_stop(key, run).await
        {
            return stopped;
        }
        self.stop_run(key, run, reason, None).await
    }

    /// A stop receipt must not describe a replacement run, even if it has the same work key.
    pub(crate) async fn parked_cleanup(
        &self,
        key: &str,
        run: &str,
    ) -> Option<crate::host::startup::Cleanup> {
        let (rec, _) = self.load(key).await.ok()?;
        (rec.run_id == run
            && rec.state == State::Closed
            && rec.outcome.as_deref() == Some("parked")
            && rec.pending_reopen.is_none())
        .then(|| rec.startup_cleanup.unwrap_or_default())
    }

    pub(super) async fn stop_run(
        &self,
        key: &str,
        run: Option<&str>,
        reason: &str,
        owner: Option<&crate::hub::owner::Word>,
    ) -> Result<String, String> {
        let (before, _) = self.load(key).await?;
        if run.is_some_and(|run| run != before.run_id) {
            return Err("this button belongs to an earlier run".into());
        }
        // A replay must not cancel a later start. Spend the instruction only with the
        // stop intent, after the turn and run checks, in the same store transaction.
        let admission = if let Some(word) = owner {
            let op = format!("work.stop:{key}");
            crate::hub::owner::preflight(&self.env.store, word, &op).await?;
            Some(word.admission(&op))
        } else {
            None
        };
        self.starts.cancel(key, Some(&before.run_id));
        self.starts.wait(Some(key)).await;
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        if rec.run_id != before.run_id {
            return Err("the requested run has already been reopened".into());
        }
        if rec.state == State::Closed {
            return Ok("already stopped".into());
        }
        if let Some(intent) = &rec.intent {
            if intent.outcome != "parked" {
                return Err("completion is already in progress".into());
            }
            return self.finish_close(rec, rev).await;
        }
        rec.intent = Some(Intent {
            outcome: "parked".into(),
            note: reason.into(),
            condition: Some("explicit reopen".into()),
            checks: Vec::new(),
            step: "intent".into(),
            receipt: vec![format!("reason: {reason}"), "worktrees kept".into()],
            quiescence: crate::host::startup::Cleanup::Unknown,
        });
        rec.prev = Some(rec.state);
        rec.state = State::Held;
        rec.pending_reopen = None;
        rec.clear_model_choices();
        let rev = self
            .save_record(
                &rec,
                Some(rev),
                Some(format!("stop requested: {reason}")),
                admission,
            )
            .await?;
        self.finish_close(rec, rev).await
    }

    /// Messages accepted for the lane and not yet in its session (LANE req. 49, 56): everything
    /// written and unconfirmed, and every pending wake. Quiet notes do not require another turn.
    pub(super) async fn undelivered(&self, key: &str) -> usize {
        self.mailbox(key).list().await.map_or(usize::MAX, |rows| {
            rows.iter()
                .filter(|(l, _)| l.state == "sent" || (l.state == "pending" && l.wakes))
                .count()
        })
    }

    /// A close by the lead runs the same proof unless the owner explicitly waived it.
    pub(super) async fn close(
        &self,
        key: &str,
        note: &str,
        owner: Option<crate::hub::owner::Word>,
    ) -> Result<String, String> {
        let authorized = if let Some(word) = owner {
            let (before, _) = self.load(key).await?;
            let op = format!("lane.close:{key}");
            // A recorded intent needs only replay. A new override, like stop, can interrupt
            // only its own run and spends the instruction with the durable intent.
            if before.intent.is_none() {
                crate::hub::owner::preflight(&self.env.store, &word, &op).await?;
                self.starts.cancel(key, Some(&before.run_id));
            }
            self.starts.wait(Some(key)).await;
            Some((before.run_id, word.admission(&op), word))
        } else {
            // A new writer has nothing to close before binding. Once visible, let
            // startup finish publishing it rather than rejecting a live session.
            if self.starts.in_progress(Some(key)) {
                if !self.live_map().contains_key(key) {
                    return Err(CLOSE_BUSY.into());
                }
                self.starts.wait(Some(key)).await;
            }
            None
        };
        let _turn = self.turn(key).await?;
        let (mut rec, rev) = self.load(key).await?;
        if let Some((run, _, _)) = &authorized
            && *run != rec.run_id
        {
            return Err("the requested run has already been reopened".into());
        }
        if rec.intent.is_some() {
            return self.finish_close(rec, rev).await;
        }
        // Once exit proof arrives, worker recovery can finish the same close or stop
        // before this retry gets the turn. Reopen clears the outcome and receipt.
        if rec.state == State::Closed
            && rec.empty_workspace.is_some()
            && authorized.is_none()
            && let Some(outcome) = rec.outcome.as_deref()
        {
            return Ok(super::preservation::close_answer(outcome, &rec.receipt));
        }
        if !matches!(
            rec.state,
            State::Running | State::Rejected | State::Claimed | State::Held
        ) {
            return Err(format!(
                "a {} work session cannot be closed",
                rec.state.name()
            ));
        }
        if let Some((_, admission, word)) = authorized {
            let note = format!("{note}; owner {}: {}", word.tag(), word.text);
            let receipt = if rec.checks.is_empty() {
                "closed on the owner's word"
            } else {
                "closed on the owner's word; completion checks waived"
            };
            let rev = self
                .begin_close(&mut rec, rev, &note, vec![receipt.into()], Some(admission))
                .await?;
            return self.finish_close(rec, rev).await;
        }
        let receipt = self.completion_receipt(&rec).await?;
        let gate = self.inboxes.gate(key);
        let writer = self.close_guard(&rec, &gate).await.ok_or(CLOSE_BUSY)?;
        self.commit_close(rec, rev, note, receipt, Some(writer))
            .await
    }

    async fn completion_receipt(&self, rec: &Record) -> Result<Vec<String>, String> {
        // A submission's proof stands once recorded: its checks are not run again, since one that
        // passed may not pass after the work went on (a merged pull request, a deploy).
        let fresh;
        let results = match rec.standing() {
            Standing::Owner(results) => {
                return Err(format!(
                    "not closed: the owner's confirmation is pending ({}); \
                     he confirms on the proof card in the work session's thread, or close on his \
                     message",
                    owner_items(results)
                ));
            }
            Standing::Proving => {
                return Err(
                    "not closed: the submission's proof has not settled; the work session \
                     closes by itself when it passes"
                        .into(),
                );
            }
            Standing::Ready(results) => {
                self.verify_empty_workspace(rec).await.map_err(|why| {
                    format!("not closed: empty workspace identity not verified: {why}")
                })?;
                results
            }
            Standing::Open => {
                // Identity and owner requirements can rule out a close even while busy.
                // Only run commands when idle, then check again for input during proof.
                fresh = if let Err(failure) = self.workspace_proof(rec).await {
                    vec![failure]
                } else if !rec.checks.is_empty() && !self.ready_to_close(rec).await {
                    let owners: Vec<_> = rec
                        .checks
                        .iter()
                        .filter_map(super::checks::owner_requirement)
                        .collect();
                    if owners.is_empty() {
                        return Err(CLOSE_BUSY.into());
                    }
                    owners
                } else {
                    self.read_checks(rec).await
                };
                &fresh
            }
        };
        if results.iter().any(|item| !item.pass && !item.owner) {
            return Err(format!(
                "not closed: {}",
                super::proof::lines(results).join("; ")
            ));
        }
        if results.iter().any(|item| !item.pass) {
            return Err(format!(
                "not closed: the owner confirms this work ({}); submit it for his confirmation, \
                 or close on his message",
                owner_items(results)
            ));
        }
        Ok(super::proof::lines(results))
    }

    /// A thread hand-off need not take the lane turn. Hold its inbox writer from the last
    /// readiness check through the close intent, never across proof or process shutdown.
    pub(super) async fn close_guard<'a>(
        &self,
        rec: &Record,
        gate: &'a super::InboxGate,
    ) -> Option<tokio::sync::MutexGuard<'a, bool>> {
        let writer = gate.writer.lock().await;
        self.ready_to_close(rec).await.then_some(writer)
    }

    /// Only retirement of an unused desk bypasses `close_guard` without the owner's word.
    pub(super) async fn commit_close(
        &self,
        mut rec: Record,
        rev: Revision,
        note: &str,
        lines: Vec<String>,
        writer: Option<tokio::sync::MutexGuard<'_, bool>>,
    ) -> Result<String, String> {
        let rev = self.begin_close(&mut rec, rev, note, lines, None).await?;
        drop(writer);
        self.finish_close(rec, rev).await
    }

    /// Records the close intent before stopping the session or touching its worktrees.
    async fn begin_close(
        &self,
        rec: &mut Record,
        rev: Revision,
        note: &str,
        lines: Vec<String>,
        owner: Option<OwnerAdmission>,
    ) -> Result<Revision, String> {
        if let Some(s) = self.session(&rec.key)
            && s.snapshot().session_id != rec.session_id
        {
            return Err("the live session does not match the record".into());
        }
        rec.intent = Some(Intent {
            outcome: "completed".into(),
            note: note.to_string(),
            condition: None,
            checks: lines.clone(),
            step: "intent".into(),
            receipt: lines,
            quiescence: crate::host::startup::Cleanup::Unknown,
        });
        rec.prev = Some(rec.state);
        rec.state = State::Closing;
        // Completion supersedes a deferred reopen just as an explicit stop does.
        rec.pending_reopen = None;
        self.save_record(rec, Some(rev), Some(format!("close intent: {note}")), owner)
            .await
    }

    /// Stops the writer before the close journal can advance to file preservation.
    async fn end_writer(&self, rec: &mut Record, intent: &mut Intent) -> Result<(), String> {
        let live = self.session(&rec.key);
        intent.quiescence = rec.startup_cleanup.unwrap_or_default();
        if let Some(s) = &live {
            if intent.outcome == "parked" {
                // Interrupt may report an already-idle turn. Writer cleanup below,
                // not the abort acknowledgement, establishes that this run stopped.
                intent.receipt.push(match s.interrupt(None).await {
                    Ok(detail) => detail,
                    Err(error) => format!("interrupt not confirmed: {error}"),
                });
            }
            if let Some(snap) = s.snapshot().goal.as_ref()
                && snap.status == GoalStatus::Active
            {
                let _ = goal_to(&**s, "pause", &STOPPED).await;
            }
            let stopped = super::supervisor::stop(&**s).await;
            intent.quiescence = stopped.cleanup;
            rec.startup_cleanup = Some(stopped.cleanup);
            intent
                .receipt
                .push(format!("writer cleanup: {}", stopped.detail));
            if s.alive() {
                return Err(
                    "the work session's process is still running; the close is held".into(),
                );
            }
        }
        self.drop_session(&rec.key);
        if rec.empty_workspace.is_some() && !intent.quiescence.confirmed() {
            match self.previous_exit(rec).await {
                Ok(Some(cleanup)) if cleanup.confirmed() => {
                    intent.quiescence = cleanup;
                    rec.startup_cleanup = Some(cleanup);
                }
                evidence => {
                    let why = evidence.err().unwrap_or_else(|| "no exit proof".into());
                    return Err(format!(
                        "the writer's exit is unconfirmed; close held and workspace retained: {why}"
                    ));
                }
            }
        }
        intent
            .receipt
            .push(format!("session was live: {}", live.is_some()));
        Ok(())
    }

    /// Once the lane retains the proof across retries, release the worker update hold.
    /// The journal outlives the close, so this must succeed before the close can finish.
    fn record_close_exit(&self, rec: &Record, intent: &Intent) -> Result<(), String> {
        if rec.empty_workspace.is_some()
            && let (Some(worker), Some(handle)) = (&rec.worker, &rec.handle)
        {
            crate::host::lead::ownership::record_worker_exit(
                &self.env.state_dir,
                handle,
                worker,
                intent.quiescence,
            )?;
        }
        Ok(())
    }

    async fn preserve_on_close(&self, rec: &mut Record, intent: &mut Intent) {
        if rec.empty_workspace.is_some() {
            intent
                .receipt
                .push(format!("empty workspace {} kept", rec.cwd));
        } else if intent.outcome == "completed" {
            intent.receipt.extend(self.remove_worktrees(rec).await);
        }
        if let Some(doubt) = self.delivery_doubt(rec).await {
            intent.receipt.push(doubt);
        }
    }

    /// The close steps after the intent, each recorded; a crash resumes from the step reached
    /// (LANE req. 51, 58-62).
    pub(super) async fn finish_close(
        &self,
        mut rec: Record,
        mut rev: Revision,
    ) -> Result<String, String> {
        let mut intent = rec.intent.clone().ok_or("no recorded intent")?;
        // A fresh rollback is not a close: it deletes the unused allocation or holds the start.
        if intent.step == "rollback" {
            return Ok(self
                .resume_rollback(rec, rev, &intent.note, intent.quiescence)
                .await);
        }
        if intent.step == "intent" {
            #[cfg(debug_assertions)]
            crate::sys::fault::point("lane_after_close_intent");
            if let Err(why) = self.end_writer(&mut rec, &mut intent).await {
                if rec.empty_workspace.is_some() {
                    rec.intent = Some(intent);
                    self.save(&rec, Some(rev), Some(why.clone())).await?;
                }
                return Err(why);
            }
            intent.step = "gone".into();
            rec.intent = Some(intent.clone());
            rev = self.save(&rec, Some(rev), None).await?;
        }
        self.record_close_exit(&rec, &intent)?;
        // The writer can append its last entry on exit. Reconcile once here,
        // including on recovery. Preservation re-reads the saved lane.
        self.mailbox(&rec.key).recover_doubted().await;
        let cleared = self.clear_delivered(&mut rec).await?;
        if intent.step == "gone" {
            let spend = self.read_spend(&rec);
            intent.receipt.push(match &spend {
                Ok((t, c)) => format!("spend: {t} tokens, {c:.4} USD (estimate)"),
                Err(e) => format!("spend unknown: {e}"),
            });
            rec.spend = spend.ok();
            intent.step = "hook".into();
            rec.intent = Some(intent.clone());
            rev = self.save(&rec, Some(rev), None).await?;
        } else if cleared && intent.step == "hook" && !rec.worktrees.is_empty() {
            rev = self.save(&rec, Some(rev), None).await?;
        }
        if intent.step == "hook" {
            self.preserve_on_close(&mut rec, &mut intent).await;
            intent.step = "cleaned".into();
            rec.intent = Some(intent.clone());
            rev = self.save(&rec, Some(rev), None).await?;
        }
        // Completed work retires its quiet notes; stopped work keeps accepted input for reopen.
        if intent.outcome != "parked" {
            match self.mailbox(&rec.key).retire().await {
                Ok(0) => {}
                Ok(n) => intent.receipt.push(format!("{n} unsent note(s) retired")),
                Err(e) => return Err(format!("unsent notes not retired: {e}")),
            }
        }
        rec.state = State::Closed;
        rec.clear_model_choices();
        rec.outcome = Some(intent.outcome.clone());
        rec.closed_ms = Some(now_ms());
        rec.receipt = intent.receipt.clone();
        rec.intent = None;
        rec.prev = None;
        // The thread shows the end while the close is still recorded: a hub that stops in between
        // finishes the close again at its start, and sets the same tag again.
        self.status_word(&rec).await;
        // A reopen replaces closed_ms. Commit the end event with this run's receipt so
        // neither a crash nor the next run can erase the trigger for a promised reply.
        let note = format!("closed {}: {}", intent.outcome, intent.note);
        let save = Self::record_save(&rec, Some(rev), Some(note), None)?;
        let reason = if intent.outcome == "completed" {
            "finished"
        } else {
            "stopped"
        };
        let emit = Emit::new(
            EventKind::WorkEnded,
            Severity::Info,
            rec.desk_draft.is_none(),
            &rec.key,
        )
        .with("lane", &rec.key)
        .with("run_id", &rec.run_id)
        .with("reason", reason);
        self.commit_record(
            &rec,
            super::LaneWrite::SaveWithNotice {
                save: Box::new(save),
                notice: crate::jobs::event::build("hub", emit, &[], false, &[], now_ms()),
            },
        )
        .await?;
        self.starts.unschedule(&rec.key);
        // A different recovery may be waiting for the slot this run released.
        self.nudge.notify_one();
        self.env.event_stream.wake_after_commit();
        self.spend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&rec.key);
        Ok(super::preservation::close_answer(
            &intent.outcome,
            &rec.receipt,
        ))
    }

    /// How many lanes other than `rec` are open on `thread` (closed lanes of any outcome do not
    /// count). Callers hold `closing` while they act on the answer (LANE req. 42).
    pub(super) async fn others_open(&self, rec: &Record, thread: &str) -> Result<usize, String> {
        self.env
            .store
            .read(|r| r.lanes(true))
            .await
            .map(|rows| {
                rows.iter()
                    .filter(|r| r.thread.as_deref() == Some(thread) && r.key != rec.key)
                    .count()
            })
            .map_err(|e| e.to_string())
    }

    /// ACP has no OMP lease. Only local exit evidence for this attempt can release it;
    /// a legacy record without evidence can use the lease migration path only on OMP.
    pub(super) async fn lease_free(
        &self,
        rec: &Record,
        id: &str,
        exit: Option<crate::host::startup::Cleanup>,
    ) -> Option<bool> {
        use crate::host::startup::Cleanup;

        if rec.local_agy() {
            return Some(matches!(
                exit,
                Some(Cleanup::LocalReaped | Cleanup::NotSpawned)
            ));
        }
        if let Some(worker) = rec.worker.as_deref() {
            return Self::lease_free_on(worker, id).await;
        }
        let path = self.env.omp.path()?;
        crate::omp::usage::lease(&path, &[id]).await.ok()?.free(id)
    }

    /// Transcript I/O (possibly on a worker) must not hold the lane turn.
    /// The original delivery IDs survive the search; the session may not.
    async fn check_late_receipts(
        &self,
        key: &str,
        session: &Arc<R::Session>,
        check_record: bool,
    ) -> Result<(), String> {
        let mailbox = self.mailbox(key);
        let ids = mailbox.late_receipts().await;
        if ids.is_empty() && !check_record {
            return Ok(());
        }
        let _turn = self.turn(key).await?;
        if !self.session(key).is_some_and(|s| Arc::ptr_eq(&s, session)) {
            return Ok(());
        }
        let (mut rec, rev) = self.load(key).await?;
        if rec.open() && rec.intent.is_none() {
            mailbox.confirm_doubted(ids).await;
            self.save_receipt(&mut rec, rev).await?;
        }
        Ok(())
    }

    /// Follows one lane session: lost on an exit not asked for (LANE req. 67), the held-lane turn
    /// notice once per active stretch (LANE req. 47), inbox flushes at turn end, shortly after a user
    /// message and on a beat while a written batch is unconfirmed, oversight wakes, and the lane's
    /// last words not covered by a report go to its thread ([`Lanes::turn_words`]).
    #[allow(clippy::too_many_lines)]
    pub(super) async fn watch(
        self: Arc<Self>,
        key: String,
        session: Arc<R::Session>,
        mut events: tokio::sync::broadcast::Receiver<(u64, SessionEvent)>,
        inbox: Arc<super::InboxGate>,
    ) {
        // An accepted write need not produce a session event. Its inbox wakes this lane's
        // confirmation beat even after an empty beat stopped it. The first beat covers writes
        // made before this watch began; later wakes never postpone a check already due.
        let mut beat = std::pin::pin!(tokio::time::sleep(CONFIRM_BEAT));
        let mut armed = true;
        let mut retry_after = None;
        let mut states = session.states();
        let mut rechecks = crate::host::inbox::Rechecks::default();
        let mut check_late = false;
        // A replacement watcher cannot assume its predecessor saved the lane.
        let mut check_record = true;
        let mut spoken = Spoken::new(now_ms());
        loop {
            // Check late proof once per event burst, after the normal short
            // confirmation rechecks. An unsaved receipt needs no further proof.
            // A busy event stream defers this until a gap on purpose: a late receipt is not urgent.
            if check_late && !rechecks.pending() && events.is_empty() {
                check_late = false;
                let result = self.check_late_receipts(&key, &session, check_record).await;
                check_record = result.is_err();
                if let Err(error) = result {
                    crate::log::warn(
                        "late work receipts not updated",
                        &[("lane", &key), ("error", &error)],
                    );
                }
            }
            // Drain events before deciding a finished turn, including any that arrive
            // during the lookup. A new turn supersedes it; a model change does not.
            if let Some(window) = spoken.finished
                && events.is_empty()
                && session.snapshot().settled_idle()
            {
                let handoff = self.paused_progress(&key, &session, window).await;
                if events.is_empty() {
                    spoken.finished = None;
                    if let Some(event) = handoff {
                        self.emit(event);
                    }
                }
            }
            let got = tokio::select! {
                got = events.recv() => match got {
                    // Just enqueue the owner's notice; don't rearm the lane's inbox beat.
                    Ok((_, SessionEvent::SpendOffer)) => {
                        self.emit(crate::host::lead::spend_offer(Role::Lane, &key));
                        continue;
                    }
                    other => Some(other),
                },
                () = inbox.sent.notified() => None,
                () = inbox.admitted.notified() => {
                    self.flush_inbox(&key, &session, false).await;
                    continue;
                }
                () = inbox.paused_answer.notified() => {
                    if retry_after.is_none_or(|due| tokio::time::Instant::now() >= due)
                        || session.snapshot().takes_input()
                    {
                        retry_after = self.flush_answer(&key, &session).await;
                    }
                    continue;
                }
                // A terminal resume publishes state, not necessarily a turn or any
                // numbered event. The current value also covers an update mid-flush.
                true = async { states.wait_for(|s| s.takes_input()).await.is_ok() },
                    if retry_after.is_some() => {
                    retry_after = None;
                    inbox.paused_answer.notify_one();
                    continue;
                }
                () = &mut beat, if armed => {
                    let changed = self.drive_model(&key, &session, &inbox, false).await;
                    armed = *inbox.writer.lock().await || self.mailbox(&key).unconfirmed().await;
                    if changed || armed {
                        self.flush_inbox(&key, &session, false).await;
                    }
                    if armed {
                        beat.as_mut().reset(tokio::time::Instant::now() + CONFIRM_BEAT);
                    }
                    continue;
                }
                // The batch a user-message event announced, checked again shortly after it.
                () = rechecks.due() => {
                    if self.mailbox(&key).unconfirmed().await {
                        self.flush_inbox(&key, &session, false).await;
                    }
                    check_late = true;
                    continue;
                }
            };
            if !armed {
                armed = true;
                beat.as_mut()
                    .reset(tokio::time::Instant::now() + CONFIRM_BEAT);
            }
            let (number, event) = match got {
                Some(Ok(item)) => item,
                None | Some(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                    if got.is_some() {
                        spoken = Spoken::new(now_ms());
                    }
                    if self.drive_model(&key, &session, &inbox, false).await {
                        self.flush_inbox(&key, &session, false).await;
                    }
                    continue;
                }
                Some(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return,
            };
            rechecks.follow(&event);
            if let Some(turn) = spoken.follow(&event) {
                let (lanes, key) = (Arc::clone(&self), key.clone());
                let handle = session.snapshot().handle.clone();
                crate::sys::spawn_detached(
                    async move { lanes.turn_words(&key, &handle, turn).await },
                );
            }
            match event {
                SessionEvent::TurnStarted => {
                    let mut tell = false;
                    self.keep_if(&key, |r| {
                        if r.state == State::Held && !r.watch.active_noticed && r.intent.is_none() {
                            r.watch.active_noticed = true;
                            tell = true;
                        }
                        tell
                    })
                    .await;
                    if tell {
                        self.alert(&key, "held lane active", HELD_ACTIVE, true)
                            .await;
                    }
                }
                SessionEvent::TurnEnded { .. }
                | SessionEvent::Quiet
                | SessionEvent::Settled { .. } => {
                    if idle_after_readback(&*session, number).await {
                        self.drive_model(&key, &session, &inbox, false).await;
                        self.keep_if(&key, |r| {
                            std::mem::replace(&mut r.watch.active_noticed, false)
                        })
                        .await;
                    }
                    self.flush_inbox(&key, &session, false).await;
                    check_late = true;
                    self.nudge.notify_one();
                    // Let the relay see the idle session even if its category changed mid-turn.
                    self.answered.notify_one();
                }
                SessionEvent::DialogOpened { .. } | SessionEvent::DialogClosed { .. } => {
                    self.dialogs_changed();
                }
                SessionEvent::CostCapped { message } => self.cost_capped(&key, &message).await,
                SessionEvent::TurnFailed {
                    message, inputs, ..
                } => {
                    let handle = session.states().borrow().handle.clone();
                    self.turn_failed(&key, &message, handle, inputs).await;
                }
                SessionEvent::CostWarning { message } => self.cost_warning(&key, &message).await,
                SessionEvent::LinkLost => {
                    let why = "the terminal session's bridge was silent for 45 s";
                    self.keep(&key, |r| r.lost = Some(why.into())).await;
                    self.alert(&key, "connection lost", why, true).await;
                }
                SessionEvent::LinkRestored => {
                    self.keep(&key, |r| r.lost = None).await;
                    self.alert(
                        &key,
                        "lane restored",
                        "the terminal session's bridge reconnected with the same session",
                        false,
                    )
                    .await;
                    self.drive_model(&key, &session, &inbox, false).await;
                    self.flush_inbox(&key, &session, false).await;
                }
                SessionEvent::Stopped { record } => {
                    self.lost(&key, &session, &record).await;
                    return;
                }
                _ => {}
            }
        }
    }

    async fn lost(&self, key: &str, session: &Arc<R::Session>, stopped: &crate::host::StopRecord) {
        // Unlike a caller, the watch gets only one exit. Keep its place behind even
        // a long proof, then recheck the intent and the exact binding under the turn.
        let _turn = self.wait_turn(key).await;
        let Ok((mut rec, rev)) = self.load(key).await else {
            return;
        };
        // An exit the hub asked for (close, park) or of an earlier run is no death.
        let current = self
            .live_map()
            .get(key)
            .is_some_and(|s| Arc::ptr_eq(s, session));
        if rec.intent.is_some() || !rec.open() || !current {
            return;
        }
        self.drop_session(key);
        let why = format!(
            "{}{}",
            stopped.how,
            stopped
                .detail
                .as_deref()
                .map_or_else(String::new, |d| format!(" ({d})"))
        );
        rec.lost = Some(why.clone());
        rec.startup_cleanup = Some(stopped.cleanup);
        let saved = self
            .save(&rec, Some(rev), Some(format!("lost: {why}")))
            .await;
        if saved.is_ok()
            && stopped.how == "exited"
            && stopped.cleanup == crate::host::startup::Cleanup::LocalReaped
            && rec.worker.is_none()
            && rec.runtime == crate::config::session::RuntimeKind::Headless
            && matches!(rec.state, State::Running | State::Rejected | State::Claimed)
        {
            self.starts
                .schedule(key, rec.run_id, Some(Duration::from_secs(5)));
            self.nudge.notify_one();
            return;
        }
        self.emit(
            Emit::new(EventKind::WorkEnded, Severity::Warning, true, key)
                .with("lane", key)
                .with("reason", "process gone"),
        );
        // A worker lane comes back by itself once its worker answers (docs/design/workers.md 2.4).
        if let Some(worker) = rec.worker.clone() {
            self.worker_note(&rec, &worker, false).await;
            self.nudge.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(role: &str, text: &str) -> SessionEvent {
        SessionEvent::Message {
            role: role.into(),
            text: text.into(),
            truncated: false,
            assistant: None,
            final_answer: role == "assistant",
        }
    }

    fn ended(at_ms: i64) -> SessionEvent {
        SessionEvent::TurnEnded {
            will_continue: false,
            awaiting: false,
            at_ms,
        }
    }

    #[tokio::test]
    async fn an_exit_during_binding_reaches_the_lane_even_if_the_watcher_starts_late() {
        use crate::host::startup::{Cleanup, StartupStage};
        use crate::host::testing::{Fake, spec};

        let (store, _writer, dir) = crate::store::tests::open_temp("lane-exit-at-binding");
        let (lanes, rec) = super::super::tests::registration_lane(store, &dir).await;
        let fake = Fake::start();
        let (session, _) = fake.bind(spec("handle", None)).await.unwrap();
        let events = session.binding_events().unwrap();
        lanes
            .live_map()
            .insert(rec.key.clone(), Arc::clone(&session));
        let mut states = session.states();
        fake.exit();
        let limit = Duration::from_secs(5);
        tokio::time::timeout(limit, states.wait_for(|s| s.stop.is_some()))
            .await
            .unwrap()
            .unwrap();

        // A new binding must reject the dead child, but the existing one must see its exit.
        assert!(matches!(
            session.binding_events(),
            Err(crate::host::StartError::Startup {
                stage: StartupStage::Binding,
                cleanup: Cleanup::LocalReaped,
                ..
            })
        ));
        // A proof owns the turn longer than an action can wait. The one exit must
        // still schedule recovery once that proof gives up the turn.
        let held = lanes.turn(&rec.key).await.unwrap();
        let mut watch = std::pin::pin!(Arc::clone(&lanes).watch(
            rec.key.clone(),
            session,
            events,
            lanes.inboxes.gate(&rec.key),
        ));
        tokio::time::pause();
        assert!(
            tokio::time::timeout(super::super::TURN_WAIT * 2, &mut watch)
                .await
                .is_err()
        );
        tokio::time::resume();
        drop(held);
        tokio::time::timeout(limit, watch).await.unwrap();
        let (lost, _) = lanes.load(&rec.key).await.unwrap();
        assert!(lanes.starts.scheduled(&rec.key, &rec.run_id));
        assert_eq!(lost.run_id, rec.run_id);
        assert_eq!(lost.startup_cleanup, Some(Cleanup::LocalReaped));
        assert!(lost.lost.unwrap().starts_with("exited"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_busy_stop_leaves_the_instruction_for_retry_but_not_for_another_start() {
        let (store, _writer, dir) = crate::store::tests::open_temp("lane-stop-retry");
        let (lanes, rec) = super::super::tests::registration_lane(store, &dir).await;
        let word = crate::hub::owner::Word {
            relay: "discord".into(),
            room: "1".into(),
            message: "2".into(),
            text: "stop this work".into(),
            admitted_ms: now_ms(),
        };
        let stop = || lanes.stop_run(&rec.key, None, "owner requested stop", Some(&word));
        let held = lanes.turn(&rec.key).await.unwrap();
        assert!(stop().await.unwrap_err().contains("busy"));
        drop(held);
        tokio::time::resume();
        assert_eq!(stop().await.unwrap(), "closed parked");

        let (_starting, cancel) = lanes.starts.enter(&rec.key, &rec.run_id).unwrap();
        let replay = tokio::time::timeout(Duration::from_secs(5), stop())
            .await
            .unwrap();
        assert!(replay.unwrap_err().contains("once per owner message"));
        assert!(!*cancel.borrow());
    }

    #[tokio::test]
    async fn a_close_override_interrupts_only_its_run_and_spends_only_on_commit() {
        let (store, _writer, dir) = crate::store::tests::open_temp("lane-close-retry");
        let (lanes, rec) = super::super::tests::registration_lane(store, &dir).await;
        let word = crate::hub::owner::Word {
            relay: "discord".into(),
            room: "1".into(),
            message: "2".into(),
            text: "close this work".into(),
            admitted_ms: now_ms(),
        };
        let close = || lanes.close(&rec.key, "done", Some(word.clone()));
        let (starting, mut cancel) = lanes.starts.enter(&rec.key, &rec.run_id).unwrap();
        let mut first = std::pin::pin!(close());
        tokio::select! {
            result = &mut first => panic!("closed before startup settled: {result:?}"),
            changed = cancel.changed() => changed.unwrap(),
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("startup not interrupted"),
        }
        assert!(*cancel.borrow());
        // A reopen won the turn before the override. Its run needs a new close request.
        let (mut next, rev) = lanes.load(&rec.key).await.unwrap();
        next.run_id = "next".into();
        lanes.save(&next, Some(rev), None).await.unwrap();
        drop(starting);
        assert!(first.await.unwrap_err().contains("already been reopened"));
        assert_eq!(lanes.load(&rec.key).await.unwrap().0.state, State::Running);
        assert_eq!(close().await.unwrap(), "closed completed");

        let (_, rev) = lanes.load(&rec.key).await.unwrap();
        next.run_id = "later".into();
        lanes.save(&next, Some(rev), None).await.unwrap();
        let (_starting, cancel) = lanes.starts.enter(&rec.key, &next.run_id).unwrap();
        let replay = tokio::time::timeout(Duration::from_secs(5), close())
            .await
            .unwrap();
        assert!(replay.unwrap_err().contains("once per owner message"));
        assert!(!*cancel.borrow());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn input_accepted_during_proof_prevents_close_and_another_check() {
        use crate::host::inbox::Message;
        use crate::host::testing::{Fake, spec};

        let (store, _writer, dir) = crate::store::tests::open_temp("lane-proof-input");
        let (lanes, mut rec) = super::super::tests::registration_lane(store, &dir).await;
        let fake = Fake::start();
        let (session, _) = fake.bind(spec("handle", None)).await.unwrap();
        rec.session_id = Some(fake.session_id());
        let command = "echo checked >> proof; until test -f release; do sleep 0.01; done";
        rec.checks = crate::lanes::checks::parse(&serde_json::json!([
            {"kind": "command", "argv": ["sh", "-c", command], "timeout": 5}
        ]))
        .unwrap();
        let (_, rev) = lanes.load(&rec.key).await.unwrap();
        lanes.save(&rec, Some(rev), None).await.unwrap();
        lanes.live_map().insert(rec.key.clone(), session);

        let proof = dir.join("proof");
        let close = || lanes.close(&rec.key, "done", None);
        let mut first = std::pin::pin!(close());
        while !proof.exists() {
            tokio::select! {
                result = &mut first => panic!("close before proof: {result:?}"),
                () = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
        lanes
            .mailbox(&rec.key)
            .admit(&Message {
                sender: LEAD.into(),
                text: "check one more thing".into(),
                urgent: true,
                owner: false,
                identity: None,
                request_id: None,
            })
            .await
            .unwrap();
        std::fs::write(dir.join("release"), "").unwrap();
        assert!(first.await.unwrap_err().contains("undelivered"));
        assert!(close().await.unwrap_err().contains("undelivered"));

        let (mut pending, rev) = lanes.load(&rec.key).await.unwrap();
        assert_eq!(pending.state, State::Running);
        pending.checks.push(crate::lanes::checks::Signal::Owner {
            text: "Review the result".into(),
        });
        lanes.save(&pending, Some(rev), None).await.unwrap();
        let why = close().await.unwrap_err();
        assert!(why.contains("the owner confirms this work (Review the result)"));
        assert_eq!(std::fs::read_to_string(proof).unwrap(), "checked\n");
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_lane_confirms_a_silent_write_after_an_empty_beat() {
        use crate::host::inbox::{Message, ReceiptState};
        use crate::host::testing::{Fake, spec};
        use serde_json::json;

        let (store, _writer, dir) = crate::store::tests::open_temp("lane-silent-write");
        let (lanes, rec) = super::super::tests::registration_lane(store, &dir).await;
        let mailbox = lanes.mailbox(&rec.key);
        let fake = Fake::start();
        let (session, _) = fake.bind(spec("handle", None)).await.unwrap();
        let events = session.binding_events().unwrap();
        let inbox = lanes.inboxes.gate(&rec.key);
        let watch =
            tokio::spawn(Arc::clone(&lanes).watch(rec.key, Arc::clone(&session), events, inbox));
        // Let the watch find an empty inbox and stop its confirmation timer.
        tokio::time::sleep(CONFIRM_BEAT * 2).await;

        // Acknowledge the prompt without agent_start, message_end or settlement.
        fake.set(|s| s.before_reply.push(json!({"type": "turn_start"})));
        let message = Message {
            sender: "owner".into(),
            text: "continue the work".into(),
            urgent: true,
            owner: true,
            identity: None,
            request_id: None,
        };
        let (_, id, _) = lanes
            .inboxes
            .deliver(&mailbox, &message, Some(&*session))
            .await
            .unwrap();
        let id = id.unwrap();
        assert_eq!(mailbox.receipt(None, id).await.state, ReceiptState::Sent);
        let prompt = fake.seen("prompt").pop().unwrap();
        let entry = json!({
            "type": "message", "message": {"role": "user", "content": prompt["message"]}
        });
        std::fs::write(fake.file(), format!("{entry}\n")).unwrap();

        tokio::time::sleep(CONFIRM_BEAT * 2).await;
        session.close(false).await.unwrap();
        watch.await.unwrap();
        assert_eq!(
            mailbox.receipt(None, id).await.state,
            ReceiptState::Delivered
        );
        assert_eq!(fake.seen("prompt").len(), 1);
    }

    #[tokio::test]
    async fn late_workflow_receipts_settle_on_lane_activity_and_close_without_replay() {
        use crate::host::inbox::{ReceiptState, batch_text, workflow_sender};
        use crate::host::testing::{Fake, spec};
        use crate::host::{Workflow, headless};
        use serde_json::json;

        let (store, _writer, dir) = crate::store::tests::open_temp("lane-late-receipts");
        let (lanes, mut rec) = super::super::tests::registration_lane(store, &dir).await;
        let fake = Fake::start();
        let (session, _) = fake.bind(spec("handle", None)).await.unwrap();
        let (_, rev) = lanes.load(&rec.key).await.unwrap();
        rec.session_id = Some(fake.session_id());
        rec.session_file = Some(fake.file().display().to_string());
        rec.checks.clear();
        rec.doubt = Some("unconfirmed; delivery first".into());
        lanes.save(&rec, Some(rev), None).await.unwrap();
        lanes
            .live_map()
            .insert(rec.key.clone(), Arc::clone(&session));

        let original = dir.join("original.jsonl");
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        let workflow = Workflow::Superstack;
        let sender = workflow_sender(workflow);
        let batch = |id| batch_text(id, &[(&sender, 0, "kickoff")]);
        for (row, id) in [(1, "first"), (2, "second")] {
            db.execute(
                "INSERT INTO deliveries (id, target, handle, session_id, session_file, kind, text,
                                         state, created_ms, sent_ms) VALUES
                 (?1, 'workflow:registration', 'h', 's', ?2, 'wake', ?3, 'in_doubt', 1, 1)",
                rusqlite::params![id, original.to_str().unwrap(), batch(id)],
            )
            .unwrap();
            db.execute(
                "INSERT INTO inbox (id, target, sender, text, urgent, owner, state, delivery_id,
                                    created_ms, updated_ms) VALUES
                 (?1, 'workflow:registration', ?2, 'kickoff', 1, 0, 'in_doubt', ?3, 1, 1)",
                rusqlite::params![row, sender, id],
            )
            .unwrap();
        }
        let entry =
            |text: String| json!({"type":"message","message":{"role":"user","content":text}});
        let first = entry(headless::workflow_prompt(workflow, &batch("first")));
        let second = entry(headless::workflow_prompt(workflow, &batch("second")));
        let quote = entry(format!("earlier input:\n{}", batch("second")));
        std::fs::write(fake.file(), format!("{second}\n")).unwrap();
        let mailbox = lanes.mailbox(&rec.key);
        let quiet = |watched| {
            let (tx, events) = tokio::sync::broadcast::channel(1);
            tx.send((0, SessionEvent::Quiet)).unwrap();
            let gate = lanes.inboxes.gate(&rec.key);
            Arc::clone(&lanes).watch(rec.key.clone(), watched, events, gate)
        };
        quiet(Arc::clone(&session)).await;
        assert_eq!(mailbox.in_doubt_count().await.unwrap(), 2);
        std::fs::write(&original, format!("{first}\n{quote}\n")).unwrap();
        let old = Fake::start();
        let (stale, _) = old.bind(spec("old", None)).await.unwrap();
        quiet(Arc::clone(&stale)).await;
        assert_eq!(mailbox.in_doubt_count().await.unwrap(), 2);
        stale.close(false).await.unwrap();
        quiet(Arc::clone(&session)).await;
        let delivered = mailbox.receipt(None, 1).await;
        assert_eq!(delivered.state, ReceiptState::Delivered);
        assert_eq!(delivered.delivery_id.as_deref(), Some("first"));
        let (mut active, rev) = lanes.load(&rec.key).await.unwrap();
        assert!(active.doubt.is_none());
        assert_eq!(mailbox.receipt(None, 2).await.state, ReceiptState::InDoubt);

        // A committed mailbox proof but failed lane save leaves no new marker
        // for that delivery. The next check still retires its saved reason.
        active.doubt.clone_from(&rec.doubt);
        lanes.save(&active, Some(rev), None).await.unwrap();
        quiet(session).await;
        assert!(lanes.load(&rec.key).await.unwrap().0.doubt.is_none());

        active.doubt = Some("unconfirmed; delivery second".into());
        lanes.save(&active, Some(rev), None).await.unwrap();
        std::fs::write(&original, format!("{first}\n{quote}\n{second}\n")).unwrap();
        assert_eq!(
            lanes.close(&rec.key, "done", None).await.unwrap(),
            "closed completed"
        );
        let (closed, _) = lanes.load(&rec.key).await.unwrap();
        assert!(closed.doubt.is_none());
        assert!(!closed.receipt.iter().any(|line| line.contains("in doubt")));
        assert_eq!(mailbox.receipt(None, 1).await, delivered);
        assert_eq!(
            mailbox.receipt(None, 2).await.state,
            ReceiptState::Delivered
        );
        assert_eq!(fake.seen("prompt"), [] as [serde_json::Value; 0]);
        assert_eq!(old.seen("prompt"), [] as [serde_json::Value; 0]);
    }

    /// A turn's last assistant words come out once, at its end; a turn that goes on, a user's
    /// message, a tool-call-only message, a silent turn and words outside a turn give nothing.
    #[test]
    fn a_turn_gives_its_last_words_once_at_its_end() {
        let mut spoken = Spoken::new(10);
        assert_eq!(spoken.follow(&said("assistant", "before any turn")), None);
        assert_eq!(spoken.follow(&ended(20)), None);
        assert_eq!(spoken.follow(&SessionEvent::TurnStarted), None);
        assert_eq!(spoken.follow(&said("assistant", "first")), None);
        assert_eq!(spoken.follow(&said("assistant", "last")), None);
        assert_eq!(spoken.follow(&said("user", "a steer")), None);
        assert_eq!(
            spoken.follow(&said("assistant", "  ")),
            None,
            "tool calls only"
        );
        let going_on = SessionEvent::TurnEnded {
            will_continue: true,
            awaiting: false,
            at_ms: 30,
        };
        assert_eq!(spoken.follow(&going_on), None);
        let turn = spoken.follow(&SessionEvent::Quiet).unwrap();
        assert_eq!((turn.after, turn.until), (20, 30));
        assert_eq!(turn.words, "last");
        assert_eq!(spoken.follow(&ended(40)), None, "once");
        spoken.follow(&SessionEvent::TurnStarted);
        assert_eq!(spoken.follow(&ended(50)), None, "a silent turn");
        spoken.follow(&SessionEvent::TurnStarted);
        spoken.follow(&said("assistant", "waiting on a job"));
        let awaiting = SessionEvent::TurnEnded {
            will_continue: true,
            awaiting: true,
            at_ms: 60,
        };
        let turn = spoken.follow(&awaiting).unwrap();
        assert_eq!((turn.after, turn.until), (50, 60));
        assert_eq!(turn.words, "waiting on a job");
    }

    #[test]
    fn a_failed_turn_cannot_publish_earlier_words_as_its_answer() {
        let mut spoken = Spoken::new(10);
        spoken.follow(&SessionEvent::TurnStarted);
        spoken.follow(&said("assistant", "still working"));
        spoken.follow(&SessionEvent::TurnFailed {
            message: "model stopped".into(),
            inputs: vec![],
            filtered: false,
        });
        assert_eq!(spoken.follow(&ended(20)), None);
        assert_eq!(spoken.follow(&SessionEvent::Quiet), None);
        spoken.follow(&SessionEvent::TurnStarted);
        spoken.follow(&said("assistant", "recovered"));
        assert_eq!(spoken.follow(&ended(30)).unwrap().words, "recovered");
    }

    /// A turn's window runs from the previous end the session read to its own, so a report made
    /// before the watch read the turn's start still belongs to it, and one made in the next turn,
    /// read before this turn's post is decided, does not.
    #[test]
    fn a_turn_window_does_not_depend_on_when_the_watch_reads_it() {
        let mut spoken = Spoken::new(100);
        spoken.follow(&ended(200));
        // The session started and reported before the watch read the start: the window still
        // begins at the previous end, not when the watch read the start.
        spoken.follow(&SessionEvent::TurnStarted);
        spoken.follow(&said("assistant", "done"));
        let turn = spoken.follow(&ended(300)).unwrap();
        assert_eq!((turn.after, turn.until), (200, 300));
        spoken.follow(&SessionEvent::TurnStarted);
        spoken.follow(&said("assistant", "next"));
        let next = spoken.follow(&ended(400)).unwrap();
        assert_eq!((next.after, next.until), (300, 400));
    }

    /// The goal changes `op` the session asked OMP for (a readback is no change).
    fn changes(fake: &crate::host::testing::Fake, op: &str) -> usize {
        fake.seen("goal")
            .iter()
            .filter(|command| command["op"] == op)
            .count()
    }

    /// OMP refuses a goal change until it has restored a resumed session's goal, while the
    /// readback already shows the goal in the state the change acts on: the change is tried again
    /// until it takes.
    #[tokio::test]
    async fn a_goal_refusal_the_readback_contradicts_is_retried() {
        use crate::host::testing::{Fake, spec};
        let fake = Fake::start();
        fake.set(|s| {
            s.goal = Some("paused");
            s.goal_refusals = ["There is no paused goal to resume."; 2].into();
        });
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        assert_eq!(
            goal_to(&*session, "resume", &GOING).await,
            Ok(GoalStatus::Active)
        );
        assert_eq!(changes(&fake, "resume"), 3);
    }

    /// A busy response from OMP (not the local session guard) leaves the goal paused.
    /// Read it before sending the next resume.
    #[tokio::test]
    async fn a_busy_first_resume_from_omp_is_read_back_before_retry() {
        use crate::host::testing::{Fake, spec};
        let fake = Fake::start();
        fake.set(|s| {
            s.goal = Some("paused");
            s.goal_refusals = ["busy: another change is in flight"].into();
        });
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        let reads = fake.seen("get_state").len();
        fake.set(|s| s.hold_states = true);
        let resume = tokio::spawn(async move { goal_to(&*session, "resume", &GOING).await });
        fake.wait_seen("get_state", reads + 1).await;
        assert_eq!(
            changes(&fake, "resume"),
            1,
            "retried before reading the goal"
        );
        fake.set(|s| s.hold_states = false);
        fake.release_states();
        assert_eq!(resume.await.unwrap(), Ok(GoalStatus::Active));
        assert_eq!(changes(&fake, "resume"), 2);
    }

    /// After contention, check what the other operation left before attempting another resume.
    #[tokio::test]
    async fn a_goal_resume_waits_for_a_busy_session_before_deciding() {
        use crate::host::testing::{Fake, spec};
        for (settled, resumes) in [("paused", 1), ("active", 0), ("budget-limited", 0)] {
            let fake = Fake::start();
            fake.set(|s| s.goal = Some("paused"));
            let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
            let reads = fake.seen("get_state").len();
            fake.set(|s| s.hold_states = true);
            let reader = Arc::clone(&session);
            let pending = tokio::spawn(async move { reader.goal("get", None).await });
            fake.wait_seen("get_state", reads + 1).await;

            let resume = goal_to(&*session, "resume", &GOING);
            tokio::pin!(resume);
            // The first attempt meets a real mutation guard, not a fabricated error string.
            tokio::select! {
                biased;
                early = &mut resume => panic!("resume returned while the session was busy: {early:?}"),
                () = tokio::task::yield_now() => {}
            }
            fake.set(|s| {
                s.goal = Some(settled);
                s.hold_states = false;
            });
            fake.release_states();
            pending.await.unwrap().unwrap();
            let outcome = resume.await;
            if settled == "budget-limited" {
                assert!(outcome.is_err(), "{outcome:?}");
            } else {
                assert_eq!(outcome, Ok(GoalStatus::Active));
            }
            assert_eq!(changes(&fake, "resume"), resumes);
        }
    }

    /// A refusal the readback does not contradict is final, and the error says why OMP refused.
    #[tokio::test]
    async fn a_goal_refusal_the_readback_agrees_with_is_final_and_named() {
        use crate::host::testing::{Fake, spec};
        let fake = Fake::start();
        fake.set(|s| {
            s.goal = Some("paused");
            s.goal_refusals = ["There is no paused goal to resume."].into();
        });
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        // A pause acts on an active goal; this one reads paused, so nothing is retried.
        let refused = goal_to(&*session, "pause", &[GoalStatus::Active])
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            "the goal reads back paused (pause refused: There is no paused goal to resume.)"
        );
        assert_eq!(changes(&fake, "pause"), 1);
    }
}
