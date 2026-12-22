//! Work-session lifecycle: stop while preserving the conversation, crash-safe completion,
//! reopening the exact session file, and detecting a process exit.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::Lanes;
use super::proof::{Standing, owner_items};
use super::record::{Intent, Record, State, Watch};
use crate::host::dialogs::GoalStatus;
use crate::host::inbox::LEAD;
use crate::host::{Control, Runtime, SessionEvent, Snapshot, Status};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::store::host::InboxRow;
use crate::store::lanes::Revision;
use crate::sys::now_ms;

/// How often a lane's unconfirmed batch is checked against its session file.
const CONFIRM_BEAT: Duration = Duration::from_secs(5);
/// Startup supervision bounds attempts until binding. Don't start another episode for a
/// replacement that bound successfully but immediately died again.
const STABLE_AFTER_EXIT: Duration = Duration::from_secs(60);
/// As for the lead, no sixth automatic replacement in ten minutes.
const RESTART_WINDOW: Duration = Duration::from_mins(10);
const RESTART_LIMIT: usize = 5;

/// Carried from one death watch to its replacement, not shared by other runs or lanes.
#[derive(Default)]
pub(super) struct Restarts(Vec<tokio::time::Instant>);

impl Restarts {
    fn bound(&mut self, at: tokio::time::Instant) {
        self.0.push(at);
    }

    fn hold(&mut self, now: tokio::time::Instant) -> Option<&'static str> {
        self.0.retain(|at| now.duration_since(*at) < RESTART_WINDOW);
        if self
            .0
            .last()
            .is_some_and(|at| now.duration_since(*at) < STABLE_AFTER_EXIT)
        {
            Some("process exited again within a minute; explicit reopen required")
        } else if self.0.len() >= RESTART_LIMIT {
            Some("five automatic restarts within ten minutes; explicit reopen required")
        } else {
            None
        }
    }
}

/// The alert when a held lane starts a turn by itself.
const HELD_ACTIVE: &str = "a held work session started a turn; it stays held until you continue it";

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
async fn idle_after_readback<S: Control>(session: &S) -> bool {
    let mut states = session.states();
    let fresh = tokio::time::timeout(
        crate::omp::rpc::RESPONSE_TIMEOUT,
        states.wait_for(|s| s.fresh || s.stop.is_some()),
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
    /// The followed turn's last words so far.
    words: Option<(String, Option<crate::host::AssistantMessage>)>,
}

impl Spoken {
    fn new(since: i64) -> Self {
        Self {
            since,
            ended: since,
            following: false,
            words: None,
        }
    }

    /// Follows a session event; at the end of a turn that said something, once, that turn.
    fn follow(&mut self, event: &SessionEvent) -> Option<Turn> {
        let until = match event {
            SessionEvent::TurnStarted => {
                self.following = true;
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
                self.words = None;
                return None;
            }
            SessionEvent::TurnEnded { at_ms, .. } => {
                self.ended = *at_ms;
                *at_ms
            }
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
async fn goal_to<S: Control>(
    session: &S,
    op: &str,
    ok: &[GoalStatus],
) -> Result<GoalStatus, String> {
    goal_to_unless(session, op, ok, || false).await
}

pub(super) async fn goal_to_unless<S: Control>(
    session: &S,
    op: &str,
    ok: &[GoalStatus],
    cancelled: impl Fn() -> bool,
) -> Result<GoalStatus, String> {
    let from = match op {
        "pause" => Some(GoalStatus::Active),
        "resume" => Some(GoalStatus::Paused),
        _ => None,
    };
    let until = tokio::time::Instant::now() + GOAL_SETTLE;
    loop {
        // A stop may be waiting for this turn while the restored goal settles.
        if cancelled() {
            return Err("interrupted by a lane action".into());
        }
        let (goal, refused) = match session.goal(op, None).await {
            Ok(g) => (g, None),
            // A lost reply or failed readback is not a refusal. The change may already
            // have run, even if a later read shows the original state again.
            Err(why) if why.starts_with(crate::host::GOAL_UNCONFIRMED) => return Err(why),
            Err(why) => {
                // The same in-flight change can keep the readback out too. Wait to read what
                // it left; never reissue a mutation merely because its readback was busy.
                let goal = loop {
                    if cancelled() {
                        return Err("interrupted by a lane action".into());
                    }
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

/// Whether a message is one a waiting lane waits for: the owner's, or the lead's own (`lane.send`,
/// an objection). Hub notices and reminders carry an identity and resume nothing (OPC-34).
pub(super) fn is_answer(sender: &str, urgent: bool, owner: bool, identity: Option<&str>) -> bool {
    owner
        || (urgent
            && (sender == LEAD || crate::host::inbox::sender_workflow(sender).is_some())
            && identity.is_none())
}

/// A pending inbox row that [`is_answer`].
pub(super) fn answers(row: &InboxRow) -> bool {
    row.state == "pending" && is_answer(&row.sender, row.urgent, row.owner, row.identity.as_deref())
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
    /// Only an owner/lead answer resumes an eligible goal, never a notice or reminder.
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
        if !paused()
            || (!incoming
                && !self
                    .mailbox(key)
                    .list()
                    .await
                    .is_ok_and(|rows| rows.iter().any(|(_, row)| answers(row))))
        {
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
            || rec.pending_reopen.is_some()
            || rec.runtime != crate::config::session::RuntimeKind::Headless
            || !paused()
        {
            return;
        }
        match goal_to_unless(session, "resume", &GOING, || self.starts.interrupted(key)).await {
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
            Err(e) => {
                crate::log::warn(
                    "the lane's own paused goal was not resumed",
                    &[("lane", &key), ("error", &e)],
                );
            }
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
        let (before, _) = self.load(key).await?;
        if run.is_some_and(|run| run != before.run_id) {
            return Err("this button belongs to an earlier run".into());
        }
        let _cancel = self.starts.cancel(key, Some(&before.run_id));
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
            lesson: None,
        });
        rec.prev = Some(rec.state);
        rec.state = State::Held;
        rec.pending_reopen = None;
        let rev = self
            .save(&rec, Some(rev), Some(format!("stop requested: {reason}")))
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
        let _cancel = self.starts.cancel(key, None);
        self.starts.wait(Some(key)).await;
        let _turn = self.turn(key).await?;
        let (rec, rev) = self.load(key).await?;
        if rec.intent.is_some() {
            return self.finish_close(rec, rev).await;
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
        if let Some(word) = owner {
            crate::hub::owner::once(&self.env.store, &word, &format!("lane.close:{key}")).await?;
            let note = format!("{note}; owner {}: {}", word.tag(), word.text);
            return self
                .commit_close(
                    rec,
                    rev,
                    &note,
                    vec![
                        "closed on the owner's word; unsent work and completion checks waived"
                            .into(),
                    ],
                )
                .await;
        }
        // A submission's proof stands once recorded: its checks are not run again, since one that
        // passed may not pass after the work went on (a merged pull request, a deploy).
        let results = match rec.standing() {
            Standing::Owner(results) => {
                return Err(format!(
                    "not closed: the checks passed and the owner's confirmation is pending ({}); \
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
                let mut results = results.to_vec();
                results.extend(self.unsent_items(&rec).await);
                results
            }
            Standing::Open => self.proof_results(&rec).await,
        };
        if results.iter().any(|item| !item.pass && !item.owner) {
            return Err(format!(
                "not closed: {}",
                super::proof::lines(&results).join("; ")
            ));
        }
        if results.iter().any(|item| !item.pass) {
            return Err(format!(
                "not closed: the owner confirms this work ({}); submit it for his confirmation, \
                 or close on his message",
                owner_items(&results)
            ));
        }
        if !self.ready_to_close(&rec).await {
            return Err(
                "not closed: messages are undelivered or the work session is busy; try again"
                    .into(),
            );
        }
        self.commit_close(rec, rev, note, super::proof::lines(&results))
            .await
    }

    /// Records the close intent before stopping the session or touching its worktrees.
    pub(super) async fn commit_close(
        &self,
        mut rec: Record,
        rev: Revision,
        note: &str,
        lines: Vec<String>,
    ) -> Result<String, String> {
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
            lesson: None,
            quiescence: crate::host::startup::Cleanup::Unknown,
        });
        rec.prev = Some(rec.state);
        rec.state = State::Closing;
        let rev = self
            .save(&rec, Some(rev), Some(format!("close intent: {note}")))
            .await?;
        self.finish_close(rec, rev).await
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

    /// The close steps after the intent, each recorded; a crash resumes from the step reached
    /// (LANE req. 51, 58-62).
    pub(super) async fn finish_close(
        &self,
        mut rec: Record,
        mut rev: Revision,
    ) -> Result<String, String> {
        let Some(mut intent) = rec.intent.clone() else {
            return Err("no recorded intent".into());
        };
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
        }
        if intent.step == "hook" {
            if rec.empty_workspace.is_some() {
                intent
                    .receipt
                    .push(format!("empty workspace {} kept", rec.cwd));
            } else if intent.outcome == "completed" {
                intent.receipt.extend(self.remove_worktrees(&mut rec).await);
            }
            if let Some(doubt) = self.delivery_doubt(&rec).await {
                intent.receipt.push(doubt);
            }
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
        rec.outcome = Some(intent.outcome.clone());
        rec.closed_ms = Some(now_ms());
        rec.receipt = intent.receipt.clone();
        rec.intent = None;
        rec.prev = None;
        // The thread shows the end while the close is still recorded: a hub that stops in between
        // finishes the close again at its start, and sets the same tag again.
        self.status_word(&rec).await;
        self.save(
            &rec,
            Some(rev),
            Some(format!("closed {}: {}", intent.outcome, intent.note)),
        )
        .await?;
        self.spend
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&rec.key);
        self.emit(
            Emit::new(
                EventKind::WorkEnded,
                Severity::Info,
                rec.desk_draft.is_none(),
                &rec.key,
            )
            .with("lane", &rec.key)
            .with(
                "reason",
                if intent.outcome == "completed" {
                    "finished"
                } else {
                    "stopped"
                },
            ),
        );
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

    /// Whether OMP shows the session's lease free, on the lane's machine; `None` when unknown.
    pub(super) async fn lease_free(&self, worker: Option<&str>, id: &str) -> Option<bool> {
        if let Some(worker) = worker {
            return Self::lease_free_on(worker, id).await;
        }
        let path = self.env.omp.path()?;
        crate::omp::usage::lease(&path, &[id]).await.ok()?.free(id)
    }

    /// Follows one lane session: lost on an exit not asked for (LANE req. 67), the held-lane turn
    /// notice once per active stretch (LANE req. 47), inbox flushes at turn end, shortly after a user
    /// message and on a beat while a written batch is unconfirmed, oversight wakes, and the lane's
    /// last words of a turn that made no report go to its thread ([`Lanes::turn_words`]).
    pub(super) fn watch(
        self: Arc<Self>,
        rec: &Record,
        session: Arc<R::Session>,
        mut restarts: Option<Restarts>,
    ) {
        if let Some(restarts) = &mut restarts {
            restarts.bound(tokio::time::Instant::now());
        }
        let run = rec
            .pending_reopen
            .as_ref()
            .and_then(super::reopen::Pending::starting_run)
            .unwrap_or(&rec.run_id);
        let binding = (rec.key.clone(), run.to_string());
        crate::sys::spawn_detached(self.follow(binding, session, restarts.unwrap_or_default()));
    }

    #[allow(clippy::too_many_lines)]
    async fn follow(
        self: Arc<Self>,
        (key, run): (String, String),
        session: Arc<R::Session>,
        restarts: Restarts,
    ) {
        let mut events = session.subscribe();
        let mut states = session.states();
        // Subscribe first. `alive` takes the actor lock, so even a stop emitted just before
        // subscription has published its snapshot by the time we inspect it.
        if !session.alive()
            && let Some(record) = &session.snapshot().stop
        {
            Box::pin(self.lost(&key, &run, &session, record, restarts)).await;
            return;
        }
        let mut fresh = states.borrow_and_update().fresh;
        // A batch behind a busy turn waits past its turn end (PATCH-01 rule 10) with no event to
        // come; the beat finds its entry, or its doubt, in time. It runs only while a batch is
        // unconfirmed: a beat that finds none stops, and the session's next event arms it again
        // (the first beat also covers a batch written before this watch began).
        let mut beat = std::pin::pin!(tokio::time::sleep(CONFIRM_BEAT));
        let mut armed = true;
        let mut rechecks = crate::host::inbox::Rechecks::default();
        let mut spoken = Spoken::new(now_ms());
        loop {
            let got = tokio::select! {
                got = events.recv() => got,
                changed = states.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let snap = Arc::clone(&states.borrow_and_update());
                    if !std::mem::replace(&mut fresh, snap.fresh)
                        && snap.fresh && snap.takes_input() && snap.quota_blocked.is_none()
                        && snap.runtime == "headless"
                        && self.mailbox(&key).waking_pending().await
                    {
                        self.flush_after_refresh(&key, &session).await;
                    }
                    continue;
                }
                () = &mut beat, if armed => {
                    armed = self.mailbox(&key).unconfirmed().await;
                    if armed {
                        self.flush_inbox(&key, &session, false).await;
                        beat.as_mut().reset(tokio::time::Instant::now() + CONFIRM_BEAT);
                    }
                    continue;
                }
                // The batch a user-message event announced, checked again shortly after it.
                () = rechecks.due() => {
                    if self.mailbox(&key).unconfirmed().await {
                        self.flush_inbox(&key, &session, false).await;
                    }
                    continue;
                }
            };
            if !armed {
                armed = true;
                beat.as_mut()
                    .reset(tokio::time::Instant::now() + CONFIRM_BEAT);
            }
            let event = match got {
                Ok((_, e)) => e,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            rechecks.follow(&event);
            if let Some(turn) = spoken.follow(&event) {
                let (lanes, key) = (Arc::clone(&self), key.clone());
                crate::sys::spawn_detached(async move { lanes.turn_words(&key, turn).await });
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
                    let idle = idle_after_readback(&*session).await;
                    fresh = states.borrow_and_update().fresh;
                    if idle {
                        self.keep_if(&key, |r| {
                            std::mem::replace(&mut r.watch.active_noticed, false)
                        })
                        .await;
                    }
                    self.flush_inbox(&key, &session, false).await;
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
                    self.flush_inbox(&key, &session, false).await;
                }
                SessionEvent::Stopped { record } => {
                    Box::pin(self.lost(&key, &run, &session, &record, restarts)).await;
                    return;
                }
                _ => {}
            }
        }
    }

    /// A successful readback after a stale interval has no turn event. Only the edge can
    /// wake a pending batch: the flush itself also asks OMP for fresh state.
    pub(super) async fn flush_after_refresh(&self, key: &str, session: &Arc<R::Session>) {
        let Ok(_turn) = self.turn(key).await else {
            return;
        };
        let Ok((rec, _)) = self.load(key).await else {
            return;
        };
        let snap = session.snapshot();
        if !self.starts.interrupted(key)
            && self.session(key).is_some_and(|s| Arc::ptr_eq(&s, session))
            && matches!(rec.state, State::Running | State::Rejected | State::Claimed)
            && rec.worker.is_none()
            && rec.intent.is_none()
            && rec.pending_reopen.is_none()
            && rec.lost.is_none()
            && rec.session_id == snap.session_id
            && snap.fresh
            && snap.takes_input()
            && snap.quota_blocked.is_none()
        {
            self.flush_inbox(key, session, true).await;
        }
    }

    async fn lost(
        self: &Arc<Self>,
        key: &str,
        run: &str,
        session: &Arc<R::Session>,
        stopped: &crate::host::StopRecord,
        mut restarts: Restarts,
    ) {
        // A watch processing earlier events can receive Stopped well after the actual exit.
        let now = tokio::time::Instant::now();
        let lag = u64::try_from(now_ms().saturating_sub(stopped.at_ms)).unwrap_or(0);
        let limit = restarts.hold(now.checked_sub(Duration::from_millis(lag)).unwrap_or(now));
        // A fresh start may still be confirming its kickoff outside the lane turn. Unlike
        // an RPC caller, this watch cannot time out and abandon its only exit notification.
        self.starts.wait(Some(key)).await;
        let _turn = super::turn_lock(&self.turns, key).lock_owned().await;
        let Ok((mut rec, rev)) = self.load(key).await else {
            return;
        };
        // An exit the hub asked for (close, park) or of an earlier run is no death.
        let current = self
            .live_map()
            .get(key)
            .is_some_and(|s| Arc::ptr_eq(s, session));
        if rec.intent.is_some()
            || !rec.open()
            || !current
            || self.starts.stopping.load(Ordering::Acquire)
        {
            return;
        }
        let why = stopped.detail.as_ref().map_or_else(
            || stopped.how.clone(),
            |detail| format!("{} ({detail})", stopped.how),
        );
        let mut reason = "process gone";
        let mut restart = None;
        let mut notes = Vec::new();
        if super::recovery::local_running(&rec) {
            reason = "process gone; inspect the work session before reopening";
            // The actor emits Stopped under its lock just before it publishes the final view.
            if let Some(hold) = limit {
                reason = hold;
            } else if rec.doubt.is_some() {
                reason = "delivery in doubt; explicit reopen required";
            } else if rec.lost.is_none()
                && rec.run_id == run
                && rec.start_note.is_none()
                && stopped.cleanup == crate::host::startup::Cleanup::LocalReaped
                && stopped.how == "exited"
                && rec.session_id == stopped.session_id
                && !session.alive()
            {
                let snap = session.snapshot();
                if let Some(hold) = exit_hold(&snap) {
                    reason = hold;
                } else if let Some(goal) = restart_goal(&rec, &snap)
                    && matches!(self.recovery_hold(&rec).await, Ok(None))
                    && let Ok(source) = self.reopen_source(&rec, None).await
                {
                    let (settled, checked) = self.delivery_settled(key).await;
                    notes = checked;
                    if settled {
                        restart = Some((goal, source));
                    } else {
                        reason = "delivery not confirmed; explicit reopen required";
                    }
                }
            }
            // Persist *every* refusal with the exit. Running/lost alone authorizes a
            // startup resume, even when the dead writer left an uncertain delivery.
            if restart.is_none() {
                super::cleanup::hold_failed(&mut rec, reason);
            }
        }
        // Cleanup evidence belongs to the attempt, not just to the lane key.
        if rec.handle.as_deref() == Some(session.snapshot().handle.as_str()) {
            rec.startup_cleanup = Some(stopped.cleanup);
        }
        if rec.state != State::Held || rec.lost.is_none() {
            rec.lost = Some(why.clone());
        }
        let saved = self
            .save(&rec, Some(rev), Some(format!("lost: {why}")))
            .await;
        // Keep the dead entry visible to shutdown until the exit decision is durable.
        self.drop_session(key);
        // In-doubt notices can themselves revise the lane. Record the hold first.
        self.noted(key, notes, true).await;
        if self.starts.interrupted(key) {
            return;
        }
        if let Some((goal, source)) = restart
            && let Ok(rev) = saved
        {
            let cause = super::recovery::Resume::AfterExit(goal, restarts);
            let _ = self.recover_existing(key, rec, rev, source, cause).await;
            return;
        }
        self.process_gone(key, reason);
        // A worker lane comes back by itself once its worker answers (docs/design/workers.md 2.4).
        if let Some(worker) = rec.worker.clone() {
            self.worker_note(&rec, &worker, false).await;
            self.nudge.notify_one();
        }
    }

    /// Serialize with deliveries that were finishing as the child exited. With no live writer
    /// a flush can confirm a final transcript entry but cannot send or resend anything.
    async fn delivery_settled(&self, key: &str) -> (bool, Vec<super::Note>) {
        let mailbox = self.mailbox(key);
        let Ok(notes) = self.inboxes.flush::<R::Session>(&mailbox, None).await else {
            return (false, Vec::new());
        };
        let target = mailbox.target;
        let settled = self
            .env
            .store
            .read(move |r| {
                Ok(!r.has_sent_deliveries(&target)? && r.inbox_in_doubt_count(&target)? == 0)
            })
            .await
            .unwrap_or(false);
        (settled, notes)
    }

    pub(super) fn process_gone(&self, key: &str, reason: &str) {
        self.emit(
            Emit::new(EventKind::WorkEnded, Severity::Warning, true, key)
                .with("lane", key)
                .with("reason", reason),
        );
    }
}

fn exit_hold(snap: &Snapshot) -> Option<&'static str> {
    if snap.restartable_exit {
        return None;
    }
    if !snap.fresh {
        return Some("process exited without a fresh state readback; explicit reopen required");
    }
    Some(match snap.goal.as_ref().map(|goal| goal.status) {
        Some(GoalStatus::Paused) => "process exited with a paused goal; explicit reopen required",
        Some(GoalStatus::Blocked) => "process exited with a blocked goal; explicit reopen required",
        _ => "process exited without a safe session state; explicit reopen required",
    })
}

/// Only an ordinary local headless exit can authorize a restart, and only for the exact
/// binding that was running. The host retained its safety checks before clearing dialogs.
fn restart_goal(rec: &Record, snap: &Snapshot) -> Option<GoalStatus> {
    if snap.runtime == "headless"
        && rec.handle.as_deref() == Some(snap.handle.as_str())
        && rec.session_id == snap.session_id
        && rec.session_file == snap.session_file
        && rec.cwd == snap.cwd
    {
        return snap.goal.as_ref().map(|goal| goal.status);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restarts_just_over_a_minute_apart_stop_at_five_in_ten_minutes() {
        let first = tokio::time::Instant::now();
        let mut restarts = Restarts::default();
        for n in 0..5 {
            let at = first + Duration::from_secs(61 * n);
            assert_eq!(restarts.hold(at), None);
            restarts.bound(at);
        }
        assert!(restarts.hold(first + Duration::from_secs(305)).is_some());
        // The first binding, but not the next, has now left the rolling window.
        let next = first + Duration::from_secs(600);
        assert_eq!(restarts.hold(next), None);
        restarts.bound(next);
        assert!(restarts.hold(next + Duration::from_secs(60)).is_some());
        assert_eq!(restarts.hold(next + Duration::from_secs(61)), None);
    }

    #[tokio::test]
    async fn a_pending_lane_wake_flushes_on_a_fresh_readback_without_a_turn_end() {
        use crate::host::inbox::{Message, ReceiptState};
        use crate::host::testing::{Fake, spec};

        let (store, _writer, dir) = crate::store::tests::open_temp("lane-stale-wake");
        let (lanes, rec) = crate::lanes::tests::registration_lane(store, &dir).await;
        let fake = Fake::start();
        let mut start = spec("handle", None);
        start.role = crate::host::Role::Lane;
        let (session, bound) = fake.bind(start).await.unwrap();
        lanes
            .keep(&rec.key, |r| {
                r.session_id = Some(bound.session_id);
                r.session_file = Some(bound.file);
            })
            .await;
        lanes
            .live_map()
            .insert(rec.key.clone(), Arc::clone(&session));
        let next_read = fake.seen("get_state").len() + 1;
        fake.set(|s| {
            s.streaming = true;
            s.hold_states = true;
        });
        fake.push(serde_json::json!({"type": "agent_start"}));
        fake.wait_seen("get_state", next_read).await;
        let message = Message {
            sender: "owner".into(),
            text: "arrived while stale".into(),
            urgent: true,
            owner: true,
            identity: None,
            request_id: None,
        };
        let receipt = lanes.hand_off(&rec.key, message).await.unwrap();
        assert_eq!(receipt.state, ReceiptState::Waiting);
        // Subscribe while stale; the readback is the only remaining source of a wake.
        tokio::select! {
            biased;
            () = Arc::clone(&lanes).follow((rec.key, rec.run_id), Arc::clone(&session), Restarts::default()) => {
                panic!("watch ended before delivery");
            }
            command = async {
                fake.set(|s| s.hold_states = false);
                fake.release_states();
                fake.wait_seen("steer", 1).await
            } => assert!(command["message"].as_str().unwrap().contains("arrived while stale")),
        }
        fake.exit();
    }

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

    #[tokio::test]
    async fn a_failed_readback_after_an_accepted_resume_never_repeats_it() {
        use crate::host::testing::{Fake, spec};

        let fake = Fake::start();
        fake.set(|s| s.goal = Some("paused"));
        let (session, _) = fake.bind(spec("h1", None)).await.unwrap();
        let reads = fake.seen("get_state").len();
        fake.set(|s| s.hold_states = true);
        let resume = goal_to(&*session, "resume", &GOING);
        tokio::pin!(resume);
        tokio::select! {
            early = &mut resume => panic!("resume returned before readback: {early:?}"),
            _ = fake.wait_seen("get_state", reads + 1) => {}
        }
        // The session accepted the mutation, then paused itself again. Only the
        // response to the readback failed, not the command that caused it.
        fake.set(|s| {
            assert_eq!(s.goal, Some("active"));
            s.held[0]["success"] = serde_json::json!(false);
            s.goal = Some("paused");
            s.hold_states = false;
        });
        fake.release_states();
        assert!(resume.await.is_err());
        assert_eq!(changes(&fake, "resume"), 1);
        fake.exit();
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
        let before = fake.seen("goal").len();
        assert_eq!(
            goal_to(&*session, "resume", &GOING).await,
            Ok(GoalStatus::Active)
        );
        let commands = fake.seen("goal");
        let operations: Vec<_> = commands[before..]
            .iter()
            .map(|c| c["op"].as_str())
            .collect();
        assert_eq!(operations, [Some("resume"), Some("get"), Some("resume")]);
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
