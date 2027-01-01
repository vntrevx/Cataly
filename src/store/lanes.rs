//! Lane records, revisions, reports and the thread journal. Each write is one transaction.

use rusqlite::{OptionalExtension, Row, Transaction, params};
use serde::Serialize;

use super::Reads;
use super::host::episode;

/// The relay state of a report held because its thread is Cataly's (EVR req. 21, 24).
pub(crate) const HELD_FOR_CATALY: &str = "held: Cataly's thread";

/// One lane row: the JSON record plus the columns listings filter on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneRow {
    pub(crate) key: String,
    pub(crate) state: String,
    pub(crate) outcome: Option<String>,
    pub(crate) thread: Option<String>,
    pub(crate) opened_ms: i64,
    pub(crate) closed_ms: Option<i64>,
    pub(crate) revision: i64,
    pub(crate) record: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct HistoryRow {
    pub(crate) at_ms: i64,
    pub(crate) state: String,
    pub(crate) note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ReportRow {
    pub(crate) key: String,
    pub(crate) number: i64,
    pub(crate) run_id: String,
    pub(crate) at_ms: i64,
    pub(crate) kind: String,
    pub(crate) text: String,
    pub(crate) summary: Option<String>,
    pub(crate) new_items: i64,
    pub(crate) relay: String,
    /// The stored evidence JSON: files, calls and the attachments the thread post carries.
    #[serde(skip)]
    pub(crate) evidence: String,
}

/// List and voice reads need the latest text, not every report's attachment evidence.
pub(crate) struct LatestReport {
    pub(crate) key: String,
    pub(crate) run_id: String,
    pub(crate) at_ms: i64,
    pub(crate) kind: String,
    pub(crate) text: String,
}

impl From<ReportRow> for LatestReport {
    fn from(row: ReportRow) -> Self {
        Self {
            key: row.key,
            run_id: row.run_id,
            at_ms: row.at_ms,
            kind: row.kind,
            text: row.text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JournalRow {
    pub(crate) source: String,
    pub(crate) lane: String,
    pub(crate) parent: String,
    pub(crate) operation: String,
    pub(crate) state: String,
    pub(crate) thread: Option<String>,
}

/// The revision a write expects, (`opened_ms`, history length).
pub(crate) type Revision = (i64, i64);

/// Every lane mutation.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LaneWrite {
    /// Writes the record. `expect: None` creates it (refused when the key exists); otherwise the
    /// stored revision must equal `expect`. `note` appends a history entry (a state change).
    Save {
        key: String,
        state: String,
        outcome: Option<String>,
        thread: Option<String>,
        opened_ms: i64,
        closed_ms: Option<i64>,
        record: String,
        expect: Option<Revision>,
        note: Option<String>,
        owner: Option<super::lead::OwnerAdmission>,
    },
    /// Append a notice only when its lane revision advances.
    SaveWithNotice {
        save: Box<LaneWrite>,
        notice: super::NewEvent,
    },
    /// The pending note, owner admission and recovery clock belong to one request.
    BeginReopen {
        save: Box<LaneWrite>,
        session_id: String,
        started_ms: i64,
    },
    /// Commit the pin, release its journal and resume interrupted work in one savepoint.
    ModelSave {
        save: Box<LaneWrite>,
        change: Option<(String, String)>,
        resume: Option<Box<super::host::Admit>>,
    },
    /// A start that failed before anything reached the agent (LANE req. 16).
    Delete {
        key: String,
        expect: Revision,
    },
    Dedupe {
        request_id: String,
        digest: String,
        key: String,
    },
    DedupeOutcome {
        request_id: String,
        key: String,
        outcome: String,
    },
    CancelQueued {
        key: String,
        kind: String,
        unallocated_workspace: Option<String>,
        request_id: Option<String>,
    },
    Report {
        key: String,
        run_id: String,
        kind: String,
        text: String,
        summary: Option<String>,
        evidence: String,
        /// (identity, hash) of each attached item.
        items: Vec<(String, String)>,
        relay: String,
    },
    Relay {
        key: String,
        number: i64,
        relay: String,
    },
    /// Hold the exact unposted report chosen at recovery and write its lead notice together.
    HoldUnpostedReport {
        key: String,
        run_id: String,
        number: i64,
        thread: String,
        notice: Box<super::NewEvent>,
    },
    Journal {
        source: String,
        lane: String,
        parent: String,
        operation: String,
        state: String,
        thread: Option<String>,
    },
    JournalDrop {
        source: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaneDone {
    Done,
    /// The revision now stored.
    Saved(Revision),
    /// A report: its number and how many attached items were new.
    Report {
        number: i64,
        new_items: i64,
    },
    Refused(String),
}

/// The refusal of a write that met another revision (LANE req. 30).
pub(crate) const MOVED_ON: &str = "the work session moved on";

fn revision(tx: &Transaction<'_>, key: &str) -> rusqlite::Result<Option<Revision>> {
    tx.query_row(
        "SELECT opened_ms, revision FROM lanes WHERE key = ?1",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Counts attached items whose hash differs from the one last recorded for this run, and records
/// them (EVR req. 15).
fn novelty(
    tx: &Transaction<'_>,
    key: &str,
    run: &str,
    items: &[(String, String)],
) -> rusqlite::Result<i64> {
    let mut new = 0;
    for (ident, hash) in items {
        let seen: Option<String> = tx
            .query_row(
                "SELECT hash FROM evidence_seen WHERE key = ?1 AND run_id = ?2 AND ident = ?3",
                params![key, run, ident],
                |r| r.get(0),
            )
            .optional()?;
        if seen.as_deref() != Some(hash.as_str()) {
            new += 1;
            tx.execute(
                "INSERT INTO evidence_seen (key, run_id, ident, hash) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (key, run_id, ident) DO UPDATE SET hash = excluded.hash",
                params![key, run, ident, hash],
            )?;
        }
    }
    Ok(new)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn write(tx: &Transaction<'_>, w: LaneWrite, now: i64) -> rusqlite::Result<LaneDone> {
    Ok(match w {
        LaneWrite::SaveWithNotice { save, notice } => {
            if !matches!(save.as_ref(), LaneWrite::Save { note: Some(_), .. }) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let result = write(tx, *save, now)?;
            if matches!(result, LaneDone::Saved(_)) {
                super::writer::append_events(tx, vec![notice])?;
            }
            result
        }
        LaneWrite::BeginReopen {
            save,
            session_id,
            started_ms,
        } => {
            let LaneWrite::Save { key, .. } = save.as_ref() else {
                return Err(rusqlite::Error::InvalidQuery);
            };
            let reset = episode::Change::Begin {
                target: format!("lane:{key}"),
                session_id,
                mode: episode::Begin::Reset,
            };
            let result = write(tx, *save, now)?;
            if matches!(result, LaneDone::Saved(_)) {
                episode::write(tx, &reset, started_ms)?;
            }
            result
        }
        LaneWrite::ModelSave {
            save,
            change,
            resume,
        } => {
            if !matches!(save.as_ref(), LaneWrite::Save { .. }) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let result = write(tx, *save, now)?;
            // A refusal leaves the reservation intact. A stale id fails the entire savepoint,
            // rolling back the lane and any history entry along with it.
            if matches!(result, LaneDone::Saved(_)) {
                if let Some((key, id)) = change {
                    super::writer::finish_model_change(tx, &key, &id)?;
                }
                if let Some(resume) = resume {
                    super::host::admit(tx, &resume, now)?;
                }
            }
            result
        }
        LaneWrite::Save {
            key,
            state,
            outcome,
            thread,
            opened_ms,
            closed_ms,
            record,
            expect,
            note,
            owner,
        } => {
            let stored = revision(tx, &key)?;
            let mut length = match (stored, expect) {
                (None, None) => 0,
                (Some(_), None) => return Ok(LaneDone::Refused("the key is in use".into())),
                (Some(s), Some(e)) if s == e => s.1,
                _ => return Ok(LaneDone::Refused(MOVED_ON.into())),
            };
            if let Some(owner) = owner
                && let super::lead::LeadDone::Refused(why) =
                    super::lead::spend_once(tx, &owner, now)?
            {
                return Ok(LaneDone::Refused(why));
            }
            if let Some(note) = note {
                length += 1;
                tx.execute(
                    "INSERT INTO lane_history (key, seq, at_ms, state, note) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![key, length, now, state, note],
                )?;
            }
            tx.execute(
                "INSERT INTO lanes (key, state, outcome, thread, opened_ms, closed_ms, revision, record) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT (key) DO UPDATE SET state = excluded.state, outcome = excluded.outcome, \
                 thread = excluded.thread, opened_ms = excluded.opened_ms, closed_ms = excluded.closed_ms, \
                 revision = excluded.revision, record = excluded.record",
                params![key, state, outcome, thread, opened_ms, closed_ms, length, record],
            )?;
            if state == "closed" {
                // The update report also reads episodes directly. Retain the attempt
                // identity for cleanup, but never advertise a retry after close.
                tx.execute(
                    "UPDATE startup_episodes SET state = 'cancelled', next_ms = NULL \
                     WHERE target = 'lane:' || ?1 AND state = 'active'",
                    [&key],
                )?;
            }
            LaneDone::Saved((opened_ms, length))
        }
        LaneWrite::Delete { key, expect } => {
            if revision(tx, &key)? != Some(expect) {
                return Ok(LaneDone::Refused(MOVED_ON.into()));
            }
            tx.execute("DELETE FROM lanes WHERE key = ?1", [&key])?;
            tx.execute("DELETE FROM lane_history WHERE key = ?1", [key])?;
            LaneDone::Done
        }
        LaneWrite::Dedupe {
            request_id,
            digest,
            key,
        } => {
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO open_dedupe (request_id, digest, key, created_ms) VALUES (?1, ?2, ?3, ?4)",
                params![request_id, digest, key, now],
            )?;
            if inserted == 0 && !tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM open_dedupe WHERE request_id = ?1 AND digest = ?2 AND key = ?3)",
                params![request_id, digest, key], |row| row.get::<_, bool>(0),
            )? {
                return Ok(LaneDone::Refused("this request ID was used for an open with other inputs".into()));
            }
            LaneDone::Done
        }
        LaneWrite::DedupeOutcome {
            request_id,
            key,
            outcome,
        } => {
            tx.execute(
                "UPDATE open_dedupe SET outcome = ?2 WHERE request_id = ?1 AND key = ?3",
                params![request_id, outcome, key],
            )?;
            LaneDone::Done
        }
        LaneWrite::CancelQueued {
            key,
            kind,
            unallocated_workspace,
            request_id,
        } => {
            tx.execute(
                "DELETE FROM coord WHERE kind = ?1 AND id = ?2",
                params![kind, key],
            )?;
            if let Some(kind) = unallocated_workspace {
                tx.execute(
                    "DELETE FROM coord WHERE kind = ?1 AND id = ?2",
                    params![kind, key],
                )?;
            }
            if let Some(request_id) = request_id {
                tx.execute("UPDATE open_dedupe SET outcome = 'cancelled' WHERE request_id = ?1 AND key = ?2", params![request_id, key])?;
            }
            LaneDone::Done
        }
        LaneWrite::Report {
            key,
            run_id,
            kind,
            text,
            summary,
            evidence,
            items,
            relay,
        } => {
            let number: i64 = tx.query_row(
                "SELECT COALESCE(MAX(number), 0) + 1 FROM reports WHERE key = ?1",
                [&key],
                |r| r.get(0),
            )?;
            let new_items = novelty(tx, &key, &run_id, &items)?;
            tx.execute(
                "INSERT INTO reports (key, number, run_id, at_ms, kind, text, summary, evidence, new_items, relay) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![key, number, run_id, now, kind, text, summary, evidence, new_items, relay],
            )?;
            LaneDone::Report { number, new_items }
        }
        LaneWrite::Relay { key, number, relay } => {
            tx.execute(
                "UPDATE reports SET relay = ?3 WHERE key = ?1 AND number = ?2",
                params![key, number, relay],
            )?;
            LaneDone::Done
        }
        LaneWrite::HoldUnpostedReport {
            key,
            run_id,
            number,
            thread,
            notice,
        } => {
            let changed = tx.execute(
                "UPDATE reports SET relay = ?5
                 WHERE key = ?1 AND run_id = ?2 AND number = ?3 AND kind = 'progress'
                   AND relay = 'not posted'
                   AND NOT EXISTS (SELECT 1 FROM reports
                     WHERE key = ?1 AND run_id = ?2 AND number > ?3)
                   AND EXISTS (SELECT 1 FROM lanes WHERE key = ?1 AND state != 'closed'
                     AND thread = ?4 AND json_valid(record) AND json_extract(record, '$.run_id') = ?2)",
                params![key, run_id, number, thread, HELD_FOR_CATALY],
            )?;
            if changed == 0 {
                return Ok(LaneDone::Refused(MOVED_ON.into()));
            }
            super::writer::append_events(tx, vec![*notice])?;
            LaneDone::Done
        }
        LaneWrite::Journal {
            source,
            lane,
            parent,
            operation,
            state,
            thread,
        } => {
            let wrote = tx.execute(
                "INSERT INTO thread_journal (source, lane, parent, operation, state, thread, at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                 ON CONFLICT (source) DO UPDATE SET state = excluded.state, thread = excluded.thread \
                 WHERE thread_journal.lane = excluded.lane AND thread_journal.operation = excluded.operation \
                   AND ((thread_journal.state = 'pending' AND excluded.state IN ('created', 'confirmed')) \
                     OR (thread_journal.state = 'created' AND excluded.state = 'confirmed'))",
                params![source, lane, parent, operation, state, thread, now],
            )?;
            if wrote == 0 {
                LaneDone::Refused("a thread creation for this message is pending or differs; nothing was recreated".into())
            } else {
                LaneDone::Done
            }
        }
        LaneWrite::JournalDrop { source } => {
            tx.execute("DELETE FROM thread_journal WHERE source = ?1", [source])?;
            LaneDone::Done
        }
    })
}

const LANE_COLUMNS: &str = "key, state, outcome, thread, opened_ms, closed_ms, revision, record";
const LANE_FILTER: &str = "(NOT ?1 OR state != 'closed')";

/// The run lookups (indexes `lanes_handle` and `lanes_session`, migration 0015). Their filters
/// repeat each partial index's condition so SQLite can use it.
const WITH_HANDLE: &str = "SELECT record FROM lanes \
     WHERE json_valid(record) AND json_extract(record, '$.handle') = ?1 \
     ORDER BY COALESCE(thread, ''), key";
const OPEN_WITH_SESSION: &str = "SELECT record FROM lanes \
     WHERE state != 'closed' AND json_valid(record) AND json_extract(record, '$.session_id') = ?1 \
     ORDER BY COALESCE(thread, ''), key";

fn lane_row(r: &Row<'_>) -> rusqlite::Result<LaneRow> {
    Ok(LaneRow {
        key: r.get(0)?,
        state: r.get(1)?,
        outcome: r.get(2)?,
        thread: r.get(3)?,
        opened_ms: r.get(4)?,
        closed_ms: r.get(5)?,
        revision: r.get(6)?,
        record: r.get(7)?,
    })
}

const REPORT_COLUMNS: &str =
    "key, number, run_id, at_ms, kind, text, summary, new_items, relay, evidence";

fn report_row(r: &Row<'_>) -> rusqlite::Result<ReportRow> {
    Ok(ReportRow {
        key: r.get(0)?,
        number: r.get(1)?,
        run_id: r.get(2)?,
        at_ms: r.get(3)?,
        kind: r.get(4)?,
        text: r.get(5)?,
        summary: r.get(6)?,
        new_items: r.get(7)?,
        relay: r.get(8)?,
        evidence: r.get(9)?,
    })
}

/// A work session can journal a thread before it has a lane record (including while
/// queued for a worker). Check both claims in one snapshot, also at lead cutover.
pub(super) fn claims_thread(
    db: &rusqlite::Connection,
    thread: &str,
    origin: &str,
) -> rusqlite::Result<bool> {
    db.prepare_cached(
        "SELECT 1 FROM thread_journal j WHERE j.source = ?2 \
         AND NOT EXISTS (SELECT 1 FROM lanes WHERE key = j.lane) \
         UNION ALL SELECT 1 FROM lanes WHERE thread = ?1 AND state != 'closed'",
    )?
    .exists(params![thread, origin])
}

impl Reads {
    pub(crate) fn lane(&self, key: &str) -> rusqlite::Result<Option<LaneRow>> {
        self.0
            .prepare_cached(&format!("SELECT {LANE_COLUMNS} FROM lanes WHERE key = ?1"))?
            .query_row([key], lane_row)
            .optional()
    }

    /// Lanes ordered by thread then key; open ones only, or all.
    pub(crate) fn lanes(&self, open_only: bool) -> rusqlite::Result<Vec<LaneRow>> {
        let mut stmt = self.0.prepare_cached(&format!(
            "SELECT {LANE_COLUMNS} FROM lanes WHERE {LANE_FILTER} ORDER BY COALESCE(thread, ''), key"
        ))?;
        stmt.query_map([open_only], lane_row)?.collect()
    }

    /// When the lane `key` closed, if it did.
    pub(crate) fn lane_closed(&self, key: &str) -> rusqlite::Result<Option<i64>> {
        self.0
            .prepare_cached("SELECT closed_ms FROM lanes WHERE key = ?1 AND state = 'closed'")?
            .query_row([key], |r| r.get::<_, Option<i64>>(0))
            .optional()
            .map(Option::flatten)
    }

    pub(crate) fn claims_thread(&self, thread: &str, origin: &str) -> rusqlite::Result<bool> {
        claims_thread(&self.0, thread, origin)
    }

    /// The run seen when routing pins a new hand-off until the writer records it.
    pub(crate) fn open_keys_in_thread(
        &self,
        thread: &str,
    ) -> rusqlite::Result<Vec<(String, String)>> {
        let mut stmt = self.0.prepare(
            "SELECT key, json_extract(record, '$.run_id') FROM lanes \
             WHERE thread = ?1 AND state != 'closed' ORDER BY key",
        )?;
        stmt.query_map([thread], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    /// Records of the lanes whose run holds this session handle, in [`Self::lanes`] order. Served
    /// by the `lanes_handle` index, so it reads only those lanes.
    pub(crate) fn records_with_handle(&self, handle: &str) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.0.prepare(WITH_HANDLE)?;
        stmt.query_map([handle], |r| r.get(0))?.collect()
    }

    /// Records of the open lanes whose run is this session, in [`Self::lanes`] order. Served by
    /// the `lanes_session` index.
    pub(crate) fn open_records_with_session(&self, session: &str) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.0.prepare(OPEN_WITH_SESSION)?;
        stmt.query_map([session], |r| r.get(0))?.collect()
    }

    pub(crate) fn lane_history(&self, key: &str) -> rusqlite::Result<Vec<HistoryRow>> {
        let mut stmt = self
            .0
            .prepare("SELECT at_ms, state, note FROM lane_history WHERE key = ?1 ORDER BY seq")?;
        stmt.query_map([key], |r| {
            Ok(HistoryRow {
                at_ms: r.get(0)?,
                state: r.get(1)?,
                note: r.get(2)?,
            })
        })?
        .collect()
    }

    /// (digest, lane key, outcome) of an earlier open with this request ID.
    pub(crate) fn open_dedupe(
        &self,
        request_id: &str,
    ) -> rusqlite::Result<Option<(String, String, Option<String>)>> {
        self.0
            .query_row(
                "SELECT digest, key, outcome FROM open_dedupe WHERE request_id = ?1",
                [request_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
    }

    /// The newest reports of a lane, oldest first; `run` limits them to one run.
    pub(crate) fn reports(
        &self,
        key: &str,
        run: Option<&str>,
        limit: u32,
    ) -> rusqlite::Result<Vec<ReportRow>> {
        let mut stmt = self.0.prepare_cached(&format!(
            "SELECT {REPORT_COLUMNS} FROM (SELECT * FROM reports WHERE key = ?1 \
             AND (?2 IS NULL OR run_id = ?2) ORDER BY number DESC LIMIT ?3) ORDER BY number"
        ))?;
        stmt.query_map(params![key, run, limit], report_row)?
            .collect()
    }

    /// One newest current-run report per listed lane, newest first, with ties in lane listing order.
    pub(crate) fn newest_reports(&self, open_only: bool) -> rusqlite::Result<Vec<LatestReport>> {
        let mut stmt = self.0.prepare_cached(&format!(
            "SELECT {REPORT_COLUMNS} FROM lanes l JOIN reports USING (key) \
             WHERE {LANE_FILTER} AND number = (SELECT number FROM reports \
             WHERE key = l.key AND run_id = CASE WHEN json_valid(l.record) \
             THEN json_extract(l.record, '$.run_id') END ORDER BY number DESC LIMIT 1) \
             ORDER BY at_ms DESC, COALESCE(l.thread, ''), l.key"
        ))?;
        stmt.query_map([open_only], |row| report_row(row).map(LatestReport::from))?
            .collect()
    }

    /// The run and evidence of exactly the named report, while it is in the given relay state.
    pub(crate) fn report_in_state(
        &self,
        key: &str,
        number: i64,
        relay: &str,
    ) -> rusqlite::Result<Option<(String, String)>> {
        self.0.query_row(
            "SELECT run_id, evidence FROM reports WHERE key = ?1 AND number = ?2 AND relay = ?3",
            params![key, number, relay],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()
    }

    /// A pending or unconfirmed delivery can still enter the next batch. A confirmed one
    /// matters only until this child has finished its turn. Do not mix the two answer routes
    /// (the lane's own thread vs. the category relay) in that batch or turn.
    /// A batch prepared before a turn boundary may be taken after it. A fresh idle
    /// readback, however, ends the turn even when the confirmation commits later.
    pub(crate) fn other_answer_route(
        &self,
        key: &str,
        room: &str,
        active: Option<(&str, i64, bool)>,
    ) -> rusqlite::Result<bool> {
        // A workflow has no message hand-off. Its own mailbox and delivery address
        // identify a thread turn, including a kickoff and an interaction queued while busy.
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM lanes l WHERE l.key = ?1 AND l.thread LIKE 'discord:%' \
             AND (EXISTS (SELECT 1 FROM handoffs h \
             JOIN receipts r ON (r.target, r.request_id) = (h.target, h.request_id) \
             JOIN inbox i ON (i.id, i.target, i.created_ms) = (r.inbox_id, r.target, r.created_ms) \
             WHERE h.target = l.key AND h.relay = 'discord' \
             AND (l.thread = 'discord:' || h.room) <> (l.thread = 'discord:' || ?2) \
             AND h.state IN ('handed', 'delivered') AND i.owner = 1 AND i.sender = 'owner' \
             AND (i.state IN ('pending', 'sent') OR (r.session = ?3 AND i.state = 'delivered' \
             AND EXISTS (SELECT 1 FROM deliveries d WHERE d.id = i.delivery_id \
             AND d.handle = r.session AND d.target = l.key \
             AND (d.sent_ms >= ?4 OR (?5 AND d.confirmed_ms >= ?4)))))) \
             OR (l.thread <> 'discord:' || ?2 AND (\
             EXISTS (SELECT 1 FROM inbox WHERE target = ?6 || ?1 \
             AND state IN ('pending', 'sent', 'in_doubt') AND state <> 'in_doubt') \
             OR EXISTS (SELECT 1 FROM deliveries d \
             WHERE d.handle = ?3 AND d.target = ?6 || ?1 AND d.state = 'delivered' \
             AND (d.sent_ms >= ?4 OR (?5 AND d.confirmed_ms >= ?4)))))))",
            params![
                key,
                room,
                active.map(|a| a.0),
                active.map(|a| a.1),
                active.is_some_and(|a| a.2),
                super::host::WORKFLOW_TARGET_PREFIX,
            ],
            |r| r.get(0),
        )
    }

    /// Candidates for the last owner input this child took, newest first. A sent batch
    /// may still be queued in OMP. No batch older than a confirmed one can win.
    /// Include batches still in flight across `after`: the hub records the send before
    /// the RPC write. A late confirmation can also belong to an earlier turn, so only
    /// a batch sent in this window can name the room without a matching journal event.
    pub(crate) fn lane_owner_input(
        &self,
        key: &str,
        handle: &str,
        after: i64,
        until: i64,
    ) -> rusqlite::Result<Vec<(Option<String>, String, bool)>> {
        let mut stmt = self.0.prepare(
            "SELECT CASE WHEN d.sent_ms >= ?3 THEN h.room END, d.id, d.state = 'delivered' \
             FROM receipts r \
             JOIN inbox i ON (i.id, i.target, i.created_ms) = (r.inbox_id, r.target, r.created_ms) \
             JOIN deliveries d ON d.id = i.delivery_id AND d.handle = r.session AND d.target = r.target \
             JOIN handoffs h ON (h.target, h.request_id) = (r.target, r.request_id) \
             WHERE r.target = ?1 AND r.session = ?2 AND h.relay = 'discord' \
             AND h.state IN ('handed', 'delivered', 'in_doubt') AND i.owner = 1 AND i.sender = 'owner' \
             AND i.state IN ('sent', 'delivered', 'in_doubt') AND d.sent_ms <= ?4 \
             AND (d.sent_ms >= ?3 OR d.confirmed_ms >= ?3 OR d.state = 'sent') \
             GROUP BY d.id ORDER BY MAX(i.id) DESC",
        )?;
        let mut rows = stmt.query(params![key, handle, after, until])?;
        let mut candidates = Vec::new();
        while let Some(row) = rows.next()? {
            let confirmed = row.get(2)?;
            candidates.push((row.get(0)?, row.get(1)?, confirmed));
            if confirmed {
                break;
            }
        }
        Ok(candidates)
    }

    /// The last progress receipt, only if no report in this turn already woke Cataly.
    pub(crate) fn quiet_turn_report(
        &self,
        key: &str,
        run: &str,
        after: i64,
        until: i64,
    ) -> rusqlite::Result<Option<i64>> {
        self.0.query_row(
            "SELECT CASE WHEN COUNT(json_extract(evidence, '$.needs')) = 0 \
                 AND MAX(relay = ?5) = 0 THEN MAX(number) END \
             FROM reports WHERE key = ?1 AND run_id = ?2 AND at_ms > ?3 AND at_ms <= ?4",
            params![key, run, after, until, HELD_FOR_CATALY],
            |r| r.get(0),
        )
    }

    /// A report can speak only for the owner input already consumed when it was made.
    /// Prefer a confirmed post to an uncertain one, and never count a definite refusal.
    pub(crate) fn turn_report(
        &self,
        key: &str,
        run: &str,
        after: i64,
        until: i64,
        input: Option<&str>,
    ) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row(
                "SELECT relay FROM reports WHERE key = ?1 AND run_id = ?2 \
                 AND at_ms > ?3 AND at_ms <= ?4 AND relay NOT LIKE 'failed:%' \
                 AND (?5 IS NULL OR json_extract(evidence, '$.thread_input') = ?5) \
                 ORDER BY relay = 'posted' DESC, relay = 'not posted' DESC, number DESC LIMIT 1",
                params![key, run, after, until, input],
                |r| r.get(0),
            )
            .optional()
    }

    pub(crate) fn journal(&self, source: &str) -> rusqlite::Result<Option<JournalRow>> {
        self.0
            .query_row(
                "SELECT source, lane, parent, operation, state, thread FROM thread_journal WHERE source = ?1",
                [source],
                |r| {
                    Ok(JournalRow {
                        source: r.get(0)?,
                        lane: r.get(1)?,
                        parent: r.get(2)?,
                        operation: r.get(3)?,
                        state: r.get(4)?,
                        thread: r.get(5)?,
                    })
                },
            )
            .optional()
    }

    /// A journal entry that already names this lane (one creation per lane).
    pub(crate) fn journal_of_lane(&self, lane: &str) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row(
                "SELECT source FROM thread_journal WHERE lane = ?1",
                [lane],
                |r| r.get(0),
            )
            .optional()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn save(key: &str, expect: Option<Revision>, note: Option<&str>) -> LaneWrite {
        LaneWrite::Save {
            key: key.into(),
            state: "running".into(),
            outcome: None,
            thread: None,
            opened_ms: 10,
            closed_ms: None,
            record: "{}".into(),
            expect,
            note: note.map(str::to_string),
            owner: None,
        }
    }

    fn hold_report(number: i64) -> LaneWrite {
        let mut notice = crate::store::tests::event("hub", "work.message", &[]);
        notice.subject = "a".into();
        LaneWrite::HoldUnpostedReport {
            key: "a".into(),
            run_id: "r1".into(),
            number,
            thread: "discord:10".into(),
            notice: Box::new(notice),
        }
    }

    fn recoverable_report(db: &rusqlite::Connection) {
        db.execute_batch(
            r#"INSERT INTO lanes (key, state, thread, opened_ms, revision, record)
             VALUES ('a', 'running', 'discord:10', 1, 0, '{"run_id":"r1"}');
             INSERT INTO reports (key, number, run_id, at_ms, kind, text, evidence, new_items, relay)
             VALUES ('a', 1, 'r1', 1, 'progress', 'result', '{}', 0, 'not posted');"#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn maintenance_preserves_the_active_answer_route_until_turn_end() {
        for (first, other, command) in
            [("10", "20", false), ("20", "10", false), ("10", "20", true)]
        {
            let (store, _writer, dir) = crate::store::tests::open_temp("active-answer-route");
            let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
            db.execute_batch(
                r#"INSERT INTO lanes (key, state, thread, opened_ms, revision, record)
                   VALUES ('a', 'running', 'discord:10', 1, 0, '{"handle":"child"}');"#,
            )
            .unwrap();
            db.execute(
                "INSERT INTO handoffs (relay, room, message, seq, target, request_id, digest, state,
                 answer, created_ms, updated_ms, thread_owner_text)
                 VALUES ('discord', ?1, '12', 12, 'a', 'req', 'd', 'handed', 'waiting', 1, 1, ?2)",
                params![first, (first == "10").then_some("question")],
            )
            .unwrap();
            // A pinned category hand-off prevents retirement, but its day to reach
            // the journal cannot start until there is a real inbox admission.
            if first == "20" {
                let (retiring, answering) = store
                    .read(|r| {
                        Ok((
                            r.work_answers_open("discord", false)?,
                            r.work_answers_open("discord", true)?,
                        ))
                    })
                    .await
                    .unwrap();
                assert!(matches!(retiring.as_slice(), [h] if h.request_id == "req"));
                assert_eq!(answering, Vec::new());
            }
            db.execute_batch(
                "INSERT INTO inbox (id, target, sender, text, urgent, owner, state, delivery_id,
                 created_ms, updated_ms)
                 VALUES (1, 'a', 'owner', 'question', 1, 1, 'delivered', 'batch', 90000000, 90000001);
                 INSERT INTO receipts (target, request_id, digest, inbox_id, created_ms, session)
                 VALUES ('a', 'req', 'd', 1, 90000000, 'child');
                 INSERT INTO deliveries (id, target, handle, session_id, session_file, kind,
                 text, state, created_ms, sent_ms, confirmed_ms)
                 VALUES ('batch', 'a', 'child', 's', 'file', 'steer', 'question',
                         'delivered', 90000000, 90000000, 90000001);",
            )
            .unwrap();
            if first == "20" {
                let open = store
                    .read(|r| r.work_answers_open("discord", true))
                    .await
                    .unwrap();
                assert!(matches!(open.as_slice(), [h] if h.created_ms == 90_000_000));
            }
            if command {
                // An interaction has a delivery but no message hand-off or citation.
                db.execute_batch(
                    "DELETE FROM handoffs;
                     UPDATE inbox SET target = 'workflow:a', sender = 'lead:workflow:super-plan';
                     UPDATE deliveries SET target = 'workflow:a', kind = 'wake';",
                )
                .unwrap();
            } else {
                db.execute_batch("UPDATE handoffs SET state = 'delivered', updated_ms = 90000001;")
                    .unwrap();
            }
            store.maintain(90_600_000).await.unwrap();
            let (opposite, same, idle, open) = store
                .read(move |r| {
                    let active = Some(("child", 90_000_000, true));
                    Ok((
                        r.other_answer_route("a", other, active)?,
                        r.other_answer_route("a", first, active)?,
                        r.other_answer_route("a", other, Some(("child", 90_000_002, false)))?,
                        r.work_answers_open("discord", true)?,
                    ))
                })
                .await
                .unwrap();
            assert!(opposite && !same && !idle, "{first} then {other}");
            // The same batch could have been prepared just before the prior turn ended.
            // Confirmation after the boundary protects an active turn, not an idle desk.
            db.execute("UPDATE deliveries SET sent_ms = 89999999", [])
                .unwrap();
            let (busy, idle) = store
                .read(move |r| {
                    Ok((
                        r.other_answer_route("a", other, Some(("child", 90_000_000, true)))?,
                        r.other_answer_route("a", other, Some(("child", 90_000_000, false)))?,
                    ))
                })
                .await
                .unwrap();
            assert!(busy && !idle, "{first} then {other}");
            if first == "20" {
                assert!(matches!(open.as_slice(), [h] if h.created_ms == 90_000_000));
            } else {
                assert_eq!(open, Vec::new());
            }
        }
    }

    #[tokio::test]
    async fn proof_notice_failure_rolls_back_the_revision_and_replay_is_silent() {
        let (store, _writer, dir) = crate::store::tests::open_temp("proof-notice-atomic");
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        store.lanes(save("a", None, None)).await.unwrap();
        let settle = || LaneWrite::SaveWithNotice {
            save: Box::new(save("a", Some((10, 0)), Some("proof recorded"))),
            notice: crate::store::tests::event("hub", "work.submitted", &[]),
        };
        db.execute_batch(
            "CREATE TRIGGER fail_proof_notice BEFORE INSERT ON events
             WHEN NEW.kind = 'work.submitted'
             BEGIN SELECT RAISE(ABORT, 'forced proof notice failure'); END;",
        )
        .unwrap();
        let error = store.lanes(settle()).await.unwrap_err();
        assert!(error.to_string().contains("forced proof notice failure"));
        db.execute_batch("DROP TRIGGER fail_proof_notice").unwrap();
        // The same revision can still settle, but a replay cannot append another notice.
        assert_eq!(
            store.lanes(settle()).await.unwrap(),
            LaneDone::Saved((10, 1))
        );
        assert_eq!(
            store.lanes(settle()).await.unwrap(),
            LaneDone::Refused(MOVED_ON.into())
        );
        let events = store.read(|r| r.events_after(0, 10)).await.unwrap();
        assert!(matches!(events.as_slice(), [e] if e.kind == "work.submitted"));
    }

    #[tokio::test]
    async fn recovered_report_hold_and_notice_commit_together_once() {
        let (store, _writer, dir) = crate::store::tests::open_temp("recover-report-atomic");
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        recoverable_report(&db);
        db.execute_batch(
            "CREATE TRIGGER fail_report_notice BEFORE INSERT ON events
             WHEN NEW.job = 'hub' AND NEW.kind = 'work.message' AND NEW.subject = 'a'
             BEGIN SELECT RAISE(ABORT, 'forced report notice failure'); END;",
        )
        .unwrap();
        let recorded = || {
            db.query_row(
                "SELECT relay, (SELECT COUNT(*) FROM events WHERE kind = 'work.message' AND subject = 'a')
                 FROM reports WHERE key = 'a' AND number = 1",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap()
        };
        let error = store.lanes(hold_report(1)).await.unwrap_err();
        assert!(error.to_string().contains("forced report notice failure"));
        assert_eq!(recorded(), ("not posted".into(), 0));
        db.execute_batch("DROP TRIGGER fail_report_notice").unwrap();
        assert_eq!(store.lanes(hold_report(1)).await.unwrap(), LaneDone::Done);
        assert_eq!(
            store.lanes(hold_report(1)).await.unwrap(),
            LaneDone::Refused(MOVED_ON.into())
        );
        assert_eq!(recorded(), (HELD_FOR_CATALY.into(), 1));
    }

    #[tokio::test]
    async fn stale_recovered_reports_are_not_held_or_announced() {
        let cases = [
            "UPDATE lanes SET state = 'closed' WHERE key = 'a'",
            "UPDATE lanes SET thread = 'discord:20' WHERE key = 'a'",
            r#"UPDATE lanes SET record = '{"run_id":"r2"}' WHERE key = 'a'"#,
            "INSERT INTO reports SELECT key, 2, run_id, at_ms, kind, text, summary, evidence, new_items, relay FROM reports",
        ];
        for change in cases {
            let (store, _writer, dir) = crate::store::tests::open_temp("recover-report-stale");
            let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
            recoverable_report(&db);
            db.execute_batch(change).unwrap();
            assert_eq!(
                store.lanes(hold_report(1)).await.unwrap(),
                LaneDone::Refused(MOVED_ON.into()),
                "{change}"
            );
            assert!(
                store
                    .read(|r| r.report_in_state("a", 1, "not posted"))
                    .await
                    .unwrap()
                    .is_some(),
                "{change}"
            );
            assert_eq!(
                store
                    .read(crate::store::Reads::last_event_id)
                    .await
                    .unwrap(),
                0,
                "{change}"
            );
        }
    }

    #[tokio::test]
    async fn failed_lane_insert_does_not_consume_owner_admission() {
        let (store, _writer, dir) = crate::store::tests::open_temp("lane-owner-atomic");
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_lane_open BEFORE INSERT ON lanes WHEN NEW.key = 'authorized' \
             BEGIN SELECT RAISE(ABORT, 'failed initial lane insert'); END;",
        )
        .unwrap();
        let mut write = save("authorized", None, Some("opened"));
        let LaneWrite::Save { owner, .. } = &mut write else {
            unreachable!("test fixture is a lane save");
        };
        let admission = super::super::lead::OwnerAdmission {
            identity: "lane.open:authorized:owner-message".to_string(),
            admitted_ms: crate::sys::now_ms(),
        };
        *owner = Some(admission.clone());

        let failed = store.lanes(write.clone()).await.unwrap_err();
        assert!(failed.to_string().contains("failed initial lane insert"));
        assert!(
            store
                .read(|r| r.lane("authorized"))
                .await
                .unwrap()
                .is_none()
        );
        db.execute_batch("DROP TRIGGER fail_lane_open").unwrap();
        assert_eq!(store.lanes(write).await.unwrap(), LaneDone::Saved((10, 1)));
        let replay = store
            .lead(super::super::lead::LeadWrite::OwnerOnce(admission))
            .await
            .unwrap();
        assert!(matches!(replay, super::super::lead::LeadDone::Refused(_)));
    }

    #[tokio::test]
    async fn revisions_and_report_novelty() {
        let (store, _w, _dir) = crate::store::tests::open_temp("lanes");
        let lanes = |w| {
            let store = store.clone();
            async move { store.lanes(w).await.unwrap() }
        };
        assert_eq!(
            lanes(save("a", None, Some("open"))).await,
            LaneDone::Saved((10, 1))
        );
        assert!(matches!(
            lanes(save("a", None, None)).await,
            LaneDone::Refused(_)
        ));
        assert_eq!(
            lanes(save("a", Some((10, 0)), Some("x"))).await,
            LaneDone::Refused(MOVED_ON.into())
        );
        assert_eq!(
            lanes(save("a", Some((10, 1)), None)).await,
            LaneDone::Saved((10, 1))
        );
        let report = |items: Vec<(&str, &str)>| LaneWrite::Report {
            key: "a".into(),
            run_id: "r1".into(),
            kind: "progress".into(),
            text: "t".into(),
            summary: None,
            evidence: "[]".into(),
            items: items
                .into_iter()
                .map(|(i, h)| (i.to_string(), h.to_string()))
                .collect(),
            relay: "not_posted".into(),
        };
        assert_eq!(
            lanes(report(vec![("file:/x", "h1")])).await,
            LaneDone::Report {
                number: 1,
                new_items: 1
            }
        );
        // A restated report and an identical file add nothing new (EVR req. 15).
        assert_eq!(
            lanes(report(vec![("file:/x", "h1")])).await,
            LaneDone::Report {
                number: 2,
                new_items: 0
            }
        );
        assert_eq!(
            lanes(report(vec![("file:/x", "h2"), ("tool:f", "f")])).await,
            LaneDone::Report {
                number: 3,
                new_items: 2
            }
        );
    }

    /// The run lookups return the lanes naming the handle or session in listing order, skip a
    /// record that is not JSON, and search their index instead of reading every lane (#306).
    #[tokio::test]
    async fn run_lookups_search_their_index() {
        let (store, _w, _dir) = crate::store::tests::open_temp("lane-runs");
        let rows = [
            ("a", "closed", None, r#"{"handle":"h1","session_id":"s1"}"#),
            (
                "b",
                "running",
                Some("t2"),
                r#"{"handle":"h2","session_id":"s1"}"#,
            ),
            (
                "c",
                "running",
                Some("t1"),
                r#"{"handle":"h1","session_id":"s2"}"#,
            ),
            ("d", "running", None, "not json"),
        ];
        for (key, state, thread, record) in rows {
            let write = LaneWrite::Save {
                key: key.into(),
                state: state.into(),
                outcome: None,
                thread: thread.map(str::to_string),
                opened_ms: 10,
                closed_ms: None,
                record: record.into(),
                expect: None,
                note: None,
                owner: None,
            };
            assert_eq!(store.lanes(write).await.unwrap(), LaneDone::Saved((10, 0)));
        }
        let (handle, session, none) = store
            .read(|r| {
                Ok((
                    r.records_with_handle("h1")?,
                    r.open_records_with_session("s1")?,
                    r.records_with_handle("h3")?,
                ))
            })
            .await
            .unwrap();
        assert_eq!(handle, [rows[0].3, rows[2].3]);
        assert_eq!(session, [rows[1].3]);
        assert_eq!(none, Vec::<String>::new());
        let plans = store
            .read(|r| {
                [WITH_HANDLE, OPEN_WITH_SESSION]
                    .into_iter()
                    .map(|sql| {
                        let mut stmt = r.0.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                        let details = stmt
                            .query_map(["x"], |row| row.get::<_, String>(3))?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        Ok(details.join("; "))
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .unwrap();
        assert!(
            plans[0].contains("USING INDEX lanes_handle"),
            "{}",
            plans[0]
        );
        assert!(
            plans[1].contains("USING INDEX lanes_session"),
            "{}",
            plans[1]
        );
    }
}
