//! Running a job command and applying its outcome (WS req. 56-62, DESIGN 6.2). The order is fixed:
//! recheck timed occurrences after acquiring a command slot, record the run, spawn, record its end,
//! then commit the run's events, memory and applied state together. Recovery applies only
//! finished runs whose transaction did not commit, without re-executing the command.

use std::path::Path;
use std::sync::Arc;

use crate::config::{Fire, Job, Trigger, Work};
use crate::store::{Apply, EventRecord, JobPatch, RunEnd, RunRecord, RunStart};
use crate::sys::command::{self, Exit, KILL_GRACE, Output, Spec};
use crate::sys::fs::{ensure_private_dir, read_private};
use crate::sys::{now_ms, unique_stem};

use super::event::{BODY_INLINE_MAX, Emit, EventKind, Severity, build};
use super::memory::Memory;
use super::schedule::{LATE, LATE_MS, record_skips};
use super::{Ctx, JobsError, RunClaim, instant_text};

/// Output kept per run file (DESIGN 7.1: child output capped at 1 MiB).
const OUTPUT_CAP: u64 = 1024 * 1024;

/// One run to perform.
pub(super) struct Request {
    pub(super) claim: Arc<RunClaim>,
    /// A scheduler occurrence; `None` for a manual run, which has no lateness limit.
    pub(super) scheduled_ms: Option<i64>,
    pub(super) dry: bool,
    /// One-shot: consume the job in the same transaction that records the run.
    pub(super) consume: bool,
}

/// How a run ended, rebuilt the same way from a live child or from the stored run record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Facts {
    pub(super) run: i64,
    pub(super) dry: bool,
    pub(super) scheduled_ms: i64,
    pub(super) started_ms: i64,
    pub(super) exit_code: Option<i64>,
    pub(super) signal: Option<i64>,
    pub(super) timed_out: bool,
    pub(super) bytes: i64,
    pub(super) hash: Option<String>,
    /// Spawn or output problem, when there was one.
    pub(super) error: Option<String>,
    pub(super) stdout_path: Option<String>,
}

/// The three outcomes of WS req. 61.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Class {
    Success,
    Failure(i64),
    Error(String),
}

impl Facts {
    fn from_record(r: &RunRecord) -> Self {
        let error = r
            .outcome
            .as_deref()
            .and_then(|o| o.strip_prefix("error: "))
            .filter(|_| r.exit_code.is_none() && r.signal.is_none() && !r.timed_out)
            .map(str::to_string);
        Self {
            run: r.id,
            dry: r.dry,
            scheduled_ms: r.scheduled_ms,
            started_ms: r.started_ms,
            exit_code: r.exit_code,
            signal: r.signal,
            timed_out: r.timed_out,
            bytes: r.bytes.unwrap_or(0),
            hash: r.output_hash.clone(),
            error,
            stdout_path: r.stdout_path.clone(),
        }
    }

    pub(super) fn class(&self, needs_hash: bool) -> Class {
        if let Some(e) = &self.error {
            return Class::Error(e.clone());
        }
        if self.timed_out {
            return Class::Error("time limit".into());
        }
        if let Some(s) = self.signal {
            return Class::Error(format!("killed by signal {s}"));
        }
        match self.exit_code {
            None => Class::Error("exit status unknown".into()),
            Some(0) if needs_hash && self.hash.is_none() => {
                Class::Error("output could not be hashed (over the 1 MiB cap or held open)".into())
            }
            Some(0) => Class::Success,
            Some(code) => Class::Failure(code),
        }
    }
}

fn outcome_text(class: &Class) -> String {
    match class {
        Class::Success => "succeeded".into(),
        Class::Failure(_) => "failed".into(),
        Class::Error(reason) => format!("error: {reason}"),
    }
}

/// Performs one run end to end and returns the events it produced. A timed occurrence that is 60 s
/// or more late once it holds a command slot is skipped, as the scheduler skips it (WS req. 56).
pub(super) async fn execute(req: Request) -> Result<Vec<EventRecord>, JobsError> {
    let RunClaim { ctx, job } = req.claim.as_ref();
    let scheduled_ms = req.scheduled_ms.unwrap_or_else(now_ms);
    let slot = req.claim.slot().await?;
    let started_ms = now_ms();
    if req.scheduled_ms.is_some()
        && matches!(job.trigger, Trigger::Cron { .. } | Trigger::Once { .. })
        && started_ms.saturating_sub(scheduled_ms) >= LATE_MS
    {
        let patch = JobPatch {
            next_due_ms: req.consume.then_some(None),
            consumed: req.consume.then_some(true),
            held: req.consume.then_some(true),
            ..JobPatch::default()
        };
        let (events, _) = record_skips(ctx, job, &[(1, LATE)], started_ms, patch).await?;
        return Ok(events);
    }
    execute_in_slot(&req, slot, scheduled_ms, started_ms).await
}

/// Records, runs and applies a command while the caller holds its slot and has checked lateness.
async fn execute_in_slot(
    req: &Request,
    slot: tokio::sync::OwnedSemaphorePermit,
    scheduled_ms: i64,
    started_ms: i64,
) -> Result<Vec<EventRecord>, JobsError> {
    let RunClaim { ctx, job } = req.claim.as_ref();
    let Work::Command { argv, cwd } = &job.work else {
        return Err(JobsError::Refused(format!(
            "job '{}' runs no command",
            job.name
        )));
    };
    let probe = matches!(job.trigger, Trigger::Probe { .. });
    let dir = ctx.files_dir.join("runs").join(&job.name);
    ensure_private_dir(&dir).map_err(JobsError::Fs)?;
    let stem = unique_stem();
    let stdout_path = dir.join(format!("{stem}.out"));
    let stderr_path = probe.then(|| dir.join(format!("{stem}.err")));
    let run = ctx
        .store
        .run_started(RunStart {
            job: job.name.clone(),
            dry: req.dry,
            scheduled_ms,
            started_ms,
            stdout_path: stdout_path.display().to_string(),
            stderr_path: stderr_path.as_ref().map(|p| p.display().to_string()),
            consume: req.consume,
        })
        .await?;
    let env = [
        ("CATALY_JOB", job.name.as_str()),
        ("CATALY_DRY", if req.dry { "1" } else { "0" }),
    ];
    let spec = Spec {
        argv,
        cwd: Some(cwd),
        env: &env,
        timeout: job.timeout,
        kill_grace: KILL_GRACE,
        output_cap: OUTPUT_CAP,
        output: Output::Files {
            stdout: &stdout_path,
            stderr: stderr_path.as_deref(),
        },
    };
    let mut facts = Facts {
        run,
        dry: req.dry,
        scheduled_ms,
        started_ms,
        exit_code: None,
        signal: None,
        timed_out: false,
        bytes: 0,
        hash: None,
        error: None,
        stdout_path: Some(stdout_path.display().to_string()),
    };
    let broken = run_child(&req.claim, slot, &spec, &mut facts).await?;
    let class = facts.class(probe);
    ctx.store
        .run_ended(RunEnd {
            run,
            ended_ms: now_ms(),
            exit_code: facts.exit_code,
            signal: facts.signal,
            timed_out: facts.timed_out,
            bytes: facts.bytes,
            output_hash: facts.hash.clone(),
            outcome: if broken {
                "broken off".into()
            } else {
                outcome_text(&class)
            },
            broken,
        })
        .await?;
    if broken {
        let emit = broken_emit(&job.name, run, started_ms);
        let event = build(
            &job.name,
            emit,
            &job.templates,
            req.dry,
            &job.destinations,
            now_ms(),
        );
        return Ok(ctx.stream.append(vec![event]).await?);
    }
    apply(ctx, Some(job), &facts).await
}

/// Spawns, records the PID, waits; fills `facts` and returns whether the run was broken off by the
/// hub stopping.
async fn run_child(
    claim: &Arc<RunClaim>,
    slot: tokio::sync::OwnedSemaphorePermit,
    spec: &Spec<'_>,
    facts: &mut Facts,
) -> Result<bool, JobsError> {
    let RunClaim { ctx, job } = claim.as_ref();
    let running = match command::spawn(spec) {
        Ok(running) => running.holding(Arc::clone(claim), slot),
        Err(e) => {
            facts.error = Some(e.to_string());
            return Ok(false);
        }
    };
    if let Some(pid) = running.pid() {
        ctx.store.run_pid(facts.run, i64::from(pid)).await?;
    }
    let done = running.wait(Some(ctx.shutdown.clone())).await;
    match done.exit {
        Exit::Code(c) => facts.exit_code = Some(i64::from(c)),
        Exit::Signal(s) if !done.timed_out => facts.signal = Some(i64::from(s)),
        Exit::Signal(_) => {}
        Exit::Unknown => facts.error = Some("the child could not be reaped".into()),
    }
    facts.timed_out = done.timed_out;
    facts.bytes = i64::try_from(done.stdout_bytes).unwrap_or(i64::MAX);
    facts.hash = done.stdout_sha256.map(|h| crate::sys::hex(&h));
    if done.truncated || done.pipes_held {
        crate::log::warn(
            "job output incomplete",
            &[
                ("job", &job.name),
                ("run", &facts.run),
                ("over_cap", &done.truncated),
                ("held_open", &done.pipes_held),
            ],
        );
    }
    Ok(done.cancelled)
}

fn broken_emit(job: &str, run: i64, started_ms: i64) -> Emit {
    Emit::new(EventKind::RunBroken, Severity::Warning, true, job)
        .with("job", job)
        .with("run", run)
        .with("started", instant_text(started_ms))
}

/// Commit the run once. For removed jobs only the applied marker remains.
async fn apply(
    ctx: &Ctx,
    job: Option<&Arc<Job>>,
    facts: &Facts,
) -> Result<Vec<EventRecord>, JobsError> {
    let mut state = Apply {
        run: Some(facts.run),
        ..Apply::default()
    };
    let Some(job) = job else {
        return Ok(ctx.stream.apply(state).await?);
    };
    let mut emits = Vec::new();
    let mut delete_own = false;
    let mut delete_earlier_bad = false;
    match &job.trigger {
        Trigger::Cron { .. } | Trigger::Once { .. } | Trigger::Every { .. } => {
            emits.push(timed_emit(&job.name, facts));
        }
        Trigger::Probe {
            fire,
            skip_identical,
            ..
        } => {
            let (name, dry) = (job.name.clone(), facts.dry);
            let rows = ctx.store.read(move |r| r.memory(&name, dry)).await?;
            let mut memory = Memory::new(&job.name, facts.dry, rows);
            let class = facts.class(true);
            let verdict = decide(
                &mut memory,
                &job.name,
                &class,
                facts.hash.as_deref(),
                *fire,
                *skip_identical,
            );
            if verdict.fired {
                state.outcome = Some("fired".into());
            }
            delete_own = matches!(class, Class::Success) && !verdict.fired;
            delete_earlier_bad = !matches!(class, Class::Success);
            emits.extend(verdict.emits.into_iter().map(|e| decorate(e, facts)));
            state.memory = memory.into_writes();
        }
    }
    let at = now_ms();
    state.events = emits
        .into_iter()
        .map(|e| {
            build(
                &job.name,
                e,
                &job.templates,
                facts.dry,
                &job.destinations,
                at,
            )
        })
        .collect();
    if delete_own {
        state.outputs_dropped.push(facts.run);
    }
    if delete_earlier_bad {
        let (name, dry, run) = (job.name.clone(), facts.dry, facts.run);
        for old in ctx
            .store
            .read(move |r| r.kept_bad_runs(&name, dry, run))
            .await?
        {
            state.outputs_dropped.push(old.id);
        }
    }
    let cleanup = !state.outputs_dropped.is_empty();
    #[cfg(test)]
    crate::sys::fault::point("before_run_commit");
    let records = ctx.stream.apply(state).await?;
    #[cfg(test)]
    crate::sys::fault::point("after_run_commit");
    if cleanup && let Err(error) = ctx.store.cleanup_outputs(now_ms()).await {
        crate::log::warn("run output cleanup deferred", &[("error", &error)]);
    }
    Ok(records)
}

/// Adds the output (inline up to 64 KiB, else its path) to a fired probe or a timed run.
fn decorate(mut emit: Emit, facts: &Facts) -> Emit {
    if matches!(emit.kind, EventKind::ProbeFired | EventKind::RunDone) {
        attach_output(&mut emit, facts);
    }
    if emit.kind == EventKind::ProbeFired {
        emit = emit
            .with("bytes", facts.bytes)
            .with("log", facts.stdout_path.as_deref().unwrap_or("-"))
            .with("scheduled", instant_text(facts.scheduled_ms));
    }
    if emit.kind == EventKind::ProbeError {
        emit = emit
            .with("run", facts.run)
            .with("log", facts.stdout_path.as_deref().unwrap_or("-"));
    }
    emit
}

fn attach_output(emit: &mut Emit, facts: &Facts) {
    let Some(path) = facts.stdout_path.as_deref() else {
        return;
    };
    match read_private(Path::new(path), BODY_INLINE_MAX) {
        Ok(Some(bytes)) if !bytes.is_empty() => {
            emit.body = Some(String::from_utf8_lossy(&bytes).into_owned());
        }
        Ok(_) => {}
        Err(_) => emit.body_path = Some(path.to_string()),
    }
}

fn timed_emit(job: &str, facts: &Facts) -> Emit {
    let class = facts.class(false);
    let outcome = match &class {
        Class::Success => "succeeded".to_string(),
        Class::Failure(code) => format!("failed with exit {code}"),
        Class::Error(reason) if reason == "time limit" => "timed out".to_string(),
        Class::Error(reason) => format!("error: {reason}"),
    };
    let severity = match &class {
        Class::Success => Severity::Info,
        Class::Failure(_) => Severity::Warning,
        Class::Error(reason) if reason == "time limit" => Severity::Warning,
        // The command could not run at all.
        Class::Error(_) => Severity::Error,
    };
    let mut emit = Emit::new(EventKind::RunDone, severity, true, job)
        .with("job", job)
        .with("outcome", outcome)
        .with(
            "exit",
            facts
                .exit_code
                .map_or_else(|| "-".to_string(), |c| c.to_string()),
        )
        .with(
            "signal",
            facts
                .signal
                .map_or_else(|| "-".to_string(), |s| s.to_string()),
        )
        .with("timed_out", if facts.timed_out { "yes" } else { "no" })
        .with("bytes", facts.bytes)
        .with("log", facts.stdout_path.as_deref().unwrap_or("-"))
        .with("scheduled", instant_text(facts.scheduled_ms));
    attach_output(&mut emit, facts);
    emit
}

/// What a condition run means for the job.
#[derive(Debug)]
pub(super) struct Verdict {
    pub(super) emits: Vec<Emit>,
    pub(super) fired: bool,
}

/// WS req. 61: errors grow the streak and warn once per distinct reason; a failure primes; a success
/// fires when the rule is "every" or the job was primed (a new job starts primed), unless its output
/// equals the last fired output and identical output is skipped. The first non-error after errors
/// emits one recovery note.
pub(super) fn decide(
    memory: &mut Memory,
    job: &str,
    class: &Class,
    hash: Option<&str>,
    fire: Fire,
    skip_identical: bool,
) -> Verdict {
    let mut emits = Vec::new();
    let mut fired = false;
    if let Class::Error(reason) = class {
        let streak = memory
            .get(job, "errors")
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0)
            + 1;
        memory.transition(job, "errors", &streak.to_string());
        if memory.transition(job, "error", reason) {
            emits.push(
                Emit::new(EventKind::ProbeError, Severity::Warning, false, job)
                    .with("job", job)
                    .with("reason", reason),
            );
        }
        return Verdict { emits, fired };
    }
    if memory.clear(job, "error").is_some() {
        let errors = memory.clear(job, "errors").unwrap_or_else(|| "1".into());
        emits.push(
            Emit::new(EventKind::ProbeRecovered, Severity::Info, false, job)
                .with("job", job)
                .with("errors", errors),
        );
    }
    let primed = memory.get(job, "primed") != Some("0");
    match class {
        Class::Failure(_) => {
            memory.transition(job, "primed", "1");
        }
        Class::Success => {
            let same = skip_identical && hash.is_some() && memory.get(job, "fired_hash") == hash;
            if (fire == Fire::Every || primed) && !same {
                fired = true;
                if let Some(h) = hash {
                    memory.transition(job, "fired_hash", h);
                }
                emits.push(
                    Emit::new(EventKind::ProbeFired, Severity::Attention, true, job)
                        .with("job", job),
                );
            }
            memory.transition(job, "primed", "0");
        }
        Class::Error(_) => {}
    }
    Verdict { emits, fired }
}

/// Start-up recovery (WS req. 67): runs in progress become broken off with their jobs on hold; runs
/// that finished without a committed result are applied now.
pub(super) async fn recover(ctx: &Ctx) -> Result<(), JobsError> {
    let found = ctx.store.recover(now_ms()).await?;
    let config = ctx.config();
    for run in &found.broken {
        let job = config.jobs.get(&run.job);
        let (templates, dests) = job.map_or((&[][..], &[][..]), |j| {
            (&j.templates[..], &j.destinations[..])
        });
        let event = build(
            &run.job,
            broken_emit(&run.job, run.id, run.started_ms),
            templates,
            run.dry,
            dests,
            now_ms(),
        );
        ctx.stream.append(vec![event]).await?;
    }
    for run in &found.unapplied {
        let job = config
            .jobs
            .get(&run.job)
            .filter(|j| matches!(j.work, Work::Command { .. }) && j.trigger.kind() == kind_of(run));
        apply(ctx, job, &Facts::from_record(run)).await?;
    }
    if found.uncertain_deliveries > 0 {
        crate::log::warn(
            "deliveries left uncertain by the previous hub",
            &[("count", &found.uncertain_deliveries)],
        );
    }
    Ok(())
}

/// Probe runs keep stderr apart; that tells the kinds apart in a stored record.
fn kind_of(run: &RunRecord) -> &'static str {
    if run.stderr_path.is_some() {
        "probe"
    } else {
        "timed"
    }
}

#[cfg(test)]
mod tests {
    use std::future::{Future, poll_fn};
    use std::task::Poll;
    use std::time::Duration;

    use super::*;
    use crate::jobs::tests::{command_settings, ctx_in, ctx_with, fixture_shell, probe_config};
    use crate::store::Reads;

    fn memory() -> Memory {
        Memory::new("p", false, Vec::new())
    }

    fn kinds(v: &Verdict) -> Vec<EventKind> {
        v.emits.iter().map(|e| e.kind).collect()
    }

    #[test]
    fn fires_on_change_to_success() {
        let mut m = memory();
        let ok = Class::Success;
        let v = decide(&mut m, "p", &ok, Some("a"), Fire::Change, false);
        assert!(v.fired, "a new job starts primed");
        assert!(!decide(&mut m, "p", &ok, Some("b"), Fire::Change, false).fired);
        assert!(!decide(&mut m, "p", &Class::Failure(1), None, Fire::Change, false).fired);
        assert!(decide(&mut m, "p", &ok, Some("c"), Fire::Change, false).fired);
        assert!(decide(&mut m, "p", &ok, Some("c"), Fire::Every, false).fired);
    }

    #[test]
    fn skips_identical_output() {
        let mut m = memory();
        assert!(decide(&mut m, "p", &Class::Success, Some("h"), Fire::Every, true).fired);
        assert!(!decide(&mut m, "p", &Class::Success, Some("h"), Fire::Every, true).fired);
        assert!(decide(&mut m, "p", &Class::Success, Some("i"), Fire::Every, true).fired);
    }

    #[test]
    fn errors_warn_once_per_reason_and_recover_once() {
        let mut m = memory();
        let late = Class::Error("time limit".into());
        assert_eq!(
            kinds(&decide(&mut m, "p", &late, None, Fire::Change, false)),
            [EventKind::ProbeError]
        );
        assert_eq!(
            kinds(&decide(&mut m, "p", &late, None, Fire::Change, false)),
            []
        );
        let other = Class::Error("killed by signal 9".into());
        assert_eq!(
            kinds(&decide(&mut m, "p", &other, None, Fire::Change, false)),
            [EventKind::ProbeError]
        );
        assert_eq!(m.get("p", "errors"), Some("3"));
        // Errors leave priming as it was: the job is still primed, so this success fires too.
        let v = decide(&mut m, "p", &Class::Success, Some("x"), Fire::Change, false);
        assert_eq!(
            kinds(&v),
            [EventKind::ProbeRecovered, EventKind::ProbeFired]
        );
        assert_eq!(
            v.emits[0]
                .values
                .iter()
                .find(|(k, _)| *k == "errors")
                .unwrap()
                .1,
            "3"
        );
        let failure = decide(&mut m, "p", &Class::Failure(2), None, Fire::Change, false);
        assert_eq!(kinds(&failure), []);
    }

    #[test]
    fn facts_survive_the_store_round_trip() {
        let record = RunRecord {
            id: 4,
            job: "p".into(),
            dry: false,
            scheduled_ms: 1,
            started_ms: 2,
            pid: None,
            ended_ms: Some(3),
            exit_code: None,
            signal: None,
            timed_out: false,
            state: "finished".into(),
            outcome: Some("error: cannot start x: no such file".into()),
            stdout_path: Some("/f/1.out".into()),
            stderr_path: Some("/f/1.err".into()),
            bytes: Some(0),
            output_hash: None,
            kept: true,
        };
        let f = Facts::from_record(&record);
        assert_eq!(
            f.class(true),
            Class::Error("cannot start x: no such file".into())
        );
        assert_eq!(kind_of(&record), "probe");
    }

    /// Pending while every command slot is held, then skipped once it gets one: the lateness of a
    /// timed run is judged when it holds a slot, not when it was queued (WS req. 56).
    #[tokio::test]
    async fn timed_runs_recheck_lateness_after_waiting_for_a_slot() {
        let command = command_settings(&fixture_shell("true", "exit 0"));
        for dry in [false, true] {
            for (trigger, consume) in [
                ("kind = \"once\"\nat = \"2030-01-01T00:00:00Z\"", true),
                (
                    "kind = \"cron\"\ncron = \"* * * * *\"\nzone = \"UTC\"",
                    false,
                ),
            ] {
                let cfg = format!("[jobs.t]\n{trigger}\n{command}dry_run = {dry}\n");
                let (ctx, _stop, _dir) = ctx_with(&cfg, "run-slot-late");
                let job = ctx.config().jobs.get("t").cloned().unwrap();
                let due = now_ms() - LATE_MS;
                // Cron's next due time is already advanced by the scheduler before it queues a run.
                let next_due_ms = Some(if consume { due } else { due + 120_000 });
                ctx.store
                    .register_jobs(vec![crate::store::JobRegistration {
                        name: job.name.clone(),
                        kind: job.kind(),
                        trigger: job.trigger.canonical(),
                        next_due_ms,
                        now_ms: due,
                        restart: false,
                        discard_dry: false,
                    }])
                    .await
                    .unwrap();
                let slots = ctx.command_slots.acquire_many(4).await.unwrap();
                let run = execute(Request {
                    claim: ctx.claim(&job).unwrap(),
                    scheduled_ms: Some(due),
                    dry,
                    consume,
                });
                tokio::pin!(run);
                assert!(
                    poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                let waiting = ctx.store.read(|r| r.job("t")).await.unwrap().unwrap();
                assert!(!waiting.held && !waiting.consumed && waiting.skipped == 0);
                drop(slots);
                let events = run.await.unwrap();
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].kind, "run.skipped");
                assert!(events[0].text.contains("60 s or more late"));
                assert_eq!(events[0].dry, dry);
                assert!(events[0].at_ms >= due + LATE_MS);
                assert_eq!(
                    ctx.store.read(|r| r.events_after(0, 10)).await.unwrap(),
                    events
                );
                assert_eq!(ctx.store.read(Reads::last_runs).await.unwrap(), []);
                assert!(!ctx.files_dir.join("runs").exists());
                let skipped = ctx.store.read(|r| r.job("t")).await.unwrap().unwrap();
                assert_eq!(skipped.skipped, 1);
                assert_eq!((skipped.held, skipped.consumed), (consume, consume));
                assert_eq!(
                    skipped.next_due_ms,
                    if consume { None } else { next_due_ms }
                );
            }
        }
    }

    /// A manual run has no scheduled occurrence, so waiting for a slot never makes it late.
    #[tokio::test]
    async fn manual_timed_runs_wait_for_a_slot_without_being_skipped() {
        let command = command_settings(&fixture_shell(
            "echo ran",
            "[Console]::Write('ran' + [char]10)",
        ));
        for trigger in [
            "kind = \"once\"\nat = \"2030-01-01T00:00:00Z\"",
            "kind = \"cron\"\ncron = \"* * * * *\"\nzone = \"UTC\"",
        ] {
            let cfg = format!("[jobs.t]\n{trigger}\n{command}");
            let (ctx, _stop, _dir) = ctx_with(&cfg, "run-manual-slot");
            let job = ctx.config().jobs.get("t").cloned().unwrap();
            let before = ctx
                .store
                .register_jobs(vec![crate::store::JobRegistration {
                    name: job.name.clone(),
                    kind: job.kind(),
                    trigger: job.trigger.canonical(),
                    next_due_ms: Some(now_ms() + 120_000),
                    now_ms: now_ms(),
                    restart: false,
                    discard_dry: false,
                }])
                .await
                .unwrap()
                .pop()
                .unwrap();
            let slots = ctx.command_slots.acquire_many(4).await.unwrap();
            let began = now_ms();
            let run = execute(Request {
                claim: ctx.claim(&job).unwrap(),
                // Jobs::run_once passes no scheduled occurrence for a manual dry tick.
                scheduled_ms: None,
                dry: true,
                consume: false,
            });
            tokio::pin!(run);
            assert!(
                poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            drop(slots);
            let events = run.await.unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].kind, "run.done");
            assert!(events[0].dry);
            assert_eq!(events[0].body.as_deref(), Some("ran\n"));
            let runs = ctx.store.read(Reads::last_runs).await.unwrap();
            assert_eq!(runs.len(), 1);
            assert!(runs[0].dry);
            assert_eq!(runs[0].exit_code, Some(0));
            assert!(runs[0].scheduled_ms >= began && runs[0].scheduled_ms <= runs[0].started_ms);
            let after = ctx.store.read(|r| r.job("t")).await.unwrap().unwrap();
            assert_eq!(after.skipped, 0);
            assert_eq!(
                after, before,
                "manual runs leave scheduling state untouched"
            );
        }
    }

    #[tokio::test]
    async fn timed_run_reports_output_and_failure() {
        let command = command_settings(&fixture_shell(
            "echo hello; exit 3",
            "[Console]::Write('hello' + [char]10); exit 3",
        ));
        let cfg = format!("[jobs.t]\nkind = \"once\"\nat = \"2030-01-01T00:00:00Z\"\n{command}");
        let (ctx, _stop, _dir) = ctx_with(&cfg, "run-timed");
        let job = ctx.config().jobs.get("t").cloned().unwrap();
        let events = execute(Request {
            claim: ctx.claim(&job).unwrap(),
            scheduled_ms: Some(now_ms()),
            dry: false,
            consume: false,
        })
        .await
        .unwrap();
        assert_eq!(events.len(), 1);
        let e = &events[0];
        assert_eq!(
            (e.kind.as_str(), e.severity.as_str(), e.urgent),
            ("run.done", "warning", true)
        );
        assert_eq!(e.text, "t: failed with exit 3, 6 bytes of output");
        assert_eq!(e.body.as_deref(), Some("hello\n"));
        let run = ctx.store.read(Reads::last_runs).await.unwrap().remove(0);
        assert_eq!((run.state.as_str(), run.exit_code), ("applied", Some(3)));
    }

    #[tokio::test]
    async fn probe_timeout_is_an_error_and_success_output_is_deleted() {
        let slow = fixture_shell("sleep 5", "Start-Sleep -Seconds 5");
        let (ctx, _stop, _dir) = ctx_with(
            &probe_config(&slow, "timeout = \"1s\"\nskip_identical = true\n"),
            "run-probe",
        );
        let job = ctx.config().jobs.get("p").cloned().unwrap();
        let req = |job: &Arc<Job>| Request {
            claim: ctx.claim(job).unwrap(),
            scheduled_ms: Some(1),
            dry: false,
            consume: false,
        };
        let events = execute(req(&job)).await.unwrap();
        assert_eq!(events[0].kind, "probe.error");
        assert!(events[0].text.ends_with("probe error: time limit"));
        // Same job with a quick command: first success fires (recovery note first), second is identical.
        let Work::Command { cwd, .. } = &job.work else {
            panic!("expected a command probe");
        };
        let quick = Arc::new(Job {
            work: Work::Command {
                argv: fixture_shell("echo same", "[Console]::Write('same' + [char]10)"),
                cwd: cwd.clone(),
            },
            // The one-second deadline is for the timeout case, not PowerShell startup.
            timeout: Duration::from_secs(30),
            ..(*job).clone()
        });
        let kinds: Vec<String> = execute(req(&quick))
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(
            kinds,
            ["probe.recovered", "probe.fired"],
            "runs: {:?}",
            ctx.store.read(Reads::last_runs).await.unwrap()
        );
        assert_eq!(execute(req(&quick)).await.unwrap(), []);
        let last = ctx.store.read(Reads::last_runs).await.unwrap().remove(0);
        assert!(!last.kept);
        assert!(!Path::new(last.stdout_path.as_deref().unwrap()).exists());
    }

    #[tokio::test]
    async fn probe_output_survives_a_failed_apply() {
        let argv = fixture_shell("echo same", "[Console]::Write('same' + [char]10)");
        let (ctx, _stop, dir) = ctx_with(
            &probe_config(&argv, "skip_identical = true\n"),
            "run-output-rollback",
        );
        let job = ctx.config().jobs.get("p").cloned().unwrap();
        let request = || Request {
            claim: ctx.claim(&job).unwrap(),
            scheduled_ms: None,
            dry: false,
            consume: false,
        };
        assert_eq!(execute(request()).await.unwrap()[0].kind, "probe.fired");

        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_apply BEFORE UPDATE OF state ON job_runs \
             WHEN NEW.state = 'applied' BEGIN SELECT RAISE(ABORT, 'failed apply'); END;",
        )
        .unwrap();
        assert!(
            execute(request())
                .await
                .unwrap_err()
                .to_string()
                .contains("failed apply")
        );
        let last = ctx.store.read(Reads::last_runs).await.unwrap().remove(0);
        assert_eq!(last.state, "finished");
        assert!(last.kept);
        let stdout = last.stdout_path.unwrap();
        assert_eq!(std::fs::read_to_string(&stdout).unwrap(), "same\n");

        db.execute_batch("DROP TRIGGER fail_apply").unwrap();
        recover(&ctx).await.unwrap();
        assert!(!Path::new(&stdout).exists());
    }

    /// Child half of the crash test: dies on either side of the transaction.
    #[test]
    #[ignore = "run by crash_at_run_commit as a child process"]
    fn crash_child() {
        let Ok(dir) = std::env::var("CATALY_FAULT_DIR") else {
            return;
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let dir = std::path::PathBuf::from(dir);
            let (store, _writer) =
                crate::store::Store::open(&dir.join("cataly.db"), &dir.join("backup")).unwrap();
            let argv = fixture_shell("echo up", "[Console]::Write('up' + [char]10)");
            let (ctx, _stop) = ctx_in(store, &dir, &probe_config(&argv, ""));
            let job = ctx.config().jobs.get("p").cloned().unwrap();
            let _ = execute(Request {
                claim: ctx.claim(&job).unwrap(),
                scheduled_ms: Some(1),
                dry: false,
                consume: false,
            })
            .await;
        });
        unreachable!("the fault point aborts the process");
    }

    #[tokio::test]
    async fn crash_at_run_commit() {
        for (point, committed) in [("before_run_commit", false), ("after_run_commit", true)] {
            let dir = crate::sys::fs::tests::scratch(point);
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "jobs::run::tests::crash_child",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("CATALY_FAULT", point)
                .env("CATALY_FAULT_DIR", dir.as_os_str())
                .status()
                .unwrap();
            assert!(!status.success(), "the child must die at the fault point");
            let (store, _writer) = crate::store::Store::open_in_scratch(
                &dir,
                &dir.join("cataly.db"),
                &dir.join("backup"),
            )
            .unwrap();
            let before = store.read(|r| r.events_after(0, 10)).await.unwrap();
            assert_eq!(before.len(), usize::from(committed), "{point}");
            let last = store.read(Reads::last_runs).await.unwrap().remove(0);
            assert_eq!(last.state, if committed { "applied" } else { "finished" });
            let memory = store.read(|r| r.memory("p", false)).await.unwrap();
            assert_eq!(!memory.is_empty(), committed, "{point}");
            let argv = fixture_shell("echo up", "[Console]::Write('up' + [char]10)");
            let (ctx, _stop) = ctx_in(store, &dir, &probe_config(&argv, ""));
            recover(&ctx).await.unwrap();
            let after = ctx.store.read(|r| r.events_after(0, 10)).await.unwrap();
            let kinds: Vec<&str> = after.iter().map(|e| e.kind.as_str()).collect();
            assert_eq!(kinds, ["probe.fired"], "{point}");
            let run = ctx.store.read(Reads::last_runs).await.unwrap().remove(0);
            assert_eq!(run.state, "applied");
            let memory = ctx.store.read(|r| r.memory("p", false)).await.unwrap();
            assert!(memory.iter().any(|(_, c, v)| c == "primed" && v == "0"));
        }
    }
}
