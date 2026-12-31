//! The single writer: one thread owns the only read-write connection, takes typed requests, runs the
//! ones that arrived together in one transaction (each in its own savepoint), and answers only after
//! the commit.

use std::time::Instant;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use tokio::sync::{mpsc, oneshot};

use super::read::{RUN_COLUMNS, run_from_row};
use super::{
    Apply, Delivery, EventRecord, JobPatch, JobRegistration, JobRow, MemoryWrite, NewEvent,
    Recovery, RunEnd, RunStart, StoreError,
};
use crate::sys::latency::Latency;

/// Requests waiting for the writer.
const QUEUE: usize = 256;
/// Most request steps folded into one transaction, counting each job separately.
pub(super) const BATCH: usize = 64;
/// Events kept: everything from the last 7 days, and at least the newest 1,000.
const EVENT_KEEP_MS: i64 = 7 * 24 * 3600 * 1000;
const EVENT_KEEP_MIN: i64 = 1000;
/// Finished job runs kept for 30 days; the newest run of each job is always kept.
const RUN_KEEP_MS: i64 = 30 * 24 * 3600 * 1000;

pub(crate) type Reply<T> = oneshot::Sender<Result<T, StoreError>>;

/// Every mutation the store accepts.
pub(crate) enum Request {
    RegisterJobs(Vec<JobRegistration>, Reply<Vec<JobRow>>),
    PatchJob(
        String,
        JobPatch,
        Vec<NewEvent>,
        Reply<(Vec<EventRecord>, Option<JobRow>)>,
    ),
    RunStarted(RunStart, Reply<i64>),
    RunPid(i64, i64, Reply<()>),
    RunEnded(RunEnd, Reply<()>),
    Apply(Apply, Reply<Vec<EventRecord>>),
    FollowPr {
        job: String,
        pr: String,
        lane: Option<String>,
        thread: Option<String>,
        notify_ready: Option<bool>,
        reply: Reply<()>,
    },
    Delivery {
        event_id: i64,
        destination: String,
        state: Delivery,
        detail: Option<String>,
        reply: Reply<()>,
    },
    Recover(i64, Reply<Recovery>),
    Maintain(i64, Reply<()>),
    FinishOutputCleanup {
        done: Vec<String>,
        failed: Vec<String>,
        retry_ms: i64,
        reply: Reply<()>,
    },
    Host(Box<super::host::HostWrite>, Reply<super::host::HostDone>),
    BeginModelChange {
        key: String,
        id: String,
        payload: String,
        replace: Option<String>,
        reply: Reply<()>,
    },
    FinishModelChange(String, String, Reply<()>),
    Relay(
        Box<super::relay::RelayWrite>,
        Reply<super::relay::RelayDone>,
    ),
    Lead(Box<super::lead::LeadWrite>, Reply<super::lead::LeadDone>),
    Lanes(Box<super::lanes::LaneWrite>, Reply<super::lanes::LaneDone>),
    Coord(
        Box<super::coord::CoordWrite>,
        Reply<super::coord::CoordDone>,
    ),
}

impl Request {
    fn steps(&self) -> usize {
        match self {
            Self::RegisterJobs(jobs, _) => jobs.len(),
            _ => 1,
        }
    }
}

type Finisher = Box<dyn FnOnce(Option<&StoreError>) + Send>;

pub(crate) fn start(
    conn: Connection,
    latency: Latency,
    #[cfg(test)] scratch: Option<crate::sys::fs::tests::Scratch>,
) -> Result<(mpsc::Sender<Request>, super::WriterHandle), StoreError> {
    let (tx, rx) = mpsc::channel(QUEUE);
    let handle = std::thread::Builder::new()
        .name("cataly-store".into())
        .spawn(move || {
            // In tests, the guard remains live until the SQLite connection has closed.
            #[cfg(test)]
            let _scratch = scratch;
            run(conn, rx, &latency)
        })
        .map_err(|e| StoreError::Io(format!("writer thread: {e}")))?;
    Ok((tx, handle))
}

fn run(
    mut conn: Connection,
    mut rx: mpsc::Receiver<Request>,
    latency: &Latency,
) -> Result<(), StoreError> {
    // Most commits contain just one request. Grow to a full batch only on a burst.
    let mut batch = Vec::new();
    let mut pending = None;
    while let Some(first) = pending.take().or_else(|| rx.blocking_recv()) {
        let mut remaining = BATCH.saturating_sub(first.steps());
        batch.push(first);
        while remaining > 0 {
            let Ok(next) = rx.try_recv() else { break };
            let steps = next.steps();
            if steps > remaining {
                // Keep the whole request first in line for the next commit.
                pending = Some(next);
                break;
            }
            remaining -= steps;
            batch.push(next);
        }
        let started = Instant::now();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let finishers = batch
            .drain(..)
            .map(|req| execute(&tx, req))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let committed = tx.commit().map_err(StoreError::from);
        latency.record(started.elapsed());
        let failure = committed.as_ref().err();
        for finish in finishers {
            finish(failure);
        }
        committed?;
    }
    Ok(())
}

fn execute(tx: &Transaction<'_>, req: Request) -> rusqlite::Result<Finisher> {
    match req {
        Request::Host(write, r) => step(tx, r, |t| {
            super::host::write(t, &write, crate::sys::now_ms())
        }),
        Request::BeginModelChange {
            key,
            id,
            payload,
            replace,
            reply,
        } => step(tx, reply, |t| {
            let rows = match replace {
                None => t.execute(
                    "INSERT INTO model_changes (key, id, payload) VALUES (?1, ?2, ?3)",
                    params![key, id, payload],
                ),
                Some(old) => t.execute(
                    "UPDATE model_changes SET id = ?2, payload = ?3 WHERE key = ?1 AND id = ?4",
                    params![key, id, payload, old],
                ),
            }?;
            changed_one(rows)
        }),
        Request::FinishModelChange(key, id, r) => {
            step(tx, r, |t| finish_model_change(t, &key, &id))
        }
        Request::Relay(write, r) => step(tx, r, |t| {
            super::relay::write(t, &write, crate::sys::now_ms())
        }),
        Request::Lead(write, r) => step(tx, r, |t| {
            super::lead::write(t, &write, crate::sys::now_ms())
        }),
        Request::Lanes(write, r) => step(tx, r, |t| {
            super::lanes::write(t, *write, crate::sys::now_ms())
        }),
        Request::Coord(write, r) => step(tx, r, |t| {
            super::coord::write(t, &write, crate::sys::now_ms())
        }),
        Request::RegisterJobs(jobs, reply) => register_jobs(tx, jobs, reply),
        Request::PatchJob(name, patch, events, r) => step(tx, r, |t| {
            let row = patch_job(t, &name, &patch)?;
            let records = if row.is_some() {
                append_events(t, events)?
            } else {
                Vec::new()
            };
            Ok((records, row))
        }),
        Request::RunStarted(start, r) => step(tx, r, |t| run_started(t, &start)),
        Request::RunPid(run, pid, r) => step(tx, r, |t| {
            t.execute(
                "UPDATE job_runs SET pid = ?2 WHERE id = ?1",
                params![run, pid],
            )
            .map(drop)
        }),
        Request::RunEnded(end, r) => step(tx, r, |t| run_ended(t, &end)),
        Request::Apply(apply, r) => step(tx, r, |t| apply_state(t, apply)),
        Request::FollowPr {
            job,
            pr,
            lane,
            thread,
            notify_ready,
            reply,
        } => step(tx, reply, |t| {
            follow_pr(t, &job, &pr, lane, thread, notify_ready)
        }),
        Request::Delivery {
            event_id,
            destination,
            state,
            detail,
            reply,
        } => step(tx, reply, |t| {
            delivery(t, event_id, &destination, state, detail.as_deref())
        }),
        Request::Recover(now, r) => step(tx, r, |t| recover(t, now)),
        Request::Maintain(now, r) => step(tx, r, |t| maintain(t, now)),
        Request::FinishOutputCleanup {
            done,
            failed,
            retry_ms,
            reply,
        } => step(tx, reply, |t| {
            let mut remove = t.prepare_cached("DELETE FROM output_cleanup WHERE path = ?1")?;
            let mut retry =
                t.prepare_cached("UPDATE output_cleanup SET retry_ms = ?2 WHERE path = ?1")?;
            for path in done {
                remove.execute([path])?;
            }
            for path in failed {
                retry.execute(params![path, retry_ms])?;
            }
            Ok(())
        }),
    }
}

fn register_jobs(
    tx: &Transaction<'_>,
    jobs: Vec<JobRegistration>,
    reply: Reply<Vec<JobRow>>,
) -> rusqlite::Result<Finisher> {
    let mut rows = Vec::with_capacity(jobs.len());
    for mut job in jobs {
        if reply.is_closed() {
            if !rows.is_empty() {
                break;
            }
            // Only the first registration was already queued, not a subsequent restart.
            job.restart = false;
        }
        let row = match savepoint(tx, |t| register_job(t, &job))? {
            Ok(row) => row,
            Err(e) => return Ok(finish(reply, Err(e))),
        };
        // A failed discard used to leave this job's new schedule in place.
        // Keep that boundary without a separate commit or a scheduler round-trip.
        if job.discard_dry
            && !reply.is_closed()
            && let Err(e) = savepoint(tx, |t| {
                t.prepare_cached("DELETE FROM job_memory WHERE job = ?1 AND dry = 1")?
                    .execute([&job.name])
            })?
        {
            return Ok(finish(reply, Err(e)));
        }
        rows.push(row);
    }
    Ok(finish(reply, Ok(rows)))
}

fn changed_one(rows: usize) -> rusqlite::Result<()> {
    if rows == 1 {
        Ok(())
    } else {
        Err(rusqlite::Error::StatementChangedRows(rows))
    }
}

pub(super) fn finish_model_change(
    tx: &Transaction<'_>,
    key: &str,
    id: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM model_changes WHERE key = ?1 AND id = ?2",
        params![key, id],
    )
    .and_then(changed_one)
}

/// Runs one request inside a savepoint; its reply waits for the batch commit.
fn step<T: Send + 'static>(
    tx: &Transaction<'_>,
    reply: Reply<T>,
    f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Finisher> {
    Ok(finish(reply, savepoint(tx, f)?))
}

/// A request error rolls back that step; a transaction error stops the writer.
fn savepoint<T>(
    tx: &Transaction<'_>,
    f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<rusqlite::Result<T>> {
    tx.execute_batch("SAVEPOINT request")?;
    let result = match f(tx) {
        // SQLite can roll back the entire batch. The next SAVEPOINT would then
        // start a new transaction and RELEASE would commit it on its own.
        Err(error) if tx.is_autocommit() => return Err(error),
        Err(error) => {
            tx.execute_batch("ROLLBACK TO request")?;
            Err(error)
        }
        ok => ok,
    };
    tx.execute_batch("RELEASE request")?;
    Ok(result)
}

fn finish<T: Send + 'static>(reply: Reply<T>, result: rusqlite::Result<T>) -> Finisher {
    Box::new(move |commit_error| {
        let answer = match (result, commit_error) {
            (Err(e), _) => Err(StoreError::from(e)),
            (Ok(_), Some(e)) => Err(e.clone()),
            (Ok(value), None) => Ok(value),
        };
        // A queued relay write may have no waiter. Only an unobserved failure needs reporting.
        if let Err(Err(error)) = reply.send(answer) {
            crate::log::warn(
                "store write failed after its caller left",
                &[("error", &error)],
            );
        }
    })
}

pub(super) fn append_events(
    tx: &Transaction<'_>,
    events: Vec<NewEvent>,
) -> rusqlite::Result<Vec<EventRecord>> {
    if events.is_empty() {
        return Ok(Vec::new());
    }
    let mut insert = tx.prepare_cached(
        "INSERT INTO events (at_ms, job, subject, kind, severity, text, body, body_path, urgent, dry, fields) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?;
    let mut route = tx.prepare_cached(
        "INSERT INTO event_deliveries (event_id, destination, state, updated_ms) VALUES (?1, ?2, 'waiting', ?3)",
    )?;
    let mut out = Vec::with_capacity(events.len());
    for e in events {
        insert.execute(params![
            e.at_ms,
            e.job,
            e.subject,
            e.kind,
            e.severity,
            e.text,
            e.body,
            e.body_path,
            e.urgent,
            e.dry,
            e.fields
        ])?;
        let id = tx.last_insert_rowid();
        for dest in &e.destinations {
            route.execute(params![id, dest, e.at_ms])?;
        }
        out.push(EventRecord {
            id,
            at_ms: e.at_ms,
            job: e.job,
            subject: e.subject,
            kind: e.kind.to_string(),
            severity: e.severity.to_string(),
            text: e.text,
            body: e.body,
            body_path: e.body_path,
            urgent: e.urgent,
            dry: e.dry,
            fields: e.fields,
        });
    }
    Ok(out)
}

fn job_row(tx: &Transaction<'_>, name: &str) -> rusqlite::Result<Option<JobRow>> {
    tx.prepare_cached(&format!(
        "SELECT {} FROM jobs WHERE name = ?1",
        super::read::JOB_COLUMNS
    ))?
    .query_row([name], super::read::job_from_row)
    .optional()
}

fn register_job(tx: &Transaction<'_>, reg: &JobRegistration) -> rusqlite::Result<JobRow> {
    match job_row(tx, &reg.name)? {
        Some(row) if row.trigger == reg.trigger && row.kind == reg.kind => {
            if !reg.restart || row.consumed || row.next_due_ms == reg.next_due_ms {
                return Ok(row);
            }
            tx.prepare_cached("UPDATE jobs SET next_due_ms = ?2 WHERE name = ?1")?
                .execute(params![reg.name, reg.next_due_ms])?;
        }
        Some(row) => {
            // A changed trigger starts the schedule afresh unless this name was already consumed.
            // Consumption and holds stay even when the kind changes.
            let next = if row.consumed { None } else { reg.next_due_ms };
            tx.prepare_cached(
                "UPDATE jobs SET kind = ?2, trigger = ?3, next_due_ms = ?4 WHERE name = ?1",
            )?
            .execute(params![reg.name, reg.kind, reg.trigger, next])?;
        }
        None => {
            tx.prepare_cached(
                "INSERT INTO jobs (name, kind, trigger, next_due_ms, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                reg.name,
                reg.kind,
                reg.trigger,
                reg.next_due_ms,
                reg.now_ms
            ])?;
        }
    }
    job_row(tx, &reg.name)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

fn patch_job(tx: &Transaction<'_>, name: &str, p: &JobPatch) -> rusqlite::Result<Option<JobRow>> {
    let Some(row) = job_row(tx, name)? else {
        return Ok(None);
    };
    tx.execute(
        "UPDATE jobs SET held = ?2, consumed = ?3, needs_ack = ?4, next_due_ms = ?5, skipped = skipped + ?6 \
         WHERE name = ?1",
        params![
            name,
            p.held.unwrap_or(row.held),
            p.consumed.unwrap_or(row.consumed),
            p.needs_ack.unwrap_or(row.needs_ack),
            p.next_due_ms.unwrap_or(row.next_due_ms),
            p.add_skipped,
        ],
    )?;
    job_row(tx, name)
}

fn run_started(tx: &Transaction<'_>, s: &RunStart) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT INTO job_runs (job, dry, scheduled_ms, started_ms, state, stdout_path, stderr_path) \
         VALUES (?1, ?2, ?3, ?4, 'running', ?5, ?6)",
        params![s.job, s.dry, s.scheduled_ms, s.started_ms, s.stdout_path, s.stderr_path],
    )?;
    let id = tx.last_insert_rowid();
    if s.consume {
        tx.execute(
            "UPDATE jobs SET consumed = 1, held = 1, next_due_ms = NULL WHERE name = ?1",
            [&s.job],
        )?;
    }
    Ok(id)
}

fn run_ended(tx: &Transaction<'_>, e: &RunEnd) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE job_runs SET ended_ms = ?2, exit_code = ?3, signal = ?4, timed_out = ?5, bytes = ?6, \
         output_hash = ?7, outcome = ?8, state = ?9 WHERE id = ?1",
        params![
            e.run,
            e.ended_ms,
            e.exit_code,
            e.signal,
            e.timed_out,
            e.bytes,
            e.output_hash,
            e.outcome,
            if e.broken { "broken" } else { "finished" },
        ],
    )?;
    if e.broken {
        tx.execute(
            "UPDATE jobs SET held = 1, needs_ack = 1 WHERE name = (SELECT job FROM job_runs WHERE id = ?1) \
             AND (SELECT dry FROM job_runs WHERE id = ?1) = 0",
            [e.run],
        )?;
    }
    Ok(())
}

fn write_memory(tx: &Transaction<'_>, writes: &[MemoryWrite]) -> rusqlite::Result<()> {
    let now = crate::sys::now_ms();
    for w in writes {
        match &w.value {
            Some(value) => tx.prepare_cached(
                "INSERT INTO job_memory (job, subject, condition, dry, value, updated_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (job, subject, condition, dry) \
                 DO UPDATE SET value = excluded.value, updated_ms = excluded.updated_ms",
            )?
            .execute(params![w.job, w.subject, w.condition, w.dry, value, now])?,
            None => tx.prepare_cached(
                "DELETE FROM job_memory WHERE job = ?1 AND subject = ?2 AND condition = ?3 AND dry = ?4",
            )?
            .execute(params![w.job, w.subject, w.condition, w.dry])?,
        };
    }
    Ok(())
}

/// In-flight ticks must distinguish re-follows and re-enables in the same millisecond.
fn follow_stamp() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};

    static NEXT: AtomicI64 = AtomicI64::new(0);
    NEXT.fetch_max(crate::sys::now_ms(), Ordering::Relaxed);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn follow_pr(
    tx: &Transaction<'_>,
    job: &str,
    pr: &str,
    lane: Option<String>,
    thread: Option<String>,
    notify_ready: Option<bool>,
) -> rusqlite::Result<()> {
    use crate::jobs::owner::pr::{FOLLOW, FOLLOW_STATE, LINK, Link, READY, ready_for_follow};

    let read = |condition: &str| -> rusqlite::Result<Option<String>> {
        tx.prepare_cached(
            "SELECT value FROM job_memory WHERE job = ?1 AND subject = ?2 AND condition = ?3 AND dry = 0",
        )?
        .query_row(params![job, pr, condition], |r| r.get(0))
        .optional()
    };
    let write = |condition: &str, value| MemoryWrite {
        job: job.into(),
        subject: pr.into(),
        condition: condition.into(),
        dry: false,
        value,
    };
    let mut changes = Vec::new();
    let current = read(FOLLOW)?;
    let fresh = current.is_none();
    let since = if let Some(start) = current {
        start
    } else {
        let start = follow_stamp().to_string();
        // An older version may have left state behind after unfollow.
        changes.extend(FOLLOW_STATE.map(|key| write(key, None)));
        changes.push(write(FOLLOW, Some(start.clone())));
        start
    };
    if notify_ready == Some(true) {
        if fresh || !read(READY)?.is_some_and(|ticket| ready_for_follow(&ticket, &since)) {
            changes.push(write(READY, Some(format!("{since}:{}", follow_stamp()))));
        }
    } else if notify_ready == Some(false) && !fresh {
        changes.push(write(READY, None));
    }
    // A preference alone leaves a live link in place. A plain follow still replaces it.
    if fresh || lane.is_some() || notify_ready.is_none() {
        let link = lane
            .map(|lane| {
                serde_json::to_string(&Link {
                    lane,
                    thread,
                    since,
                })
            })
            .transpose()
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        changes.push(write(LINK, link));
    }
    write_memory(tx, &changes)
}

/// Every PR change writes its cursor or failure state. Check each changed subject once,
/// in the same transaction as its events, leaving other PRs and job bookkeeping alone.
fn retain_followed(tx: &Transaction<'_>, a: &mut Apply) -> rusqlite::Result<()> {
    use crate::jobs::event::EventKind;
    use crate::jobs::owner::pr::{self, FOLLOW, LINK, READY};

    let mut checked = std::collections::HashMap::new();
    let mut current = tx.prepare_cached(
        "SELECT (SELECT value FROM job_memory WHERE job=?1 AND subject=?2 AND dry=?3 AND condition=?5), \
                (SELECT value FROM job_memory WHERE job=?1 AND subject=?2 AND dry=?3 AND condition=?6) \
         FROM job_memory WHERE job=?1 AND subject=?2 AND dry=?3 AND condition=?7 AND value=?4",
    )?;
    for w in &a.memory {
        let Some((pr, start)) = a.pr_follows.remove_entry(&w.subject) else {
            continue;
        };
        let key = params![w.job, w.subject, w.dry, start, LINK, READY, FOLLOW];
        // No row: that follow ended. A NULL link still belongs to a live follow.
        let follow = current
            .query_row(key, |r| {
                let link: Option<String> = r.get(0)?;
                let ready: Option<String> = r.get(1)?;
                let same_ticket = ready.as_ref().is_some_and(|ticket| {
                    pr::ready_for_follow(ticket, &start) && a.pr_ready.get(&pr) == Some(ticket)
                });
                Ok((link, same_ticket))
            })
            .optional()?;
        checked.insert(pr, follow.map(|(link, ready)| (start, link, ready)));
    }
    a.memory
        .retain(|w| !matches!(checked.get(&w.subject), Some(None)));
    a.events.retain_mut(|e| match checked.get(&e.subject) {
        None => true,
        Some(None) => false,
        Some(Some((start, link, same_ticket))) => {
            // A toggle invalidates only this notice, never other feedback or the cursor.
            if !same_ticket && e.kind == EventKind::PrReadyForReview.name() {
                return false;
            }
            let original = a.pr_links.get(&e.subject).map(String::as_str);
            pr::route(e, start, original, link.as_deref(), a.pr_destinations);
            true
        }
    });
    Ok(())
}

fn apply_state(tx: &Transaction<'_>, mut a: Apply) -> rusqlite::Result<Vec<EventRecord>> {
    if !a.pr_follows.is_empty() {
        retain_followed(tx, &mut a)?;
    }
    write_memory(tx, &a.memory)?;
    if let Some(run) = a.run {
        tx.execute(
            "UPDATE job_runs SET state = 'applied', outcome = COALESCE(?2, outcome) WHERE id = ?1",
            params![run, a.outcome],
        )?;
    }
    if let Some((name, next)) = a.next_due {
        tx.execute(
            "UPDATE jobs SET next_due_ms = ?2 WHERE name = ?1",
            params![name, next],
        )?;
    }
    let records = append_events(tx, a.events)?;
    if !a.outputs_dropped.is_empty() {
        let mut release = tx.prepare_cached(
            "UPDATE job_runs SET kept = 0 WHERE id = ?1 AND kept = 1 \
             RETURNING stdout_path, stderr_path",
        )?;
        let mut paths = Vec::new();
        for run in a.outputs_dropped {
            if let Some(pair) = release.query_row([run], output_paths).optional()? {
                paths.extend(pair.into_iter().flatten());
            }
        }
        queue_released_outputs(tx, paths)?;
    }
    Ok(records)
}

fn output_paths(row: &rusqlite::Row<'_>) -> rusqlite::Result<[Option<String>; 2]> {
    Ok([row.get(0)?, row.get(1)?])
}

fn queue_released_outputs(tx: &Transaction<'_>, paths: Vec<String>) -> rusqlite::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut queue = tx.prepare_cached(
        "INSERT INTO output_cleanup (path) SELECT ?1 \
         WHERE NOT EXISTS (SELECT 1 FROM events WHERE body_path = ?1) \
           AND NOT EXISTS (SELECT 1 FROM job_runs WHERE kept = 1 AND stdout_path = ?1) \
           AND NOT EXISTS (SELECT 1 FROM job_runs WHERE kept = 1 AND stderr_path = ?1) \
         ON CONFLICT (path) DO NOTHING",
    )?;
    for path in paths {
        queue.execute([path])?;
    }
    Ok(())
}

fn delivery(
    tx: &Transaction<'_>,
    event_id: i64,
    destination: &str,
    state: Delivery,
    detail: Option<&str>,
) -> rusqlite::Result<()> {
    let now = crate::sys::now_ms();
    match state {
        // Compare the proof before consuming the only retry. Older `detail` fields contain
        // plain reasons; they are not accepted as proof by the router.
        Delivery::Attempting => tx
            .execute(
                "UPDATE event_deliveries SET state = 'attempting', retry_done = (state = 'uncertain'), \
                 attempted_ms = COALESCE(attempted_ms, ?4), detail = ?3, updated_ms = ?4 \
                 WHERE event_id = ?1 AND destination = ?2 AND retry_done = 0 \
                 AND (state = 'waiting' OR (state = 'uncertain' AND \
                     (detail = ?3 OR substr(detail, 1, instr(detail, char(10)) - 1) = ?3)))",
                params![event_id, destination, detail, now],
            )
            .and_then(changed_one),
        Delivery::Resolved => tx
            .execute(
                "UPDATE event_deliveries SET detail = ?3, updated_ms = ?4 \
                 WHERE event_id = ?1 AND destination = ?2 AND state = 'attempting' \
                 AND retry_done = 0 AND detail IS NULL",
                params![event_id, destination, detail, now],
            )
            .and_then(changed_one),
        // During the first uncertain attempt, keep the proof as the first line of the receipt.
        // Settlement replaces it with the ordinary human-readable detail.
        _ => tx
            .execute(
                "UPDATE event_deliveries SET state = ?3, retry_done = retry_done OR ?6, \
                 detail = CASE WHEN ?3 = 'uncertain' AND NOT ?6 AND detail IS NOT NULL \
                               THEN detail || char(10) || COALESCE(?4, '') ELSE ?4 END, \
                 updated_ms = ?5 WHERE event_id = ?1 AND destination = ?2",
                params![
                    event_id,
                    destination,
                    state.as_str(),
                    detail,
                    now,
                    state == Delivery::UncertainFinal,
                ],
            )
            .map(drop),
    }
}

fn recover(tx: &Transaction<'_>, now: i64) -> rusqlite::Result<Recovery> {
    // The parameter alone cannot prove membership in the job_runs_open partial index.
    let mut stmt = tx.prepare(&format!(
        "SELECT {RUN_COLUMNS} FROM job_runs WHERE state IN ('running', 'finished') AND state = ?1 ORDER BY id"
    ))?;
    let mut select = |state: &str| -> rusqlite::Result<Vec<super::RunRecord>> {
        stmt.query_map([state], run_from_row)?.collect()
    };
    let broken = select("running")?;
    for run in &broken {
        tx.execute(
            "UPDATE job_runs SET state = 'broken', ended_ms = COALESCE(ended_ms, ?2), \
             outcome = COALESCE(outcome, 'broken off') WHERE id = ?1",
            params![run.id, now],
        )?;
        if !run.dry {
            tx.execute(
                "UPDATE jobs SET held = 1, needs_ack = 1 WHERE name = ?1",
                [&run.job],
            )?;
        }
    }
    let unapplied = select("finished")?;
    let uncertain_deliveries = tx.execute(
        "UPDATE event_deliveries SET state = 'uncertain', \
         detail = CASE WHEN retry_done = 0 THEN COALESCE(detail, 'hub stopped during the attempt') \
                       ELSE 'hub stopped during the replay' END, \
         updated_ms = ?1 WHERE state = 'attempting'",
        [now],
    )?;
    Ok(Recovery {
        broken,
        unapplied,
        uncertain_deliveries,
    })
}

fn maintain(tx: &Transaction<'_>, now: i64) -> rusqlite::Result<()> {
    super::host::maintain(tx, now)?;
    let pruned =
        "FROM events WHERE at_ms < ?1 AND id <= (SELECT COALESCE(MAX(id), 0) FROM events) - ?2";
    let cutoff = (now - EVENT_KEEP_MS, EVENT_KEEP_MIN);
    super::relay::expire_progress(tx, pruned, cutoff)?;
    super::relay::maintain(tx, now)?;
    let mut files = tx
        .prepare(&format!(
            "SELECT body_path {pruned} AND body_path IS NOT NULL"
        ))?
        .query_map(cutoff, |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    tx.execute(&format!("DELETE {pruned}"), cutoff)?;
    tx.execute(
        "DELETE FROM meta WHERE key GLOB 'lead_retry:*' \
         AND NOT EXISTS (SELECT 1 FROM events WHERE id = meta.value)",
        [],
    )?;
    let old = "FROM job_runs AS r WHERE r.state IN ('applied', 'broken') AND r.started_ms < ?1 \
               AND r.id < (SELECT MAX(id) FROM job_runs WHERE job = r.job)";
    {
        let mut stmt = tx.prepare(&format!(
            "SELECT stdout_path, stderr_path {old} AND kept = 1"
        ))?;
        let rows = stmt.query_map([now - RUN_KEEP_MS], output_paths)?;
        for row in rows {
            files.extend(row?.into_iter().flatten());
        }
    }
    tx.execute(&format!("DELETE {old}"), [now - RUN_KEEP_MS])?;
    queue_released_outputs(tx, files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn toggling_ready_during_a_tick_suppresses_only_the_old_notice() {
        use crate::jobs::event::EventKind;
        use crate::jobs::owner::pr::{FOLLOW, READY};
        use crate::store::tests::{event, open_temp};

        const PR: &str = "o/r#1";
        let (store, _writer, _dir) = open_temp("pr-ready");
        let read = |key: &'static str| store.read(move |r| r.memory_value("watch", PR, key, false));
        let toggle = |flag| store.follow_pr("watch", PR, None, None, Some(flag));
        toggle(true).await.unwrap();
        let start = read(FOLLOW).await.unwrap().unwrap();
        let ticket = read(READY).await.unwrap().unwrap();
        let notice = |kind: EventKind| NewEvent {
            subject: PR.into(),
            ..event("watch", kind.name(), &[])
        };
        let tick = Apply {
            pr_follows: [(PR.into(), start)].into(),
            pr_ready: [(PR.into(), ticket)].into(),
            memory: vec![MemoryWrite {
                job: "watch".into(),
                subject: PR.into(),
                condition: "cursor".into(),
                dry: false,
                value: Some("new cursor".into()),
            }],
            events: vec![
                notice(EventKind::PrReadyForReview),
                notice(EventKind::PrFeedback),
            ],
            ..Apply::default()
        };

        toggle(false).await.unwrap();
        assert_eq!(read(READY).await.unwrap(), None);
        toggle(true).await.unwrap();
        let next = read(READY).await.unwrap().unwrap();
        let mut current = tick.clone();
        current.pr_ready.insert(PR.into(), next);
        let stale = store.commit(tick).await.unwrap();
        assert!(matches!(&stale[..], [e] if e.kind == "pr.feedback"));
        assert_eq!(read("cursor").await.unwrap().as_deref(), Some("new cursor"));

        // An idempotent enable and a plain follow must not invalidate a current notice.
        toggle(true).await.unwrap();
        store
            .follow_pr("watch", PR, None, None, None)
            .await
            .unwrap();
        let kept = store.commit(current).await.unwrap();
        assert!(matches!(&kept[..], [e, _] if e.kind == "pr.ready_for_review"));
    }

    #[tokio::test]
    async fn pruning_retires_only_retries_whose_event_is_gone() {
        use crate::store::lead::LeadWrite;
        use crate::store::tests::{event, open_temp};
        let (store, _writer, _dir) = open_temp("retry-pruning");
        let events = (0..=EVENT_KEEP_MIN)
            .map(|_| event("hub", "timer.fired", &[]))
            .collect();
        let stored = store.append_events(events).await.unwrap();
        let first = stored.first().unwrap().id;
        let last = stored.last().unwrap().id;
        store
            .lead(LeadWrite::RoutePage {
                through: last,
                refused: vec![first, last],
            })
            .await
            .unwrap();
        store.maintain(EVENT_KEEP_MS + 2).await.unwrap();
        let pending = store
            .read(crate::store::Reads::refused_events)
            .await
            .unwrap();
        assert_eq!(pending, [last]);
    }

    #[test]
    fn registration_stops_at_failure_or_cancellation_without_losing_the_prefix() {
        let dir = crate::sys::fs::tests::scratch("register-prefix");
        let path = dir.join("cataly.db");
        let mut db = Connection::open(&path).unwrap();
        crate::store::schema::migrate(&mut db, &dir.join("backup")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_job AFTER INSERT ON jobs WHEN NEW.name = 'bad' \
             BEGIN SELECT RAISE(FAIL, 'bad job'); END;",
        )
        .unwrap();

        let (tx, rx) = mpsc::channel(3);
        let enqueue = |names: &[&str]| {
            let jobs = names
                .iter()
                .map(|name| JobRegistration {
                    name: (*name).into(),
                    kind: "probe",
                    trigger: "probe every 30s".into(),
                    next_due_ms: Some(10),
                    now_ms: 10,
                    restart: false,
                    discard_dry: false,
                })
                .collect();
            let (reply, answer) = oneshot::channel();
            tx.blocking_send(Request::RegisterJobs(jobs, reply))
                .unwrap();
            answer
        };
        let failed = enqueue(&["first", "bad", "last"]);
        // This request must carry over to the next transaction without letting a hold pass it.
        let mut cancelled = ["cancelled"; BATCH];
        cancelled[0] = "queued";
        drop(enqueue(&cancelled));
        let (reply, confirmation) = oneshot::channel();
        let hold = JobPatch {
            held: Some(true),
            ..JobPatch::default()
        };
        tx.blocking_send(Request::PatchJob("queued".into(), hold, Vec::new(), reply))
            .unwrap();
        drop(tx);
        run(db, rx, &Latency::default()).unwrap();
        assert!(matches!(
            failed.blocking_recv().unwrap(),
            Err(StoreError::Sql(_))
        ));
        let (_, row) = confirmation.blocking_recv().unwrap().unwrap();
        assert!(row.unwrap().held);
        let db = Connection::open(path).unwrap();
        let names = db
            .prepare("SELECT name FROM jobs ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(names, ["first", "queued"]);
    }

    #[test]
    fn failed_dry_discard_keeps_the_new_schedule_but_stops_the_tail() {
        for stored in ["probe every 30s", "probe every 60s"] {
            let dir = crate::sys::fs::tests::scratch("discard-fail");
            let mut db = Connection::open_in_memory().unwrap();
            crate::store::schema::migrate(&mut db, &dir.join("backup")).unwrap();
            db.execute(
                "INSERT INTO jobs (name, kind, trigger, held, next_due_ms, skipped, created_ms)
                 VALUES ('bad', 'probe', ?1, 1, 1, 3, 1)",
                [stored],
            )
            .unwrap();
            // FAIL keeps earlier deletes. Fail on the second dry row in either scan order.
            db.execute_batch(
                "INSERT INTO job_memory (job, subject, condition, dry, value, updated_ms) VALUES
                 ('first', 's', 'c', 1, 'dry', 1), ('first', 's', 'c', 0, 'live', 1),
                 ('bad', 'a', 'c', 1, 'dry', 1), ('bad', 'z', 'c', 1, 'dry', 1),
                 ('last', 's', 'c', 1, 'dry', 1);
                 CREATE TRIGGER fail_discard BEFORE DELETE ON job_memory
                 WHEN OLD.job = 'bad'
                  AND (SELECT COUNT(*) FROM job_memory WHERE job = 'bad' AND dry = 1) = 1
                 BEGIN SELECT RAISE(FAIL, 'dry discard'); END;",
            )
            .unwrap();
            let jobs = ["first", "bad", "last"].map(|name| JobRegistration {
                name: name.into(),
                kind: "probe",
                trigger: "probe every 30s".into(),
                next_due_ms: Some(10),
                now_ms: 10,
                restart: name == "bad",
                discard_dry: true,
            });
            let (reply, result) = oneshot::channel();
            let tx = db.transaction().unwrap();
            let finish = register_jobs(&tx, jobs.into(), reply).unwrap();
            tx.commit().unwrap();
            finish(None);
            assert!(matches!(
                result.blocking_recv().unwrap(),
                Err(StoreError::Sql(_))
            ));

            let reads = crate::store::Reads(db);
            let bad = reads.job("bad").unwrap().unwrap();
            assert_eq!(bad.trigger, "probe every 30s");
            assert_eq!(bad.next_due_ms, Some(10));
            assert!(bad.held);
            assert_eq!(bad.skipped, 3);
            assert_eq!(reads.memory("bad", true).unwrap().len(), 2);
            assert!(reads.job("first").unwrap().is_some());
            assert_eq!(reads.memory_value("first", "s", "c", true).unwrap(), None);
            assert_eq!(reads.memory("first", false).unwrap().len(), 1);
            assert!(reads.job("last").unwrap().is_none());
            assert_eq!(reads.memory("last", true).unwrap().len(), 1);
        }
    }

    #[test]
    fn a_rolled_back_batch_cannot_commit_its_tail() {
        let dir = crate::sys::fs::tests::scratch("writer-rollback");
        let path = dir.join("cataly.db");
        let mut db = Connection::open(&path).unwrap();
        crate::store::schema::migrate(&mut db, &dir.join("backup")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER abort_batch BEFORE INSERT ON events WHEN NEW.job = 'bad' \
             BEGIN SELECT RAISE(ROLLBACK, 'batch lost'); END;",
        )
        .unwrap();

        // Queue before starting the writer so all three requests share the transaction.
        let (tx, rx) = mpsc::channel(3);
        let mut replies = Vec::new();
        for job in ["first", "bad", "last"] {
            let (reply, answer) = oneshot::channel();
            let apply = Apply {
                events: vec![crate::store::tests::event(job, "run.done", &[])],
                ..Apply::default()
            };
            tx.blocking_send(Request::Apply(apply, reply)).unwrap();
            replies.push(answer);
        }
        drop(tx);
        assert!(run(db, rx, &Latency::default()).is_err());
        for answer in replies {
            assert!(!matches!(answer.blocking_recv(), Ok(Ok(_))));
        }
        let db = Connection::open(path).unwrap();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
}
