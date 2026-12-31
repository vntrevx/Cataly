//! Report delivery, turn-end posting, proof settlement and the pass over open work sessions.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::attach;
use super::evidence::{self, Needs, ReportInput};
use super::record::{GoalIdle, Record, State};
use super::recovery::Resume;
use super::{Lanes, Posted};
use crate::config::Language;
use crate::host::dialogs::GoalStatus;
use crate::host::{Control, Runtime};
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::log;
use crate::params as p;
pub(crate) use crate::store::lanes::HELD_FOR_CATALY;
use crate::store::lanes::{LaneDone, LaneWrite, ReportRow};
use crate::sys::{ErrorClass, now_ms};

/// The longest the lane pass sleeps; events and deadlines wake it sooner. It catches what changes
/// without either, such as a queued launch whose worker became ready.
const BACKSTOP: Duration = Duration::from_mins(1);

/// How long an active goal or returned work may sit settled idle before the owner hears it stopped.
const GOAL_IDLE_MS: i64 = 15 * 60 * 1000;

/// Brief retries for a transient hold or event write failure during lane recovery.
const HOLD_RETRIES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// The pass owns at most one recovery per lane, including the wait for its worker and turn.
/// Only the initial attempts contribute to the restart notice; a scheduled retry is later work.
#[derive(Default)]
struct Recoveries {
    /// A nudge can arrive after admission refused but before the task reports the deferral.
    active: HashMap<String, bool>,
    tasks: JoinSet<(String, bool, bool)>,
    initial: usize,
    had_work: bool,
}

impl Recoveries {
    fn start<R: Runtime>(&mut self, lanes: &Arc<Lanes<R>>, key: String, run: String, why: Resume) {
        self.active.insert(key.clone(), false);
        let initial = matches!(why, Resume::Restart { .. });
        self.initial += usize::from(initial);
        let lanes = Arc::clone(lanes);
        self.tasks.spawn(async move {
            // Only local restarts need the hub's first probe. Wait outside the lane turn.
            if matches!(why, Resume::Restart { local: true }) {
                lanes.env.omp.first_probe().await;
            }
            let waiting = Box::pin(lanes.recover_one(&key, &run, why)).await;
            if initial {
                let (this, key) = (Arc::clone(&lanes), key.clone());
                crate::sys::spawn_detached(async move { this.unposted_progress(&key).await });
            }
            (key, initial, waiting)
        });
    }
}

impl<R: Runtime> Lanes<R> {
    /// Stores a lane's message, then tells the lead and posts it to the thread. In a thread that is
    /// Cataly's ([`Lanes::cataly_thread`]) nothing is posted: Cataly hears it and decides.
    pub(super) async fn report(
        self: &Arc<Self>,
        rec: &Record,
        input: &Value,
    ) -> Result<String, String> {
        let r: ReportInput = p::parse::<ReportInput>(input).map_err(|e| format!("report: {e}"))?;
        evidence::check_report(&r)?;
        let uploads = attach::of_report(rec, &r.attach)?;
        let needs = r.needs.map(evidence::Needs::as_str);
        let text = r.text.trim();
        // Only input OMP actually took can be covered, regardless of any report citation.
        let thread_input = self.owner_input(rec, 0, now_ms()).await?.map(|(_, id)| id);
        let cataly = self.cataly_thread(rec).await;
        let relay = if cataly {
            HELD_FOR_CATALY
        } else {
            "not posted"
        };
        let stored = json!({
            "files": [], "calls": [], "attach": uploads, "needs": needs, "thread_input": thread_input
        }).to_string();
        // Keep the old report row readable after a rollback. Its kind is no longer a policy input.
        let kind = "progress".to_string();
        let write = LaneWrite::Report {
            key: rec.key.clone(),
            run_id: rec.run_id.clone(),
            kind: kind.clone(),
            text: text.to_string(),
            summary: None,
            evidence: stored.clone(),
            items: Vec::new(),
            relay: relay.into(),
        };
        let number = match self
            .env
            .store
            .lanes(write)
            .await
            .map_err(|e| e.to_string())?
        {
            LaneDone::Report { number, .. } => number,
            other => return Err(format!("report not stored: {other:?}")),
        };
        let id = format!("{}#{number}", rec.key);
        // In Cataly's thread the report is its only way to the owner, so it wakes Cataly.
        self.emit(report_event(
            rec,
            text,
            number,
            !uploads.is_empty(),
            cataly,
            r.needs,
        ));
        let row = ReportRow {
            key: rec.key.clone(),
            number,
            run_id: rec.run_id.clone(),
            at_ms: now_ms(),
            kind,
            text: text.to_string(),
            summary: None,
            new_items: 0,
            relay: relay.into(),
            evidence: stored,
        };
        let at = row.at_ms;
        let files = match (uploads.len(), cataly) {
            (0, false) => String::new(),
            (n, false) => format!("; {n} file(s) attached for the thread post"),
            (0, true) => "; not posted: Cataly posts in this thread".to_string(),
            (n, true) => {
                format!("; {n} attachment(s) available to Cataly; not posted to the thread")
            }
        };
        if !cataly {
            // The post can outlast the tool's answer deadline (Discord retries, uploads): it goes
            // on its own task after the lane's previous report post, and its outcome lands in the
            // report's relay state (EVR req. 66).
            let (done, posted) = tokio::sync::watch::channel(false);
            let before = self
                .posts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(rec.key.clone(), posted);
            let (lanes, rec, needs) = (Arc::clone(self), rec.clone(), r.needs);
            crate::sys::spawn_detached(async move {
                if let Some(mut before) = before {
                    // A sender dropped without finishing (a panicked post) also lets the next go.
                    let _ = before.wait_for(|finished| *finished).await;
                }
                lanes.relay(&rec, &row, needs, &uploads).await;
                let _ = done.send(true);
            });
        }
        Ok(format!(
            "report {id} recorded at {}{files}",
            crate::jobs::instant_text(at)
        ))
    }

    /// Whether the lane's Discord thread is Cataly's (`[cataly] work_threads = "cataly"`): Cataly
    /// takes the owner's messages there and decides what goes in it, so the hub posts none of the
    /// lane's own text there; Cataly hears it instead.
    /// [`Lanes::cataly_takes`] decides it by the thread's Discord category.
    async fn cataly_thread(&self, rec: &Record) -> bool {
        match rec.discord_thread() {
            Some(thread) => self.cataly_takes(Some(thread)).await,
            None => false,
        }
    }

    /// At hub start: the newest report of the lane's run, when it is a progress report not yet
    /// posted (0.2.10 held one back until the thread was quiet, or a post was cut short), goes to
    /// the thread once, under the post key it always had. When the thread is now Cataly's it is
    /// held, and Cataly hears it as it would a new report there.
    pub(super) async fn unposted_progress(&self, key: &str) {
        let Ok((rec, _)) = self.load(key).await else {
            return;
        };
        if !rec.open() {
            return;
        }
        let (k, run) = (rec.key.clone(), rec.run_id.clone());
        let Ok(last) = self
            .env
            .store
            .read(move |r| r.reports(&k, Some(&run), 1))
            .await
        else {
            return;
        };
        if let Some(row) = last
            .into_iter()
            .find(|r| r.kind == "progress" && r.relay == "not posted")
        {
            let mut stored = serde_json::from_str::<Value>(&row.evidence).unwrap_or_default();
            let needs = stored
                .get_mut("needs")
                .and_then(|v| serde_json::from_value::<Needs>(v.take()).ok());
            let uploads: Vec<String> = stored
                .get_mut("attach")
                .and_then(|v| serde_json::from_value(v.take()).ok())
                .unwrap_or_default();
            if self.cataly_thread(&rec).await {
                self.hold_unposted_progress(&rec, &row, needs, !uploads.is_empty())
                    .await;
            } else {
                self.relay(&rec, &row, needs, &uploads).await;
            }
        }
    }

    /// Retry the original report only; a later run or newer report makes it ineligible.
    async fn hold_unposted_progress(
        &self,
        rec: &Record,
        row: &ReportRow,
        needs: Option<Needs>,
        has_attachments: bool,
    ) {
        let Some(thread) = &rec.thread else {
            return;
        };
        let emit = report_event(rec, &row.text, row.number, has_attachments, true, needs);
        for delay in HOLD_RETRIES.iter().copied().map(Some).chain([None]) {
            // A reload stops the next attempt; an already queued write keeps its route.
            if self.starts.stopping.load(Ordering::Acquire) || !self.cataly_thread(rec).await {
                return;
            }
            let notice = crate::jobs::event::build("hub", emit.clone(), &[], false, &[], now_ms());
            let write = LaneWrite::HoldUnpostedReport {
                key: row.key.clone(),
                run_id: row.run_id.clone(),
                number: row.number,
                thread: thread.clone(),
                notice: Box::new(notice),
            };
            match self.env.store.lanes(write).await {
                Ok(LaneDone::Done) => {
                    self.env.event_stream.wake_after_commit();
                    return;
                }
                Ok(_) => return,
                Err(why) => {
                    let retry = delay.filter(|_| why.class() == ErrorClass::Transient);
                    log::warn(
                        "report not held for Cataly",
                        &[
                            ("lane", &rec.key),
                            ("error", &why),
                            ("again", &retry.is_some()),
                        ],
                    );
                    let Some(retry) = retry else { return };
                    tokio::time::sleep(retry).await;
                }
            }
        }
    }

    fn thread_footer(&self, key: &str, text: &mut Cow<'_, str>) {
        use crate::relay::text::{DISCORD_LIMIT, render_tables, utf16_len};

        // A footer must not turn a single post into two or move its attachments.
        if text.len() > 3 * DISCORD_LIMIT {
            return;
        }
        let Some(session) = self.snapshot(key) else {
            return;
        };
        let Some(footer) = crate::relay::discord::session_footer(&session, &self.cfg().outgoing)
        else {
            return;
        };
        let units = if text.contains('|') {
            utf16_len(&render_tables(text.trim_start()))
        } else {
            utf16_len(text)
        };
        if units + utf16_len(&footer) <= DISCORD_LIMIT {
            text.to_mut().push_str(&footer);
        }
    }

    /// Posts a stored message to its thread at most once.
    async fn relay(&self, rec: &Record, row: &ReportRow, needs: Option<Needs>, uploads: &[String]) {
        let set = |relay: String| LaneWrite::Relay {
            key: row.key.clone(),
            number: row.number,
            relay,
        };
        let Some(thread) = rec
            .thread
            .as_deref()
            .and_then(|t| t.strip_prefix("discord:"))
        else {
            let _ = self.env.store.lanes(set("held: no thread".into())).await;
            return;
        };
        let language = self.cfg().hub.language;
        let (head, mark) = match (language, needs) {
            (Language::Korean, None) => ("작업 세션 소식", ""),
            (Language::Korean, Some(Needs::Owner)) => ("작업 세션 소식", "[소유자 답 필요] "),
            (Language::Korean, Some(Needs::Lead)) => ("작업 세션 소식", "[Cataly 답 필요] "),
            (Language::English, None) => ("Work session update", ""),
            (Language::English, Some(Needs::Owner)) => ("Work session update", "[needs: owner] "),
            (Language::English, Some(Needs::Lead)) => ("Work session update", "[needs: cataly] "),
        };
        let (files, left_out) = attach::load(uploads, language);
        let mut text = Cow::Owned(format!(
            "{head}: {mark}{}{left_out}",
            evidence::thread_lines(&row.text)
        ));
        self.thread_footer(&rec.key, &mut text);
        let seed = format!("lane-report:{}:{}", row.key, row.number);
        let outcome = self.env.threads.post(thread, &text, &seed, &files).await;
        let relay = match &outcome {
            Posted::Confirmed => "posted".to_string(),
            Posted::Rejected(why) => format!("failed: {why}"),
            Posted::Uncertain(why) => format!("uncertain: {why}"),
        };
        if let Err(why) = self.env.store.lanes(set(relay)).await {
            log::warn(
                "report post outcome not recorded",
                &[("lane", &rec.key), ("error", &why)],
            );
        }
        if let Posted::Rejected(why) | Posted::Uncertain(why) = outcome {
            self.alert_home(
                &rec.key,
                "report not posted",
                &format!("report {}#{}: {why}", row.key, row.number),
                false,
            )
            .await;
        }
    }

    /// Which owner batch OMP had taken by this point. Check an outstanding delivery
    /// against the transcript: an RPC steer acknowledgement alone means only queued. Keeping
    /// the delivery ID with the report also distinguishes events in the same millisecond.
    async fn owner_input(
        &self,
        rec: &Record,
        after: i64,
        until: i64,
    ) -> Result<Option<(Option<String>, String)>, String> {
        use crate::omp::transcript::{self, Found};

        let (Some(_), Some(handle)) = (rec.discord_thread(), rec.handle.clone()) else {
            return Ok(None);
        };
        let key = rec.key.clone();
        let candidates = self
            .env
            .store
            .read(move |r| r.lane_owner_input(&key, &handle, after, until))
            .await
            .map_err(|e| e.to_string())?;
        for (room, id, confirmed) in candidates {
            if confirmed {
                return Ok(Some((room, id)));
            }
            let file = rec
                .session_file
                .as_ref()
                .ok_or("missing session file for owner input")?;
            match transcript::search(file.into(), crate::host::inbox::marker(&id))
                .await
                .map_err(|e| e.to_string())?
            {
                Found::Yes => return Ok(Some((room, id))),
                Found::Absent => {}
                Found::Unknown(why) => return Err(why),
                Found::Missing => return Err("missing transcript for owner input".into()),
            }
        }
        Ok(None)
    }

    /// Reports post off the tool path. Only wait when a matching report could still cover
    /// this turn; an earlier update must not hold back a later question's reply.
    async fn report_covers(
        &self,
        rec: &Record,
        after: i64,
        until: i64,
        input: Option<String>,
    ) -> Result<bool, String> {
        let outcome = || {
            let (key, run, input) = (rec.key.clone(), rec.run_id.clone(), input.clone());
            self.env
                .store
                .read(move |r| r.turn_report(&key, &run, after, until, input.as_deref()))
        };
        let mut report = outcome().await.map_err(|e| e.to_string())?;
        if report.as_deref() == Some("not posted") {
            let pending = self
                .posts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&rec.key)
                .cloned();
            if let Some(mut pending) = pending {
                // The post has its own retry policy. Bound only our wait for evidence,
                // never cancel the post or assume that a timeout means rejection.
                if !matches!(
                    tokio::time::timeout(super::TURN_WAIT, pending.wait_for(|done| *done)).await,
                    Ok(Ok(_))
                ) {
                    log::warn("report completion not observed", &[("lane", &rec.key)]);
                }
                report = outcome().await.map_err(|e| e.to_string())?;
            }
        }
        match report {
            Some(state) if state == "not posted" || state.starts_with("uncertain:") => {
                Err(format!("could not confirm the turn's report: {state}"))
            }
            other => Ok(other.is_some()),
        }
    }

    /// Recheck the session behind a pause or answer while holding the lane turn.
    async fn answer_target(&self, key: &str, session: &Arc<R::Session>) -> Option<Record> {
        let (rec, _, live) = self.control_session(key, None).await.ok()?;
        if !Arc::ptr_eq(session, &live)
            || !matches!(rec.state, State::Running | State::Rejected | State::Claimed)
            || rec.intent.is_some()
            || rec.model_request.is_some()
            || rec.pending_reopen.is_some()
            || rec.lost.is_some()
        {
            return None;
        }
        Some(rec)
    }

    async fn waiting_answers(&self, rec: &Record, snap: &crate::host::Snapshot) -> Option<usize> {
        let rows = self.mailbox(&rec.key).list().await.ok()?;
        Some(
            rows.iter()
                .filter(|(_, row)| super::life::answers(row, rec, snap))
                .count(),
        )
    }

    /// Only an unheld headless pause is attributable to the lane. Leave the goal and
    /// report untouched; the notice points Cataly back to the progress receipt.
    pub(super) async fn paused_progress(
        &self,
        key: &str,
        session: &Arc<R::Session>,
        (after, until): (i64, i64),
    ) -> Option<Emit> {
        let paused = || {
            let snap = session.snapshot();
            snap.fresh
                && snap.settled_idle()
                && !snap.input_blocked
                && snap.quota_blocked.is_none()
                && snap
                    .goal
                    .as_ref()
                    .is_some_and(|g| g.status == GoalStatus::Paused)
        };
        if !paused() || self.cfg().lead.is_none() {
            return None;
        }
        let _turn = self.wait_turn(key).await;
        let mut rec = self.answer_target(key, session).await?;
        // A failed check returns work immediately. Continue instead asks for a quiet
        // wait, covered by the same first settled stretch as the idle notice.
        let working = rec.state == State::Running
            || rec.rejected_idle().is_some()
            || rec
                .continued_idle()
                .and_then(|slot| *slot)
                .is_some_and(|wait| until > wait.since);
        if !working
            || rec.runtime != crate::config::session::RuntimeKind::Headless
            || self.waiting_answers(&rec, &session.snapshot()).await? != 0
        {
            return None;
        }
        let (k, run) = (rec.key.clone(), rec.run_id.clone());
        let number = self
            .env
            .store
            .read(move |r| r.quiet_turn_report(&k, &run, after, until))
            .await
            .ok()??;
        paused().then(|| {
            report_event(
                &rec,
                &format!(
                    "Goal paused after progress #{number}. Check work.reports for next steps."
                ),
                number,
                false,
                false,
                Some(Needs::Lead),
            )
        })
    }

    /// A turn without a covering report posts its last words once, masked as the hub's other
    /// posts. A read failure does not license a duplicate or a guess at the destination.
    pub(super) async fn turn_words(&self, key: &str, handle: &str, turn: super::life::Turn) {
        if let Err(why) = self.post_turn_words(key, handle, turn).await {
            self.alert_home(key, "last words not posted", &why, true)
                .await;
        }
    }

    async fn post_turn_words(
        &self,
        key: &str,
        handle: &str,
        turn: super::life::Turn,
    ) -> Result<(), String> {
        let (rec, _) = self.load(key).await?;
        if !rec.open() || rec.handle.as_deref() != Some(handle) {
            return Ok(());
        }
        let (after, until) = (turn.after, turn.until);
        // One agent_end can follow a category reply, a work.send steer and a second
        // final message. Route that exact message; the receipt alone names the input,
        // not which of those answers belongs to it.
        let input = self.owner_input(&rec, after, until).await?;
        let external = match (turn.assistant, &input) {
            (None, Some((Some(room), _))) => rec.discord_thread() != Some(room.as_str()),
            (message, _) => self.relay_answers(&rec, after, message).await?,
        };
        if external {
            return Ok(());
        }
        let batch = input.map(|(_, id)| id);
        if self.report_covers(&rec, after, until, batch).await? {
            return Ok(());
        }
        // Without a thread the words reach nobody unless Cataly hears them; like a report that
        // needs nobody, they wait for its next wake.
        let Some(thread) = rec.discord_thread() else {
            self.emit(lane_words(&rec, &turn.words, false).with("turn", "ended"));
            return Ok(());
        };
        if self.cataly_thread(&rec).await {
            self.emit(to_cataly(&rec, &turn.words).with("turn", "ended"));
            return Ok(());
        }
        let mut text = crate::sys::secrets::mask(&turn.words);
        self.thread_footer(key, &mut text);
        let seed = format!("lane-turn:{key}:{}:{until}", rec.run_id);
        match self.env.threads.post(thread, &text, &seed, &[]).await {
            Posted::Confirmed => Ok(()),
            Posted::Rejected(why) | Posted::Uncertain(why) => Err(why),
        }
    }

    /// The lane pass task: proof settlement, dialog notices, held
    /// messages, lost worker lanes and queued launches.
    pub(crate) async fn run(
        self: Arc<Self>,
        mut stop: watch::Receiver<bool>,
        restart_notice: super::RestartNotice,
    ) -> Result<(), String> {
        let mut probes = self.env.omp.report_changes();
        let mut recoveries = Recoveries::default();
        let mut first = Some(restart_notice);
        // A worker that connects or drops wakes the sweep: a lost lane reattaches, a queued one
        // starts (docs/design/workers.md 2.4, 2.6).
        let mut workers = crate::worker::link::registry().map(|w| w.changes());
        loop {
            if *stop.borrow() {
                // Let supervised starts finish their cleanup before the pass drops its tasks.
                self.starts.cancel_all().await;
                return Ok(());
            }
            let restart = self.starts.due(|key, run| {
                if first.is_some() || recoveries.active.contains_key(key) {
                    return false;
                }
                recoveries.start(&self, key.into(), run.into(), Resume::Retry);
                true
            });
            let mut waiting = false;
            self.pass(&mut recoveries, first.take()).await;
            self.queue_sweep().await;
            self.prune_attempts().await;
            let sleep = crate::worker::link::registry()
                .and_then(|w| w.next_retry())
                .unwrap_or(BACKSTOP)
                .min(BACKSTOP)
                .max(Duration::from_millis(200));
            // The sweep may itself take time. Don't start a second relative delay after it.
            let backstop = tokio::time::Instant::now() + sleep;
            let wake = restart.map_or(backstop, |due| due.min(backstop));
            let mut backstop = std::pin::pin!(tokio::time::sleep_until(wake));
            loop {
                // An offline worker or unchanged runtime refusal must not trigger another sweep.
                let done = tokio::select! {
                    biased;
                    _ = stop.changed() => break,
                    Some(done) = recoveries.tasks.join_next() => done,
                    () = self.nudge.notified() => {
                        for nudged in recoveries.active.values_mut() {
                            *nudged = true;
                        }
                        break;
                    }
                    () = &mut backstop => break,
                    () = worker_change(&mut workers) => break,
                    _ = probes.changed(), if waiting => break,
                };
                let (key, initial, deferred) = done.map_err(|error| error.to_string())?;
                let nudged = recoveries.active.remove(&key).unwrap_or_default();
                if initial {
                    recoveries.initial -= 1;
                    if recoveries.initial == 0 {
                        self.report_recovery(restart_notice, recoveries.had_work)
                            .await;
                    }
                }
                // A retry may have fallen due while the previous attempt was finishing.
                if self.starts.retry_done(&key, deferred) || self.session(&key).is_some() {
                    self.nudge.notify_one();
                } else if deferred {
                    waiting = true;
                    if nudged {
                        break;
                    }
                }
            }
        }
    }

    /// One ordered snapshot for both oversight and worker recovery. A candidate is not authority:
    /// each recovery reloads its run and the live facts under the lane turn before acting.
    async fn pass(
        self: &Arc<Self>,
        recoveries: &mut Recoveries,
        first: Option<super::RestartNotice>,
    ) {
        let rows = match self.env.store.read(|r| r.lanes(true)).await {
            Ok(rows) => rows,
            Err(e) => {
                log::warn("oversight pass skipped", &[("error", &e)]);
                return;
            }
        };
        for row in rows {
            let recovering = recoveries.active.contains_key(&row.key);
            // A missing runtime must not starve an existing claim: proof has its own turn.
            if recovering && row.state != State::Claimed.name() {
                continue;
            }
            if first.is_some() {
                recoveries.had_work |=
                    row.state == State::Running.name() || row.state == State::Starting.name();
            }
            let Ok(rec) = serde_json::from_str::<Record>(&row.record) else {
                continue;
            };
            if first.is_some() {
                let restart = Resume::Restart {
                    local: rec.worker.is_none(),
                };
                recoveries.start(self, row.key, rec.run_id, restart);
                continue;
            }
            self.oversee(&rec).await;
            if !recovering && let Some(why) = self.worker_recovery(&rec) {
                recoveries.start(self, row.key, rec.run_id, why);
            }
        }
        if let Some(notice) = first
            && recoveries.initial == 0
        {
            self.report_recovery(notice, recoveries.had_work).await;
        }
    }

    /// Resume a submitted close as soon as its session is idle and its inbox is clear.
    async fn oversee(self: &Arc<Self>, rec: &Record) {
        if self.unassigned_desk(rec)
            && let Ok(_change) = self.desk_change.try_lock()
        {
            // Only an unassigned desk needs the large close future, not every lane pass.
            Box::pin(self.retire_desk(&rec.key)).await;
        }
        if rec.state == State::Claimed {
            self.start_proof(rec);
        }
        let Some(session) = self.session(&rec.key) else {
            return;
        };
        if rec.lost.is_some() || rec.intent.is_some() {
            return;
        }
        let snap = session.snapshot();
        if rec.state != State::Claimed {
            self.dialogs(rec, &snap.dialogs).await;
        }
        self.check_answers(rec, &snap).await;
        if rec.state == State::Rejected
            || (rec.state == State::Running
                && (rec.watch.goal_idle.is_some()
                    || (snap.settled_idle()
                        && snap.dialogs.is_empty()
                        && snap
                            .goal
                            .as_ref()
                            .is_some_and(|g| g.status == GoalStatus::Active))))
        {
            self.idle_notice(&rec.key).await;
        }
    }

    /// A resubmission or close may have overtaken the sweep. Reserve only the current
    /// stretch under the lane turn; neither a busy lane nor Discord can hold up the pass.
    async fn idle_notice(self: &Arc<Self>, key: &str) {
        let Ok(turn) = super::turn_lock(&self.turns, key).try_lock_owned() else {
            return;
        };
        let Ok((mut rec, rev)) = self.load(key).await else {
            return;
        };
        if !matches!(rec.state, State::Running | State::Rejected)
            || rec.lost.is_some()
            || rec.intent.is_some()
        {
            return;
        }
        let Some(session) = self.session(key) else {
            return;
        };
        let clear = self.undelivered(key).await == 0;
        let snap = session.snapshot();
        let idle = clear && snap.settled_idle() && snap.dialogs.is_empty();
        let now = now_ms();
        let ended = snap.turn_ended_ms;
        let watching = rec.watch.goal_idle.is_some();
        // A returned submission owns just its first stretch, even if its goal is active.
        // The proof message itself runs a turn, so date Continue's silent wait from the
        // first settled observation, not the button press.
        let returned = if let Some(slot) = rec.rejected_idle() {
            Some((slot, true))
        } else {
            rec.continued_idle().map(|slot| (slot, false))
        };
        let (stored, next, alert, failed) = match returned {
            Some((slot, failed)) if !slot.is_some_and(|s| s.told) => {
                let (next, alert) = if failed {
                    goal_idle_step(*slot, idle, ended, now)
                } else {
                    (
                        idle.then_some(GoalIdle {
                            since: now,
                            told: true,
                        }),
                        false,
                    )
                };
                (slot, next, alert, failed)
            }
            // Don't page again for the same wait. A later turn restores the normal
            // goal watch, which may itself already have survived a restart.
            Some((Some(covered), _))
                if !watching && ended.is_none_or(|end| end <= covered.since) =>
            {
                return;
            }
            _ => {
                let active = snap
                    .goal
                    .as_ref()
                    .is_some_and(|g| g.status == GoalStatus::Active);
                let (next, alert) = goal_idle_step(rec.watch.goal_idle, idle && active, ended, now);
                (&mut rec.watch.goal_idle, next, alert, false)
            }
        };
        if *stored == next {
            return;
        }
        *stored = next;
        if let Err(e) = self.save(&rec, Some(rev), None).await {
            log::warn("idle state not saved", &[("lane", &key), ("error", &e)]);
            return;
        }
        drop(turn);
        if !alert {
            return;
        }
        if failed {
            self.post_idle_alert(
                &rec,
                super::alerts::REJECTED_IDLE,
                "work idle for at least 15 minutes after failed checks".into(),
            );
        } else if let Some(GoalIdle { since, .. }) = next {
            self.post_idle_alert(
                &rec,
                "goal idle",
                format!(
                    "session idle {} min with its goal active, no dialog open and no message \
                     undelivered; idle since {}. Next: answer it, re-brief it with work.send, or \
                     close it.",
                    (now - since) / 60_000,
                    crate::jobs::instant_text(since)
                ),
            );
        }
    }

    /// Dialog hold notices (WS req. 18): one per distinct set, cleared silently.
    async fn dialogs(&self, rec: &Record, dialogs: &[crate::host::Dialog]) {
        let mut set: Vec<String> = dialogs
            .iter()
            .map(|d| format!("{:?} {}", d.kind, d.id).to_lowercase())
            .collect();
        set.sort();
        if set == rec.watch.dialogs {
            return;
        }
        if !set.is_empty() {
            self.alert(&rec.key, "held by a dialog", &set.join(", "), true)
                .await;
        }
        self.keep(&rec.key, |r| r.watch.dialogs = set).await;
    }

    /// The sweep only signals the lane's watch. Neither proof nor a slow resume
    /// may hold up another lane, and pending answers have no sent-batch beat.
    pub(super) async fn check_answers(&self, rec: &Record, snap: &crate::host::Snapshot) {
        if !matches!(rec.state, State::Running | State::Rejected | State::Claimed) {
            return;
        }
        if rec.watch.held_back.is_some()
            || (matches!(
                snap.goal.as_ref().map(|g| g.status),
                Some(GoalStatus::Paused | GoalStatus::Blocked)
            ) && self.waiting_answers(rec, snap).await.is_some_and(|n| n > 0))
        {
            self.inboxes.gate(&rec.key).paused_answer.notify_one();
        }
    }

    /// Keep the wake behind even a long proof. Recheck the binding and pending
    /// answers under the turn, not the snapshot that first saw the pause.
    pub(super) async fn flush_answer(
        &self,
        key: &str,
        session: &Arc<R::Session>,
    ) -> Option<tokio::time::Instant> {
        let turn = self.wait_turn(key).await;
        let rec = self.answer_target(key, session).await?;
        let snap = session.snapshot();
        let waiting = self.waiting_answers(&rec, &snap).await?;
        let goal = || session.snapshot().goal.as_ref().map(|g| g.status);
        let mut status = goal();
        if waiting > 0
            && status != Some(GoalStatus::Blocked)
            && !(status == Some(GoalStatus::Paused)
                && rec.runtime == crate::config::session::RuntimeKind::Tern)
        {
            self.flush_inbox(key, session, true).await;
            status = goal();
        }
        let why = match status {
            Some(GoalStatus::Paused)
                if rec.runtime == crate::config::session::RuntimeKind::Tern =>
            {
                Some("the goal is paused in its terminal; pause provenance is unknown")
            }
            Some(GoalStatus::Paused) => Some("the goal is paused"),
            Some(GoalStatus::Blocked) => Some("the goal is blocked by its budget"),
            _ => None,
        };
        let why = why.filter(|_| waiting > 0);
        let changed = rec.watch.held_back.as_deref() != why;
        if changed {
            self.keep_locked(key, |r| r.watch.held_back = why.map(str::to_owned))
                .await;
        }
        drop(turn);
        if why.is_none() && (changed || waiting > 0) {
            self.nudge.notify_one();
        }
        if changed && let Some(why) = why {
            let next = if rec.runtime == crate::config::session::RuntimeKind::Tern
                && status == Some(GoalStatus::Paused)
            {
                if rec.thread.as_deref().is_some_and(|t| t.starts_with("discord:")) {
                    "The owner can run /work-resume in this work session's Discord thread, or \
                     resume the goal in its terminal. Tern workers waiting for an answer should \
                     use OMP's mirrored ask form in the same thread; it does not pause the goal \
                     or grant approvals."
                } else {
                    "The owner can resume the goal in its terminal. Tern workers waiting for an \
                     answer should use OMP's ask form; it does not pause the goal or grant approvals."
                }
                .into()
            } else {
                format!(
                    "Ask the owner to reopen work session {}; a budget stop needs the owner.",
                    rec.key
                )
            };
            self.alert(
                &rec.key,
                "messages undelivered",
                &format!(
                    "{waiting} message(s) from the owner or Cataly wait undelivered: {why}. {next}"
                ),
                true,
            )
            .await;
        }
        why.map(|_| tokio::time::Instant::now() + BACKSTOP)
    }
}

fn work_message(key: &str, masked: &str, wakes: bool) -> Emit {
    let shown = evidence::cut(&evidence::display(masked), super::WAKE_TEXT);
    Emit::new(EventKind::WorkMessage, Severity::Info, wakes, key)
        .with("lane", key)
        .with("text", shown)
}

/// The `work.message` for words of a work session or a bot's task that Cataly hears: it carries the
/// whole masked text as its body, since the event's own text is cut.
pub(super) fn words(key: &str, text: &str, wakes: bool) -> Emit {
    let masked = crate::sys::secrets::mask(text);
    let mut event = work_message(key, &masked, wakes);
    event.body = Some(masked.into_owned());
    event
}

/// [`words`] of a lane that no thread shows, from this run of it.
fn lane_words(rec: &Record, text: &str, wakes: bool) -> Emit {
    words(&rec.key, text, wakes).with("run_id", &rec.run_id)
}

/// [`lane_words`] for lane text held from Cataly's thread: it wakes Cataly, marked for that thread.
fn to_cataly(rec: &Record, text: &str) -> Emit {
    lane_words(rec, text, true).with("thread", "cataly")
}

fn report_event(
    rec: &Record,
    text: &str,
    number: i64,
    has_attachments: bool,
    cataly: bool,
    needs: Option<Needs>,
) -> Emit {
    let event = if cataly {
        let event = to_cataly(rec, text);
        // Carry only the report identity. The lead reads its validated paths from the report row.
        if has_attachments {
            event.with("report_number", number)
        } else {
            event
        }
    } else {
        work_message(&rec.key, &crate::sys::secrets::mask(text), needs.is_some())
            .with("run_id", &rec.run_id)
    };
    match needs {
        Some(who) => event.with("needs", who.as_str()),
        None => event,
    }
}

/// One look at a goal-idle stretch, given the stored one, whether the session is idle with its goal
/// active, when its last turn ended and now: the stretch to keep and whether to alert now. A
/// stretch starts when first seen, not at an older turn end (a goal resumed for a waiting message
/// reads idle before its turn starts); a turn that ended after it began starts a new one. A
/// stretch alerts once.
fn goal_idle_step(
    stored: Option<GoalIdle>,
    idle: bool,
    ended: Option<i64>,
    now: i64,
) -> (Option<GoalIdle>, bool) {
    if !idle {
        return (None, false);
    }
    let stretch = match stored {
        Some(s) if ended.is_none_or(|e| e <= s.since) => s,
        _ => GoalIdle {
            since: now,
            told: false,
        },
    };
    let alert = !stretch.told && now - stretch.since >= GOAL_IDLE_MS;
    let told = stretch.told || alert;
    (Some(GoalIdle { told, ..stretch }), alert)
}

/// The next change of the workers' connections; never, without a worker table.
async fn worker_change(rx: &mut Option<watch::Receiver<u64>>) {
    if let Some(rx) = rx
        && rx.changed().await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::{GOAL_IDLE_MS, GoalIdle, goal_idle_step};

    const START: i64 = 1_000_000;

    fn stretch(since: i64, told: bool) -> GoalIdle {
        GoalIdle { since, told }
    }

    /// A busy session has no stretch, whatever was stored.
    #[test]
    fn a_session_not_idle_clears_the_stretch() {
        assert_eq!(
            goal_idle_step(Some(stretch(100, true)), false, Some(50), START),
            (None, false)
        );
    }

    /// The stretch starts when first seen; it alerts once at the threshold and stays told after.
    #[test]
    fn an_idle_stretch_alerts_once_at_the_threshold() {
        let first = goal_idle_step(None, true, None, START);
        assert_eq!(first, (Some(stretch(START, false)), false));
        let before = goal_idle_step(first.0, true, None, START + GOAL_IDLE_MS - 1);
        assert_eq!(before, (Some(stretch(START, false)), false));
        let at = goal_idle_step(before.0, true, None, START + GOAL_IDLE_MS);
        assert_eq!(at, (Some(stretch(START, true)), true));
        let after = goal_idle_step(at.0, true, Some(START - 1), START + 2 * GOAL_IDLE_MS);
        assert_eq!(after, (Some(stretch(START, true)), false));
    }

    /// A turn that ended after the stretch began starts a new one, which alerts again.
    #[test]
    fn a_new_turn_starts_a_new_stretch() {
        let ended = START + 2 * GOAL_IDLE_MS;
        let now = ended + 60_000;
        let next = goal_idle_step(Some(stretch(START, true)), true, Some(ended), now);
        assert_eq!(next, (Some(stretch(now, false)), false));
        assert_eq!(
            goal_idle_step(next.0, true, Some(ended), now + GOAL_IDLE_MS),
            (Some(stretch(now, true)), true)
        );
    }

    /// An older turn end does not date a stretch first seen now: a goal just resumed for a
    /// waiting message reads idle before its turn starts, and is not alerted at once.
    #[test]
    fn a_stretch_first_seen_starts_now_whatever_the_last_turn_end() {
        let now = START + 3 * GOAL_IDLE_MS;
        assert_eq!(
            goal_idle_step(None, true, Some(START), now),
            (Some(stretch(now, false)), false)
        );
    }
}
