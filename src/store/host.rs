//! Store rows of the session host (DESIGN 7.3 "Sessions"): session records, the inbox, deliveries,
//! receipts and once-only identities. Writes run on the writer thread inside its transaction; reads
//! on the read pool.

use std::borrow::Cow;
use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, Row, Transaction, params};

use super::Reads;
use crate::host::continuation::Continuation;
use crate::host::inbox::{
    HUB_SENDER, LEAD, WATCH_SENDER, automatic_notice, batch_workflow, prompt_digest,
    sender_workflow,
};

pub(crate) mod anchor;
pub(crate) mod episode;

/// Receipts kept per session (HOST req. 59; decision 20). A receipt belongs to the session its
/// message was written into. Beyond the cap the oldest settled receipts of that session are evicted;
/// an open one (pending, sent, in doubt, failed, or still read by a relay hand-off) never is, and
/// admission never refuses for the cap.
const RECEIPT_CAP: i64 = 512;
/// A category question, not a direct thread question (which can also lack retained words).
/// The relay's answer and the lane's turn may finish in either order.
pub(super) const CATEGORY: &str = "h.relay = 'discord' AND h.thread_owner_text IS NULL \
    AND EXISTS (SELECT 1 FROM lanes l WHERE l.key = h.target \
                AND l.thread IS NOT ('discord:' || h.room))";
/// Which receipt (alias `r`) may be evicted: its message was delivered (or it stored none, or the
/// row is gone) and no relay hand-off still reads it again. No-inbox receipts stay while their
/// lane is fenced: they may include the uncertain steering request.
const SETTLED_RECEIPT: &str = "(r.inbox_id IS NULL OR NOT EXISTS (SELECT 1 FROM inbox i \
     WHERE i.id = r.inbox_id AND i.created_ms = r.created_ms AND i.state <> 'delivered')) \
     AND NOT EXISTS (SELECT 1 FROM handoffs h WHERE h.target = r.target \
     AND h.request_id = r.request_id AND h.state = 'handed') \
     AND (r.inbox_id IS NOT NULL OR NOT EXISTS (SELECT 1 FROM lanes l \
     WHERE l.key = r.target AND json_extract(l.record, '$.doubt') IS NOT NULL))";
/// Once-only identities are remembered this long (COORD req. 19).
pub(super) const ONCE_KEEP_MS: i64 = 30 * 24 * 3600 * 1000;
/// Finished inbox rows, deliveries and their receipts are kept this long (DESIGN 7.2).
const FINISHED_KEEP_MS: i64 = 7 * 24 * 3600 * 1000;
/// An identity with this prefix names the latest note of a recurring kind (notes refreshes,
/// recaps, digests): a new one retires the undelivered earlier one with the same identity instead of
/// being refused as a repeat, and it may come again after delivery.
pub(crate) const LATEST_PREFIX: &str = "latest:";
/// Identity prefix of the notices about one delivery in doubt (a lane's batch, a relay's hand-off):
/// such a notice in doubt raises no notice of its own (COORD req. 20).
pub(crate) const IN_DOUBT_PREFIX: &str = "in-doubt:";
/// Identity of the lead's one notice about its entries in doubt: a newer one replaces it while it
/// waits, and it may come again once delivered.
pub(crate) const IN_DOUBT_NOTICE: &str = "latest:in-doubt";
/// Durable lead handoff, sent ahead of ordinary queued work in the successor.
pub(crate) const HANDOFF_PREFIX: &str = "lead-handoff:";
/// Undelivered messages per target that are not the owner's. To admit one more, retire the
/// oldest ordinary message or lead watch first, then the oldest urgent one. Failed rows
/// remain for 7 days for their receipts.
/// Owner messages and lead handoffs are never retired and do not count.
pub(crate) const INBOX_CAP: i64 = 200;

// Older hubs flush ordinary prompts and some also flush workflow: rows. Neither may
// pick up a bound continuation, even after it has moved from pending to sent.
// Colons cannot occur in lane keys. Receipt keys stay at the logical target.
pub(super) const WORKFLOW_TARGET_PREFIX: &str = "workflow:";
const RESET_TARGET_PREFIX: &str = "reset:";

// Bind the prefixes once; SQLite seeks the three addresses (?1, ?2 || ?1, ?3 || ?1)
// without building additional Strings for every mailbox poll.
fn mailbox(target: &str) -> [&str; 3] {
    [target, WORKFLOW_TARGET_PREFIX, RESET_TARGET_PREFIX]
}

pub(crate) fn reset_target(target: &str) -> String {
    format!("{RESET_TARGET_PREFIX}{target}")
}

pub(crate) fn engine_handoff_identity(previous: &str) -> String {
    format!("{HANDOFF_PREFIX}engine:{previous}")
}

fn inbox_target<'a>(target: &'a str, sender: &str, identity: Option<&str>) -> Cow<'a, str> {
    if identity.and_then(Continuation::binding).is_some() {
        Cow::Owned(reset_target(target))
    } else if sender_workflow(sender).is_some() {
        Cow::Owned(format!("{WORKFLOW_TARGET_PREFIX}{target}"))
    } else {
        Cow::Borrowed(target)
    }
}

fn notice_target<'a>(target: &'a str, identity: &str) -> Cow<'a, str> {
    inbox_target(target, crate::host::inbox::HUB_SENDER, Some(identity))
}

/// One session record (HOST req. 6, 69).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionRow {
    pub(crate) handle: String,
    pub(crate) role: String,
    pub(crate) runtime: String,
    pub(crate) cwd: String,
    pub(crate) name: String,
    pub(crate) model: String,
    pub(crate) thinking: Option<String>,
    /// `fresh` or `resume`.
    pub(crate) mode: String,
    pub(crate) expected_id: Option<String>,
    pub(crate) expected_file: Option<String>,
    pub(crate) state: String,
    pub(crate) session_id: Option<String>,
    pub(crate) session_file: Option<String>,
    pub(crate) pid: Option<i64>,
    pub(crate) started_ms: i64,
    pub(crate) updated_ms: i64,
    /// How it ended: `clean`, `term`, `kill`, `exited`, `failed`, `lost`.
    pub(crate) stop_how: Option<String>,
    pub(crate) stop_detail: Option<String>,
    pub(crate) stop_ms: Option<i64>,
    pub(crate) fault: Option<String>,
}

const SESSION_COLUMNS: &str = "handle, role, runtime, cwd, name, model, thinking, mode, expected_id, \
     expected_file, state, session_id, session_file, pid, started_ms, updated_ms, stop_how, stop_detail, \
     stop_ms, fault";

fn session_from_row(r: &Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        handle: r.get(0)?,
        role: r.get(1)?,
        runtime: r.get(2)?,
        cwd: r.get(3)?,
        name: r.get(4)?,
        model: r.get(5)?,
        thinking: r.get(6)?,
        mode: r.get(7)?,
        expected_id: r.get(8)?,
        expected_file: r.get(9)?,
        state: r.get(10)?,
        session_id: r.get(11)?,
        session_file: r.get(12)?,
        pid: r.get(13)?,
        started_ms: r.get(14)?,
        updated_ms: r.get(15)?,
        stop_how: r.get(16)?,
        stop_detail: r.get(17)?,
        stop_ms: r.get(18)?,
        fault: r.get(19)?,
    })
}

/// A change to a session record; `None` leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionUpdate {
    pub(crate) handle: String,
    pub(crate) state: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) session_file: Option<String>,
    pub(crate) pid: Option<i64>,
    pub(crate) fault: Option<String>,
    /// The stop record: how, detail.
    pub(crate) stop: Option<(String, Option<String>)>,
}

/// A message offered to a target's inbox.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Admit {
    pub(crate) target: String,
    pub(crate) request_id: Option<String>,
    /// Digest of the delivery kind and text.
    pub(crate) digest: String,
    pub(crate) sender: String,
    pub(crate) text: String,
    pub(crate) urgent: bool,
    pub(crate) owner: bool,
    pub(crate) identity: Option<String>,
}

/// What the inbox did with an offered message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Admitted {
    Stored(i64),
    /// The request ID was used before with the same text; its inbox row, if it was stored.
    Earlier(Option<i64>),
    /// The request ID was used before with different text.
    Mismatch,
    /// The stable identity is pending or was delivered within 30 days.
    Seen,
    /// The work allocation disappeared between the Discord hand-off and inbox admission.
    RouteLost,
}

/// One inbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InboxRow {
    pub(crate) id: i64,
    pub(crate) sender: String,
    pub(crate) text: String,
    pub(crate) urgent: bool,
    pub(crate) owner: bool,
    pub(crate) identity: Option<String>,
    pub(crate) state: String,
    pub(crate) delivery_id: Option<String>,
    pub(crate) created_ms: i64,
}

const INBOX_COLUMNS: &str =
    "id, sender, text, urgent, owner, identity, state, delivery_id, created_ms";

fn inbox_from_row(r: &Row<'_>) -> rusqlite::Result<InboxRow> {
    Ok(InboxRow {
        id: r.get(0)?,
        sender: r.get(1)?,
        text: r.get(2)?,
        urgent: r.get(3)?,
        owner: r.get(4)?,
        identity: r.get(5)?,
        state: r.get(6)?,
        delivery_id: r.get(7)?,
        created_ms: r.get(8)?,
    })
}

/// One delivery (PATCH-01 rule 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeliveryRow {
    pub(crate) id: String,
    pub(crate) target: String,
    pub(crate) handle: String,
    pub(crate) session_id: String,
    pub(crate) session_file: String,
    /// `wake`, `follow_up` or `steer`.
    pub(crate) kind: String,
    pub(crate) text: String,
    pub(crate) state: String,
    pub(crate) resent: bool,
    pub(crate) created_ms: i64,
    pub(crate) sent_ms: i64,
    pub(crate) detail: Option<String>,
}

const DELIVERY_COLUMNS: &str = "id, target, handle, session_id, session_file, kind, text, state, resent, \
     created_ms, sent_ms, detail";

fn delivery_from_row(r: &Row<'_>) -> rusqlite::Result<DeliveryRow> {
    let target: String = r.get(1)?;
    Ok(DeliveryRow {
        id: r.get(0)?,
        target: match target
            .strip_prefix(WORKFLOW_TARGET_PREFIX)
            .or_else(|| target.strip_prefix(RESET_TARGET_PREFIX))
        {
            Some(lane) => lane.to_string(),
            None => target,
        },
        handle: r.get(2)?,
        session_id: r.get(3)?,
        session_file: r.get(4)?,
        kind: r.get(5)?,
        text: r.get(6)?,
        state: r.get(7)?,
        resent: r.get(8)?,
        created_ms: r.get(9)?,
        sent_ms: r.get(10)?,
        detail: r.get(11)?,
    })
}

/// Every host mutation.
#[derive(Debug, Clone)]
pub(crate) enum HostWrite {
    /// Inserts a new session record; an existing handle fails.
    Record(SessionRow),
    Session(SessionUpdate),
    /// Validated lead binding and anchor advancement in one commit.
    BindLead(SessionUpdate),
    /// Record the fresh lead, replace the expected anchor and queue the handoff in one commit.
    SwitchLead(Box<anchor::Switch>),
    /// A new/fork/branch identity of the current lead, without creating another launch attempt.
    ContinueLead(SessionUpdate),
    LeadIntent(anchor::Intent),
    Episode(episode::Change),
    Admit(Admit),
    /// Reserves an ID and the lane's in-doubt fence atomically before steering (LANE req. 33).
    SteerReceipt {
        target: String,
        request_id: String,
        digest: String,
        session: String,
        fence: String,
    },
    /// Only a definite result lifts the reserved fence; refusal also forgets the receipt.
    SettleSteer {
        target: String,
        request_id: String,
        session: String,
        fence: String,
        refused: bool,
    },
    /// Records a delivery as sent and moves its inbox rows to `sent`, before the write to OMP.
    Send {
        delivery: DeliveryRow,
        inbox: Vec<i64>,
    },
    /// [`HostWrite::Admit`], and when the message is stored, [`HostWrite::Send`] of the batch that
    /// carries it (`inbox` lists the other rows): one commit on the wake path (DESIGN 2.3, 7.2).
    AdmitSend {
        admit: Admit,
        delivery: DeliveryRow,
        inbox: Vec<i64>,
    },
    /// Ends or re-opens a delivery: `delivered`, `in_doubt`, `failed`, `misdelivered` or
    /// `superseded` (never written: its rows become pending again).
    Resolve {
        id: String,
        state: String,
        detail: Option<String>,
    },
    /// OMP refused an automatic lead wake before invocation. Keep its notes for the next wake.
    DeferWake {
        id: String,
        reason: String,
    },
    /// Records positive transcript evidence for this mailbox's batches still in doubt.
    ConfirmDoubted {
        target: String,
        ids: Vec<String>,
    },
    /// An unsent notice bound to a conversation that has since been replaced.
    RetirePending {
        target: String,
        id: i64,
    },
    /// Ends a target's unsent rows: they belonged to a run that is over (a closed lane's notes).
    Retire {
        target: String,
    },
    /// The one resend of a sent delivery, recorded before it is written: `resent`, sent at
    /// `sent_ms`, into the process `handle`. When nothing was written after all, the same write
    /// puts back what it was (`resent: false`, its earlier time and process).
    Resend {
        id: String,
        handle: String,
        sent_ms: i64,
        resent: bool,
    },
    /// Tests: makes a target's written deliveries older.
    #[cfg(test)]
    Age {
        target: String,
        by_ms: i64,
    },
}

/// What a host write returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostDone {
    Done,
    Admitted(Admitted),
    /// The new row was admitted, but an earlier part of its proposed batch was retired.
    Queued(i64),
    /// Rows changed.
    Rows(usize),
}

fn record(tx: &Transaction<'_>, row: &SessionRow) -> rusqlite::Result<HostDone> {
    tx.execute(
        &format!(
            "INSERT INTO sessions ({SESSION_COLUMNS}) VALUES \
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)"
        ),
        params![
            row.handle,
            row.role,
            row.runtime,
            row.cwd,
            row.name,
            row.model,
            row.thinking,
            row.mode,
            row.expected_id,
            row.expected_file,
            row.state,
            row.session_id,
            row.session_file,
            row.pid,
            row.started_ms,
            row.updated_ms,
            row.stop_how,
            row.stop_detail,
            row.stop_ms,
            row.fault
        ],
    )?;
    if row.role == "lead" {
        tx.execute(
            "UPDATE lead_anchor SET ever_started = 1, \
             intent = CASE WHEN ?1 = 'fresh' THEN 'fresh_failed' ELSE intent END WHERE singleton = 1",
            [&row.mode],
        )?;
    }
    Ok(HostDone::Done)
}

fn update(tx: &Transaction<'_>, u: &SessionUpdate, now: i64) -> rusqlite::Result<HostDone> {
    let (how, detail) = u.stop.clone().map_or((None, None), |(h, d)| (Some(h), d));
    let stop_ms = how.as_ref().map(|_| now);
    let rows = tx.execute(
        "UPDATE sessions SET state = COALESCE(?2, state), session_id = COALESCE(?3, session_id), \
         session_file = COALESCE(?4, session_file), pid = COALESCE(?5, pid), \
         fault = COALESCE(?6, fault), \
         stop_how = CASE WHEN stop_how = 'rolled_over' THEN stop_how ELSE COALESCE(?7, stop_how) END, \
         stop_detail = COALESCE(?8, stop_detail), stop_ms = COALESCE(?9, stop_ms), updated_ms = ?10 \
         WHERE handle = ?1",
        params![
            u.handle,
            u.state,
            u.session_id,
            u.session_file,
            u.pid,
            u.fault,
            how,
            detail,
            stop_ms,
            now
        ],
    )?;
    Ok(HostDone::Rows(rows))
}

pub(super) fn write(
    tx: &Transaction<'_>,
    write: &HostWrite,
    now: i64,
) -> rusqlite::Result<HostDone> {
    match write {
        HostWrite::Record(row) => record(tx, row),
        HostWrite::Session(u) => update(tx, u, now),
        HostWrite::BindLead(u) => anchor::bound(tx, u, now),
        HostWrite::SwitchLead(change) => anchor::switched(tx, change, now),
        HostWrite::ContinueLead(u) => anchor::continued(tx, u, now),
        HostWrite::LeadIntent(i) => anchor::intent(tx, *i),
        HostWrite::Episode(change) => episode::write(tx, change, now),
        HostWrite::Admit(a) => admit(tx, a, now).map(HostDone::Admitted),
        HostWrite::SteerReceipt {
            target,
            request_id,
            digest,
            session,
            fence,
        } => steer_receipt(tx, target, request_id, digest, session, fence, now),
        HostWrite::SettleSteer {
            target,
            request_id,
            session,
            fence,
            refused,
        } => settle_steer(tx, target, request_id, session, fence, *refused),
        HostWrite::Send { delivery, inbox } => {
            if send(tx, delivery, inbox, now)? {
                Ok(HostDone::Done)
            } else {
                Ok(HostDone::Rows(0))
            }
        }
        HostWrite::AdmitSend {
            admit: a,
            delivery,
            inbox,
        } => {
            // This row leaves pending in the same transaction. Reserving a pending
            // slot could retire a row already selected for this very delivery.
            let admitted = insert(tx, a, now)?;
            if let Admitted::Stored(id) = admitted {
                if !send(tx, delivery, inbox, now)? {
                    trim_admitted(tx, a, id, now)?;
                    return Ok(HostDone::Queued(id));
                }
                send_rows(tx, delivery, &[id], now)?;
            }
            Ok(HostDone::Admitted(admitted))
        }
        HostWrite::Resolve { id, state, detail } => {
            resolve(tx, Resolution::One(id), state, detail.as_deref(), now)
        }
        HostWrite::DeferWake { id, reason } => defer_wake(tx, id, reason, now),
        HostWrite::ConfirmDoubted { target, ids } => confirm_doubted(tx, target, ids, now),
        HostWrite::RetirePending { target, id } => tx
            .execute(
                "UPDATE inbox SET state = 'failed', updated_ms = ?3 \
                 WHERE target IN (?1, ?4 || ?1) AND id = ?2 AND state = 'pending' AND owner = 0",
                params![target, id, now, RESET_TARGET_PREFIX],
            )
            .map(HostDone::Rows),
        HostWrite::Retire { target } => tx
            .execute(
                "UPDATE inbox SET state = 'failed', updated_ms = ?4 \
                 WHERE target IN (?1, ?2 || ?1, ?3 || ?1) AND state = 'pending'",
                params![target, WORKFLOW_TARGET_PREFIX, RESET_TARGET_PREFIX, now],
            )
            .map(HostDone::Rows),
        HostWrite::Resend {
            id,
            handle,
            sent_ms,
            resent,
        } => {
            tx.execute(
                "UPDATE receipts SET session = ?2 WHERE (inbox_id, created_ms) IN \
                 (SELECT id, created_ms FROM inbox WHERE delivery_id = ?1)",
                params![id, handle],
            )?;
            tx.execute(
                "UPDATE deliveries SET handle = ?2, sent_ms = ?3, resent = ?4 \
                 WHERE id = ?1 AND state = 'sent'",
                params![id, handle, sent_ms, resent],
            )
            .map(HostDone::Rows)
        }
        #[cfg(test)]
        HostWrite::Age { target, by_ms } => tx
            .execute(
                "UPDATE deliveries SET sent_ms = sent_ms - ?4 WHERE target IN (?1, ?2 || ?1, ?3 || ?1)",
                params![target, WORKFLOW_TARGET_PREFIX, RESET_TARGET_PREFIX, by_ms],
            )
            .map(HostDone::Rows),
    }
}

fn defer_wake(
    tx: &Transaction<'_>,
    id: &str,
    reason: &str,
    now: i64,
) -> rusqlite::Result<HostDone> {
    let rows = tx.execute(
        "UPDATE deliveries SET state = 'superseded', detail = ?2 \
         WHERE id = ?1 AND target IN (?3, ?4 || ?3) AND kind = 'wake' AND state = 'sent' AND resent = 0",
        params![id, reason, LEAD, RESET_TARGET_PREFIX],
    )?;
    if rows == 0 {
        return Ok(HostDone::Rows(0));
    }
    // The notice may be replaced or sent again quietly. Keep the original alarm's delivery
    // as the clock even after we detach the rows; a quiet passenger must not reset it.
    tx.execute(
        "INSERT OR REPLACE INTO meta (key, value) \
         SELECT 'lead.deferred_alarm', delivery_id FROM inbox \
         WHERE target = ?1 AND identity = ?2 AND delivery_id = ?3 AND urgent = 1 \
         AND state IN ('pending', 'sent', 'in_doubt') AND state IS 'sent'",
        params![LEAD, IN_DOUBT_NOTICE, id],
    )?;
    // Admission could not retire a latest note while it was sent. Keep its replacement instead.
    tx.execute(
        "UPDATE inbox AS i SET urgent = 0, delivery_id = NULL, updated_ms = ?2, \
         state = CASE WHEN substr(i.identity, 1, length(?3)) = ?3 AND EXISTS (\
             SELECT 1 FROM inbox n WHERE n.target = i.target AND n.identity = i.identity \
             AND n.id > i.id AND n.state IN ('pending', 'sent', 'in_doubt') AND n.state IS 'pending'\
         ) THEN 'failed' ELSE 'pending' END \
         WHERE target IN (?4, ?5 || ?4) AND delivery_id = ?1 AND owner = 0 \
         AND state IN ('pending', 'sent', 'in_doubt') AND state IS 'sent'",
        params![id, now, LATEST_PREFIX, LEAD, RESET_TARGET_PREFIX],
    )?;
    // Admissions while the wake was sent could use all its pending slots.
    trim_pending(tx, LEAD, None, now)?;
    Ok(HostDone::Rows(rows))
}

fn confirm_doubted(
    tx: &Transaction<'_>,
    target: &str,
    ids: &[String],
    now: i64,
) -> rusqlite::Result<HostDone> {
    let [target, workflow, reset] = mailbox(target);
    let ids = serde_json::to_string(ids)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    // inbox is indexed by open mailbox, not delivery_id. Gather the still-doubted row
    // keys once, then settle only those rows, even in a batch with a retired entry.
    let (deliveries, inbox): (String, String) = tx.query_row(
        "SELECT json_group_array(DISTINCT d.id), json_group_array(i.id) \
         FROM inbox i CROSS JOIN deliveries d ON d.id = i.delivery_id \
         WHERE i.target IN (?1, ?2 || ?1, ?3 || ?1) \
         AND i.state IN ('pending', 'sent', 'in_doubt') AND i.state = 'in_doubt' \
         AND i.delivery_id IN (SELECT value FROM json_each(?4)) \
         AND d.target IN (?1, ?2 || ?1, ?3 || ?1) AND d.state = 'in_doubt'",
        params![target, workflow, reset, ids],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let done = resolve(
        tx,
        Resolution::Doubted {
            deliveries: &deliveries,
            inbox: &inbox,
        },
        "delivered",
        Some("its entry was found in the session file"),
        now,
    )?;
    if done == HostDone::Rows(0) {
        return Ok(done);
    }
    // A warning already sent has its own outcome. Retire only unbound lead notices.
    tx.execute(
        "UPDATE inbox SET state = 'failed', updated_ms = ?1 \
         WHERE target = ?2 AND sender = ?3 AND owner = 0 AND delivery_id IS NULL \
         AND state IN ('pending', 'sent', 'in_doubt') AND state IS 'pending' \
         AND identity IN (SELECT ?4 || value FROM json_each(?5))",
        params![now, LEAD, HUB_SENDER, IN_DOUBT_PREFIX, deliveries],
    )?;
    if target == LEAD && !needs_doubt_notice(tx)? {
        tx.execute(
            &format!("{RETIRE_LATEST} AND sender = ?4 AND delivery_id IS NULL"),
            params![LEAD, IN_DOUBT_NOTICE, now, HUB_SENDER],
        )?;
    }
    Ok(done)
}

/// The preview is bounded; an owner message beyond it still needs the alarm.
fn needs_doubt_notice(tx: &Transaction<'_>) -> rusqlite::Result<bool> {
    let mut stmt = tx.prepare_cached(
        "SELECT sender, owner, identity FROM inbox WHERE target IN (?1, ?2 || ?1, ?3 || ?1) \
         AND state IN ('pending', 'sent', 'in_doubt') AND state IS 'in_doubt'",
    )?;
    let mut rows = stmt.query(mailbox(LEAD))?;
    while let Some(row) = rows.next()? {
        let sender = row.get_ref(0)?.as_str()?;
        let identity = row.get_ref(2)?.as_str_or_null()?;
        if !automatic_notice(sender, row.get(1)?, identity) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn steer_receipt(
    tx: &Transaction<'_>,
    target: &str,
    request_id: &str,
    digest: &str,
    session: &str,
    fence: &str,
    now: i64,
) -> rusqlite::Result<HostDone> {
    tx.execute(
        "INSERT INTO receipts (target, request_id, digest, inbox_id, created_ms, session) \
         VALUES (?1, ?2, ?3, NULL, ?4, ?5)",
        params![target, request_id, digest, now, session],
    )?;
    trim_receipts(tx, target, session, Some(request_id))?;
    let changed = tx.execute(
        "UPDATE lanes SET record = json_set(record, '$.doubt', ?2) \
         WHERE key = ?1 AND json_extract(record, '$.doubt') IS NULL",
        params![target, fence],
    )?;
    if changed != 1 {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    }
    Ok(HostDone::Done)
}

fn settle_steer(
    tx: &Transaction<'_>,
    target: &str,
    request_id: &str,
    session: &str,
    fence: &str,
    refused: bool,
) -> rusqlite::Result<HostDone> {
    tx.execute(
        "UPDATE lanes SET record = json_set(record, '$.doubt', NULL) \
         WHERE key = ?1 AND json_extract(record, '$.doubt') = ?2",
        params![target, fence],
    )?;
    if refused {
        tx.execute(
            "DELETE FROM receipts WHERE target = ?1 AND request_id = ?2 AND inbox_id IS NULL",
            params![target, request_id],
        )?;
    }
    trim_receipts(tx, target, session, None)?;
    Ok(HostDone::Done)
}

fn send(tx: &Transaction<'_>, d: &DeliveryRow, inbox: &[i64], now: i64) -> rusqlite::Result<bool> {
    // A recovery or a newer notice can retire part of a selected envelope. Claim
    // all of it or none; never tell OMP about a row the writer no longer owns.
    if !inbox.is_empty() {
        let mut pending =
            tx.prepare_cached("SELECT 1 FROM inbox WHERE id = ?1 AND state = 'pending'")?;
        for id in inbox {
            if !pending.exists([id])? {
                return Ok(false);
            }
        }
    }
    // Only the batch builder knows the continuation identity; never infer it from prompt text.
    let target = batch_workflow(&d.text).map(|_| format!("{WORKFLOW_TARGET_PREFIX}{}", d.target));
    tx.execute(
        &format!(
            "INSERT INTO deliveries ({DELIVERY_COLUMNS}) VALUES \
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'sent', 0, ?8, ?9, NULL)"
        ),
        params![
            d.id,
            target.as_deref().unwrap_or(&d.target),
            d.handle,
            d.session_id,
            d.session_file,
            d.kind,
            d.text,
            d.created_ms,
            d.sent_ms
        ],
    )?;
    send_rows(tx, d, inbox, now)?;
    Ok(true)
}

/// Moves rows to `sent` under `d`, binds their receipts to its session, and trims that session's
/// receipts to the cap by evicting the oldest settled ones.
fn send_rows(
    tx: &Transaction<'_>,
    d: &DeliveryRow,
    inbox: &[i64],
    now: i64,
) -> rusqlite::Result<()> {
    for id in inbox {
        tx.execute(
            "UPDATE inbox SET state = 'sent', delivery_id = ?2, updated_ms = ?3 \
             WHERE id = ?1 AND state = 'pending'",
            params![id, d.id, now],
        )?;
        tx.execute(
            "UPDATE receipts SET session = ?2 WHERE inbox_id = ?1 \
             AND created_ms = (SELECT created_ms FROM inbox WHERE id = ?1)",
            params![id, d.handle],
        )?;
    }
    let target = d
        .target
        .strip_prefix(RESET_TARGET_PREFIX)
        .unwrap_or(&d.target);
    trim_receipts(tx, target, &d.handle, None)
}

/// The oldest settled receipts go first. `keep` is a steering reservation not yet fenced in this
/// transaction; even when all older receipts are open, it must survive until its outcome is known.
fn trim_receipts(
    tx: &Transaction<'_>,
    target: &str,
    session: &str,
    keep: Option<&str>,
) -> rusqlite::Result<()> {
    tx.execute(
        &format!(
            "DELETE FROM receipts WHERE rowid IN (SELECT r.rowid FROM receipts AS r \
             WHERE r.target = ?1 AND r.session = ?2 AND {SETTLED_RECEIPT} \
             AND (?4 IS NULL OR r.request_id <> ?4) \
             AND (?1 = ?5 OR r.request_id NOT IN (SELECT h.request_id FROM handoffs h \
                  WHERE h.target = ?1 AND h.state = 'delivered' \
                  AND h.answer IN ('waiting', 'posting') AND {CATEGORY})) \
             ORDER BY r.created_ms, r.rowid \
             LIMIT max(0, (SELECT COUNT(*) FROM receipts WHERE target = ?1 AND session = ?2) - ?3))"
        ),
        params![target, session, RECEIPT_CAP, keep, LEAD],
    )
    .map(drop)
}

// Keep both predicates: the IN list makes inbox_open usable, but only pending rows may retire.
const RETIRE_LATEST: &str = "UPDATE inbox SET state = 'failed', updated_ms = ?3 \
    WHERE target = ?1 AND identity = ?2 AND owner = 0 \
    AND state IN ('pending', 'sent', 'in_doubt') AND state IS 'pending'";

// Count only the pending ranges, not settled history. Reserving a slot usually ends here.
const PENDING_COUNT: &str = "SELECT count(*) FROM inbox \
    WHERE target IN (CAST(?1 AS TEXT), CAST(?2 || ?1 AS TEXT), CAST(?3 || ?1 AS TEXT)) AND owner = 0 \
    AND state IN ('pending', 'sent', 'in_doubt') AND state IS 'pending' \
    AND (identity IS NULL OR substr(identity, 1, length(?4)) <> ?4)";

// Each (target, state) range in inbox_open is ordered by id. Merge all addresses within
// each priority, then apply one shared cap. A stopped lead can have a single urgent alert
// followed by hundreds of ordinary notices; keep the alert without an unbounded exemption.
// With IS, SQLite can seek to 'pending' without rebuilding the IN list in each arm.
// The addresses already bind as text and the limit as an integer. Cast those parameters,
// not the indexed columns: bare parameters make SQLite recompile the cached merge on rebind.
const RETIRE_OVERFLOW: &str = "UPDATE inbox SET state = 'failed', updated_ms = ?6 WHERE id IN ( \
    WITH eligible AS NOT MATERIALIZED ( \
        SELECT id, target FROM inbox WHERE owner = 0 AND id IS NOT ?8 \
        AND (?7 OR urgent = 0 OR sender = ?9) \
        AND state IN ('pending', 'sent', 'in_doubt') AND state IS 'pending' \
        AND (identity IS NULL OR substr(identity, 1, length(?4)) <> ?4)) \
    SELECT id FROM eligible WHERE target = CAST(?1 AS TEXT) \
    UNION ALL SELECT id FROM eligible WHERE target = CAST(?2 || ?1 AS TEXT) \
    UNION ALL SELECT id FROM eligible WHERE target = CAST(?3 || ?1 AS TEXT) \
    ORDER BY id LIMIT CAST(?5 AS INTEGER))";

fn trim_pending(
    tx: &Transaction<'_>,
    target: &str,
    keep: Option<i64>,
    now: i64,
) -> rusqlite::Result<()> {
    let [target, workflow, reset] = mailbox(target);
    let pending: i64 = tx
        .prepare_cached(PENDING_COUNT)?
        .query_row([target, workflow, reset, HANDOFF_PREFIX], |row| row.get(0))?;
    let overflow = pending - INBOX_CAP;
    if overflow > 0 {
        let mut stmt = tx.prepare_cached(RETIRE_OVERFLOW)?;
        let mut retire = |count: i64, urgent: bool| {
            stmt.execute(params![
                target,
                workflow,
                reset,
                HANDOFF_PREFIX,
                count,
                now,
                urgent,
                keep,
                (target == LEAD).then_some(WATCH_SENDER)
            ])
        };
        let ordinary = retire(overflow, false)?;
        let remaining = overflow - i64::try_from(ordinary).unwrap_or(i64::MAX);
        if remaining > 0 {
            retire(remaining, true)?;
        }
    }
    Ok(())
}

pub(super) fn admit(tx: &Transaction<'_>, a: &Admit, now: i64) -> rusqlite::Result<Admitted> {
    let admitted = insert(tx, a, now)?;
    if let Admitted::Stored(id) = admitted {
        trim_admitted(tx, a, id, now)?;
    }
    Ok(admitted)
}

fn trim_admitted(tx: &Transaction<'_>, a: &Admit, id: i64, now: i64) -> rusqlite::Result<()> {
    if a.owner
        || a.identity
            .as_deref()
            .is_some_and(|i| i.starts_with(HANDOFF_PREFIX))
    {
        return Ok(());
    }
    // A new watch can itself overflow; it must not displace a promised wake.
    let keep = (a.target != LEAD || a.sender != WATCH_SENDER).then_some(id);
    trim_pending(tx, &a.target, keep, now)
}

fn insert(tx: &Transaction<'_>, a: &Admit, now: i64) -> rusqlite::Result<Admitted> {
    if let Some(rid) = &a.request_id {
        let earlier: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT digest, inbox_id FROM receipts WHERE target = ?1 AND request_id = ?2",
                params![a.target, rid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((digest, inbox)) = earlier {
            return Ok(if digest == a.digest {
                Admitted::Earlier(inbox)
            } else {
                Admitted::Mismatch
            });
        }
        // A rollback can commit after the relay records the route but before it reaches
        // this writer. Do not let an in-flight delivery recreate the retired input.
        if a.owner
            && a.target != crate::host::inbox::LEAD
            && rid.starts_with("discord:")
            && !tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM handoffs h JOIN lanes l ON l.key = h.target \
                 WHERE h.target = ?1 AND h.request_id = ?2 AND h.state = 'handed' \
                 AND (h.thread_owner_text IS NULL OR l.thread = 'discord:' || h.room))",
                params![a.target, rid],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(Admitted::RouteLost);
        }
    }
    // Native Discord commands are owner workflows, not message hand-offs. Commit to
    // exactly one recipient in the same transaction that puts the task in its mailbox.
    if a.owner
        && a.target != LEAD
        && sender_workflow(&a.sender).is_some()
        && !tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM lanes l WHERE l.key = ?1 \
             AND l.thread LIKE 'discord:%' AND l.state NOT IN ('starting', 'closed', 'closing') \
             AND NOT EXISTS (SELECT 1 FROM lanes other WHERE other.thread = l.thread \
             AND other.key <> l.key AND other.state != 'closed'))",
            [&a.target],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(Admitted::RouteLost);
    }
    let target = inbox_target(&a.target, &a.sender, a.identity.as_deref());
    if let Some(identity) = &a.identity {
        // A retry ends with admission, not with the later (possibly uncertain) OMP write.
        if !a.owner
            && matches!(a.sender.as_str(), HUB_SENDER | WATCH_SENDER)
            && let Some(event) = identity
                .strip_prefix("event:")
                .or_else(|| Some(identity.strip_prefix("job:")?.rsplit_once(":event:")?.1))
            && let Ok(id) = event.parse::<i64>()
        {
            super::lead::retire_retry(tx, id)?;
        }
        if identity.starts_with(LATEST_PREFIX) {
            tx.prepare_cached(RETIRE_LATEST)?
                .execute(params![target, identity, now])?;
        } else {
            // The relay may have observed uncertainty just before recovery committed.
            if target == LEAD
                && a.sender == HUB_SENDER
                && let Some(id) = identity.strip_prefix(IN_DOUBT_PREFIX)
                && tx
                    .prepare_cached(
                        "SELECT 1 FROM deliveries WHERE id = ?1 AND state = 'delivered'",
                    )?
                    .exists([id])?
            {
                return Ok(Admitted::Seen);
            }
            let seen: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM once_ids WHERE target = ?1 AND identity = ?2 AND at_ms >= ?3) \
                 OR EXISTS (SELECT 1 FROM inbox WHERE target = ?1 AND identity = ?2 \
                            AND state IN ('pending', 'sent', 'in_doubt'))",
                params![target, identity, now - ONCE_KEEP_MS],
                |r| r.get(0),
            )?;
            if seen {
                return Ok(Admitted::Seen);
            }
        }
    }
    tx.execute(
        "INSERT INTO inbox (target, sender, text, urgent, owner, identity, state, created_ms, updated_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?7)",
        params![
            target, a.sender, a.text, a.urgent, a.owner, a.identity, now
        ],
    )?;
    let id = tx.last_insert_rowid();
    if let Some(rid) = &a.request_id {
        tx.execute(
            "INSERT INTO receipts (target, request_id, digest, inbox_id, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![a.target, rid, a.digest, id, now],
        )?;
    }
    Ok(Admitted::Stored(id))
}

#[derive(Clone, Copy)]
enum Resolution<'a> {
    One(&'a str),
    Doubted { deliveries: &'a str, inbox: &'a str },
}

fn resolve(
    tx: &Transaction<'_>,
    selection: Resolution<'_>,
    state: &str,
    detail: Option<&str>,
    now: i64,
) -> rusqlite::Result<HostDone> {
    const BY_IDS: &str = "id IN (SELECT value FROM json_each(?1))";
    let (delivery_filter, deliveries, filter, key) = match selection {
        Resolution::One(id) => ("id = ?1", id, "delivery_id = ?1", id),
        Resolution::Doubted { deliveries, inbox } => (BY_IDS, deliveries, BY_IDS, inbox),
    };
    let confirmed = (state == "delivered").then_some(now);
    let rows = tx
        .prepare_cached(&format!(
            "UPDATE deliveries SET state = ?2, detail = COALESCE(?3, detail), \
             confirmed_ms = COALESCE(?4, confirmed_ms) WHERE {delivery_filter}"
        ))?
        .execute(params![deliveries, state, detail, confirmed])?;
    let inbox_state = match state {
        "delivered" => Some("delivered"),
        "in_doubt" | "misdelivered" => Some("in_doubt"),
        "failed" => Some("failed"),
        "superseded" => Some("pending"),
        _ => None,
    };
    if let Some(to) = inbox_state {
        let clear = if to == "pending" {
            ", delivery_id = NULL"
        } else {
            ""
        };
        tx.prepare_cached(&format!(
            "UPDATE inbox SET state = ?2, updated_ms = ?3{clear} WHERE {filter}"
        ))?
        .execute(params![key, to, now])?;
    }
    if state == "delivered" {
        tx.prepare_cached(&format!(
            "INSERT OR REPLACE INTO once_ids (target, identity, at_ms) \
             SELECT target, identity, ?2 FROM inbox WHERE identity IS NOT NULL AND {filter}"
        ))?
        .execute(params![key, now])?;
    }
    Ok(HostDone::Rows(rows))
}

/// Retention (DESIGN 7.2): finished inbox rows, deliveries and receipts after 7 days; once-only
/// identities after 30 days; stopped attempts after 30 days, preserving current and pinnable bindings.
pub(super) fn maintain(tx: &Transaction<'_>, now: i64) -> rusqlite::Result<()> {
    anchor::maintain(tx)?;
    let finished = now - FINISHED_KEEP_MS;
    // A queued retry still needs the original outcome. An open category answer also
    // needs the exact batch and session that own the turn, even after queue settlement.
    let proof = format!(
        "FROM handoffs h JOIN receipts r ON (r.target, r.request_id) = (h.target, h.request_id) \
         JOIN inbox i ON (i.id, i.target, i.created_ms) = (r.inbox_id, r.target, r.created_ms) \
         WHERE i.owner = 1 AND i.sender = 'owner' AND (\
             (h.state = 'handed' AND EXISTS (SELECT 1 FROM arrival_queue q \
              WHERE (q.relay, q.room, q.message) = (h.relay, h.room, h.message))) \
             OR (h.state IN ('handed', 'delivered') AND h.answer IN ('waiting', 'posting') \
                 AND {CATEGORY}))"
    );
    tx.execute(
        &format!(
            "DELETE FROM inbox WHERE state IN ('delivered', 'failed') AND updated_ms < ?1 \
             AND id NOT IN (SELECT i.id {proof})"
        ),
        [finished],
    )?;
    tx.execute(
        &format!(
            "DELETE FROM deliveries WHERE state IN ('delivered', 'failed', 'superseded', 'misdelivered') \
             AND sent_ms < ?1 AND id NOT IN (SELECT i.delivery_id {proof} AND i.delivery_id IS NOT NULL)"
        ),
        [finished],
    )?;
    tx.execute(
        &format!(
            "DELETE FROM receipts AS r WHERE created_ms < ?1 \
             AND (r.target NOT GLOB 'bot:*' OR NOT EXISTS (\
                 SELECT 1 FROM coord WHERE kind = ?2 AND id = substr(r.target, 5) \
                 AND json_valid(doc) AND json_array_length(doc, '$.turns') > 0)) \
             AND NOT EXISTS (SELECT 1 FROM inbox i WHERE i.id = r.inbox_id \
                             AND i.created_ms = r.created_ms) AND {SETTLED_RECEIPT}"
        ),
        params![finished, crate::lanes::bots::TASK],
    )?;
    tx.execute(
        "DELETE FROM once_ids WHERE at_ms < ?1",
        [now - ONCE_KEEP_MS],
    )?;
    tx.execute(
        "DELETE FROM sessions AS s WHERE s.state IN ('stopped', 'failed') AND s.updated_ms < ?1 \
         AND s.started_ms < (SELECT MAX(started_ms) FROM sessions WHERE role = s.role) \
         AND NOT EXISTS (SELECT 1 FROM lead_bindings b WHERE b.handle = s.handle)",
        [now - ONCE_KEEP_MS],
    )?;
    // Work handles have no row in sessions. Keep confirmed thread and category
    // receipts through normal retention; the turn can outlive the posted answer.
    tx.execute(
        &format!(
            "DELETE FROM receipts AS r WHERE r.session IS NOT NULL \
             AND NOT EXISTS (SELECT 1 FROM sessions WHERE handle = r.session) AND {SETTLED_RECEIPT} \
             AND ((r.target, r.request_id) NOT IN (\
                 SELECT h.target, h.request_id FROM handoffs h \
                 WHERE h.state = 'delivered' AND (h.thread_owner_text IS NOT NULL OR ({CATEGORY}))) \
             OR NOT EXISTS (SELECT 1 FROM inbox i WHERE i.id = r.inbox_id AND i.target = r.target \
                            AND i.created_ms = r.created_ms AND i.state = 'delivered'))"
        ),
        [],
    )
    .map(drop)
}

/// The current or last input to the target, including an uncertain write that may have reached it.
const NEWEST_DELIVERY: &str = "SELECT id FROM deliveries \
    WHERE target IN (?1, ?2 || ?1, ?3 || ?1) AND state IN ('sent', 'delivered', 'in_doubt') \
    ORDER BY sent_ms DESC, rowid DESC LIMIT 1";

/// A status read never needs inbox bodies or a transcript scan. The oldest outstanding
/// write identifies the process whose busy turn may be holding confirmation.
#[derive(Clone, Debug, Default)]
pub(crate) struct InboxStatus {
    pub(crate) waiting: usize,
    pub(crate) notes: usize,
    pub(crate) owners: usize,
    pub(crate) pending_ms: Option<i64>,
    pub(crate) sent: usize,
    pub(crate) sent_ms: Option<i64>,
    pub(crate) sent_handle: Option<String>,
    pub(crate) sent_session: Option<String>,
    pub(crate) in_doubt: usize,
    pub(crate) doubt_ms: Option<i64>,
}

/// A bounded group of outstanding relay work. Only owner relay status needs the oldest route.
pub(crate) struct RelayWait {
    pub(crate) relay: String,
    pub(crate) phase: String,
    pub(crate) reason: String,
    pub(crate) since_ms: i64,
    pub(crate) count: usize,
    pub(crate) room: String,
    pub(crate) message: Option<String>,
}

impl Reads {
    /// One row per kind, including managed workflows. With one MIN, SQLite takes the
    /// handle and session from a row at that minimum. A resend starts a new write clock.
    pub(crate) fn inbox_status(&self, target: &str) -> rusqlite::Result<InboxStatus> {
        let mut stmt = self.0.prepare_cached(
            "SELECT CASE WHEN i.state <> 'pending' THEN i.state WHEN i.owner THEN 'owner' \
             WHEN i.urgent THEN 'urgent' ELSE 'note' END AS bucket, COUNT(*), \
             MIN(CASE i.state WHEN 'sent' THEN COALESCE(d.sent_ms, i.updated_ms) \
                 WHEN 'in_doubt' THEN i.updated_ms ELSE i.created_ms END), d.handle, d.session_id \
             FROM inbox i LEFT JOIN deliveries d ON d.id = i.delivery_id \
             WHERE i.target IN (?1, ?2 || ?1, ?3 || ?1) \
             AND i.state IN ('pending', 'sent', 'in_doubt') GROUP BY bucket",
        )?;
        let mut rows = stmt.query(mailbox(target))?;
        let mut status = InboxStatus::default();
        while let Some(row) = rows.next()? {
            let count = usize::try_from(row.get::<_, i64>(1)?).unwrap_or(usize::MAX);
            match row.get::<_, String>(0)?.as_str() {
                "urgent" => status.waiting += count,
                "owner" => {
                    status.waiting += count;
                    status.owners = count;
                    status.pending_ms = row.get(2)?;
                }
                "sent" => {
                    status.sent = count;
                    status.sent_ms = row.get(2)?;
                    status.sent_handle = row.get(3)?;
                    status.sent_session = row.get(4)?;
                }
                "in_doubt" => {
                    status.in_doubt = count;
                    status.doubt_ms = row.get(2)?;
                }
                "note" => status.notes = count,
                _ => return Err(rusqlite::Error::InvalidQuery),
            }
        }
        Ok(status)
    }

    /// The start of the current stretch of holds, not the opening of the lane or the
    /// time of a later history note that kept it held.
    pub(crate) fn held_since(&self, key: &str) -> rusqlite::Result<Option<i64>> {
        self.0
            .prepare_cached(
                "SELECT at_ms FROM lane_history WHERE key = ?1 AND state = 'held' AND seq > \
             COALESCE((SELECT MAX(seq) FROM lane_history WHERE key = ?1 AND state <> 'held'), 0) \
             ORDER BY seq LIMIT 1",
            )?
            .query_row([key], |row| row.get(0))
            .optional()
    }

    /// Distinct clocks: intake and reply count requests, dispatch counts parts. Outstanding
    /// obligations survive both the recent history window and abandonment of automatic answers.
    /// Group before returning, with one representative route at each minimum, never message text.
    pub(crate) fn relay_waits(&self, relay: Option<&str>) -> rusqlite::Result<Vec<RelayWait>> {
        let mut stmt = self.0.prepare_cached(
            "WITH waits(relay, phase, reason, since_ms, room, message) AS ( \
                SELECT relay, 'intake', 'queued', created_ms, room, message FROM arrival_queue \
                 WHERE (?1 IS NULL OR relay = ?1) \
                UNION ALL SELECT relay, 'intake', 'held', updated_ms, room, NULL FROM positions \
                 WHERE held IS NOT NULL AND (?1 IS NULL OR relay = ?1) \
                UNION ALL SELECT o.relay, 'reply', CASE \
                    WHEN h.answer IS NULL THEN 'handoff_missing' \
                    WHEN h.answer IN ('abandoned', 'dropped', 'posting') THEN h.answer \
                    WHEN h.state IN ('failed', 'in_doubt') THEN h.state ELSE 'unanswered' END, \
                    o.admitted_ms, o.room, o.message FROM owed_replies o \
                 LEFT JOIN handoffs h USING (relay, room, message) \
                 WHERE o.settled_ms IS NULL AND (?1 IS NULL OR o.relay = ?1) \
                UNION ALL SELECT relay, 'dispatch', CASE \
                    WHEN retry_done THEN 'retry_unconfirmed' WHEN uncertain THEN 'post_unconfirmed' \
                    ELSE 'post_or_retry_pending' END, created_ms, room, \
                    CASE WHEN instr(source, '~') > 0 THEN substr(source, 1, instr(source, '~') - 1) \
                         ELSE source END FROM outbox_parts \
                 WHERE state = 'pending' AND (?1 IS NULL OR relay = ?1)) \
             SELECT relay, phase, reason, MIN(since_ms), COUNT(*), room, message FROM waits \
             GROUP BY relay, phase, reason ORDER BY 4",
        )?;
        stmt.query_map([relay], |row| {
            Ok(RelayWait {
                relay: row.get(0)?,
                phase: row.get(1)?,
                reason: row.get(2)?,
                since_ms: row.get(3)?,
                count: usize::try_from(row.get::<_, i64>(4)?).unwrap_or(usize::MAX),
                room: row.get(5)?,
                message: row.get(6)?,
            })
        })?
        .collect()
    }

    /// Records left starting or live (recovery, HOST req. 85).
    pub(crate) fn open_sessions(&self) -> rusqlite::Result<Vec<SessionRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions WHERE state IN ('starting', 'live') OR (session_id IS NULL AND state = 'held') ORDER BY started_ms"
        ))?;
        stmt.query_map([], session_from_row)?.collect()
    }

    /// Pending, sent and in-doubt inbox rows of a target, oldest first.
    pub(crate) fn inbox_open(&self, target: &str) -> rusqlite::Result<Vec<InboxRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {INBOX_COLUMNS} FROM inbox WHERE target IN (?1, ?2 || ?1, ?3 || ?1) \
             AND state IN ('pending', 'sent', 'in_doubt') ORDER BY id"
        ))?;
        stmt.query_map(mailbox(target), inbox_from_row)?.collect()
    }

    /// Only unsent input belongs in a new batch. Don't load the bodies of earlier writes.
    pub(crate) fn inbox_pending(&self, target: &str) -> rusqlite::Result<Vec<InboxRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {INBOX_COLUMNS} FROM inbox WHERE target IN (?1, ?2 || ?1, ?3 || ?1) \
             AND state IN ('pending', 'sent', 'in_doubt') AND state IS 'pending' ORDER BY id"
        ))?;
        stmt.query_map(mailbox(target), inbox_from_row)?.collect()
    }

    /// Match outstanding replies in a waiting handoff, without loading the queued texts.
    pub(crate) fn pending_engine_handoff(&self, digest: &str) -> rusqlite::Result<bool> {
        let pattern = format!("{}:{digest}", engine_handoff_identity("*"));
        self.0
            .prepare_cached(
                "SELECT 1 FROM inbox WHERE target = ?1 AND sender = ?2 AND owner = 0 \
                 AND state IN ('pending', 'sent', 'in_doubt') AND state IS 'pending' \
                 AND identity GLOB ?3",
            )?
            .exists(params![LEAD, HUB_SENDER, pattern])
    }

    /// Whether a pending urgent or owner message waits for the target.
    pub(crate) fn inbox_waking_pending(
        &self,
        target: &str,
        skip_sender: Option<&str>,
    ) -> rusqlite::Result<bool> {
        // Match the open-state predicate so SQLite can use the partial inbox_open index.
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM inbox WHERE target IN (?1, ?2 || ?1, ?3 || ?1) \
             AND state IN ('pending', 'sent', 'in_doubt') AND state = 'pending' \
             AND (owner <> 0 OR (urgent <> 0 AND sender IS NOT ?4)))",
            params![
                target,
                WORKFLOW_TARGET_PREFIX,
                RESET_TARGET_PREFIX,
                skip_sender
            ],
            |r| r.get(0),
        )
    }

    /// A written batch or a waiting wake blocks sleep. Quiet notes and uncertain
    /// deliveries stay in the inbox without having to load their bodies here.
    pub(super) fn inbox_blocks_sleep(&self, target: &str) -> rusqlite::Result<bool> {
        self.0
            .prepare_cached(
                "SELECT 1 FROM inbox WHERE target IN (?1, ?2 || ?1, ?3 || ?1) \
                 AND state IN ('pending', 'sent', 'in_doubt') \
                 AND (state = 'sent' OR (state = 'pending' AND (urgent <> 0 OR owner <> 0)))",
            )?
            .exists(mailbox(target))
    }

    /// Count in-doubt rows without reading message bodies. Include the partial index predicate.
    pub(crate) fn inbox_in_doubt_count(&self, target: &str) -> rusqlite::Result<i64> {
        self.0.query_row(
            "SELECT count(*) FROM inbox WHERE target IN (?1, ?2 || ?1, ?3 || ?1) AND state = 'in_doubt' \
             AND state IN ('pending', 'sent', 'in_doubt')",
            mailbox(target),
            |r| r.get(0),
        )
    }

    /// One inbox row.
    pub(crate) fn inbox_row(&self, id: i64) -> rusqlite::Result<Option<InboxRow>> {
        self.0
            .query_row(
                &format!("SELECT {INBOX_COLUMNS} FROM inbox WHERE id = ?1"),
                [id],
                inbox_from_row,
            )
            .optional()
    }

    pub(crate) fn owner_delivery(&self, delivery: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM inbox WHERE delivery_id = ?1 AND owner = 1)",
            [delivery],
            |r| r.get(0),
        )
    }

    /// The inbox rows of one delivery.
    pub(crate) fn inbox_rows_of(&self, delivery: &str) -> rusqlite::Result<Vec<InboxRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {INBOX_COLUMNS} FROM inbox WHERE delivery_id = ?1 ORDER BY id"
        ))?;
        stmt.query_map([delivery], inbox_from_row)?.collect()
    }

    /// The inbox rows of a target's newest delivery that reached or may have reached it: the input
    /// its current or last turn works on.
    pub(crate) fn newest_delivery_rows(&self, target: &str) -> rusqlite::Result<Vec<InboxRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {INBOX_COLUMNS} FROM inbox WHERE delivery_id = ({NEWEST_DELIVERY}) ORDER BY id"
        ))?;
        stmt.query_map(mailbox(target), inbox_from_row)?.collect()
    }

    /// Whether a once-only identity is known for a target: remembered, or on a row of its inbox.
    pub(crate) fn identity_known(&self, target: &str, identity: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM once_ids WHERE target = ?1 AND identity = ?2) \
             OR EXISTS (SELECT 1 FROM inbox WHERE target = ?1 AND identity = ?2)",
            params![notice_target(target, identity), identity],
            |r| r.get(0),
        )
    }

    /// Where one delivery stands, `None` for an unknown ID.
    pub(crate) fn delivery_state(
        &self,
        target: &str,
        id: &str,
    ) -> rusqlite::Result<Option<String>> {
        let [target, workflow, reset] = mailbox(target);
        self.0
            .prepare_cached(
                "SELECT state FROM deliveries WHERE id = ?1 AND target IN (?2, ?3 || ?2, ?4 || ?2)",
            )?
            .query_row([id, target, workflow, reset], |r| r.get(0))
            .optional()
    }

    /// One delivery, `None` for an unknown ID.
    pub(crate) fn delivery(&self, id: &str) -> rusqlite::Result<Option<DeliveryRow>> {
        self.0
            .query_row(
                &format!("SELECT {DELIVERY_COLUMNS} FROM deliveries WHERE id = ?1"),
                [id],
                delivery_from_row,
            )
            .optional()
    }

    /// The receipt a request ID left, `None` for an unknown ID.
    pub(crate) fn receipt(
        &self,
        target: &str,
        request_id: &str,
    ) -> rusqlite::Result<Option<StoredReceipt>> {
        self.0
            .query_row(
                "SELECT inbox_id, digest FROM receipts WHERE target = ?1 AND request_id = ?2",
                params![target, request_id],
                |r| {
                    Ok(StoredReceipt {
                        inbox_id: r.get(0)?,
                        digest: r.get(1)?,
                    })
                },
            )
            .optional()
    }

    /// SQLite can reuse a retired inbox ID. Read both sides in one snapshot and
    /// require the original admission, including its physical mailbox and digest.
    pub(crate) fn admission(
        &self,
        target: &str,
        request_id: &str,
    ) -> rusqlite::Result<Option<Admission>> {
        self.0
            .query_row(
                "SELECT i.id, i.sender, i.text, i.urgent, i.owner, i.identity, i.state, \
                 i.delivery_id, i.created_ms, i.target, r.digest, r.inbox_id IS NULL \
                 FROM receipts r LEFT JOIN inbox i ON i.id = r.inbox_id AND i.created_ms = r.created_ms \
                 WHERE r.target = ?1 AND r.request_id = ?2",
                params![target, request_id],
                |r| {
                    if r.get::<_, bool>(11)? {
                        return Ok(Admission::Reserved);
                    }
                    let Some(address) = r.get::<_, Option<String>>(9)? else {
                        return Ok(Admission::Expired);
                    };
                    let row = inbox_from_row(r)?;
                    if address != inbox_target(target, &row.sender, row.identity.as_deref())
                        || prompt_digest(&row.sender, &row.text) != r.get::<_, String>(10)?
                    {
                        return Ok(Admission::Expired);
                    }
                    Ok(Admission::Inbox(row))
                },
            )
            .optional()
    }

    /// The text a request ID put in `target`'s inbox, as handed over; `None` once it is gone.
    pub(crate) fn received_text(
        &self,
        target: &str,
        request_id: &str,
    ) -> rusqlite::Result<Option<String>> {
        Ok(match self.admission(target, request_id)? {
            Some(Admission::Inbox(row)) => Some(row.text),
            _ => None,
        })
    }

    /// Whether an owner message with this request ID would be stored now and its batch recorded
    /// under `delivery`: the ID left no receipt and no delivery has that ID (decision 15: the wake
    /// writes before its commit lands, so it decides first).
    pub(crate) fn admits_at_once(
        &self,
        target: &str,
        request_id: &str,
        delivery: &str,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM receipts WHERE target = ?1 AND request_id = ?2) \
             AND NOT EXISTS (SELECT 1 FROM deliveries WHERE id = ?3)",
            params![target, request_id, delivery],
            |r| r.get(0),
        )
    }

    /// The transcripts of a role's newest `limit` session records, newest first.
    pub(crate) fn session_files(&self, role: &str, limit: u32) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.0.prepare(
            "SELECT session_file FROM sessions WHERE role = ?1 AND session_file IS NOT NULL \
             GROUP BY session_file ORDER BY MAX(started_ms) DESC LIMIT ?2",
        )?;
        stmt.query_map(params![role, limit], |r| r.get(0))?
            .collect()
    }
}

/// A steer never entered the inbox. By contrast an expired admission may have
/// reached OMP and must not be sent again.
pub(crate) enum Admission {
    Reserved,
    Expired,
    Inbox(InboxRow),
}

/// A stored receipt: its message digest and the inbox row it stored, if it stored one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredReceipt {
    pub(crate) inbox_id: Option<i64>,
    pub(crate) digest: String,
}

/// Where a target's notices under one identity stand.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NoticeState {
    /// The newest one not yet written: its text and whether it wakes the target.
    pub(crate) pending: Option<(String, bool)>,
    /// One is written and not confirmed yet.
    pub(crate) sent: bool,
    /// One is in doubt, and no batch written to the target after it was confirmed.
    pub(crate) doubted: bool,
    /// When one that wakes the target was last written.
    pub(crate) woke_ms: Option<i64>,
}

type DoubtedEntry = (InboxRow, Option<String>);

impl Reads {
    /// Any unconfirmed delivery, optionally excluding one running binding. A different
    /// process, even on the same transcript, needs reconciliation before new work.
    pub(crate) fn has_sent_deliveries(
        &self,
        target: &str,
        except: Option<(&str, &str, &str)>,
    ) -> rusqlite::Result<bool> {
        self.0
            .prepare_cached(
                "SELECT 1 FROM deliveries WHERE target IN (?1, ?2 || ?1, ?3 || ?1) \
                 AND state IN ('sent', 'in_doubt') AND state = 'sent' \
                 AND (handle, session_id, session_file) IS NOT (?4, ?5, ?6)",
            )?
            .exists(params![
                target,
                WORKFLOW_TARGET_PREFIX,
                RESET_TARGET_PREFIX,
                except.map(|b| b.0),
                except.map(|b| b.1),
                except.map(|b| b.2),
            ])
    }

    /// Original write order, even across a resend (which updates `sent_ms`) or a clock tie.
    pub(crate) fn sent_deliveries(&self, target: &str) -> rusqlite::Result<Vec<DeliveryRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {DELIVERY_COLUMNS} FROM deliveries WHERE target IN (?1, ?2 || ?1, ?3 || ?1) \
             AND state IN ('sent', 'in_doubt') AND state = 'sent' ORDER BY rowid"
        ))?;
        stmt.query_map(mailbox(target), delivery_from_row)?
            .collect()
    }

    /// Group the batch markers by the original transcript, without loading prompt text.
    pub(crate) fn doubted_deliveries(
        &self,
        target: &str,
    ) -> rusqlite::Result<BTreeMap<String, Vec<String>>> {
        let mut stmt = self.0.prepare_cached(
            "SELECT session_file, id FROM deliveries WHERE target IN (?1, ?2 || ?1, ?3 || ?1) \
             AND state IN ('sent', 'in_doubt') AND state = 'in_doubt'",
        )?;
        let mut rows = stmt.query(mailbox(target))?;
        let mut files = BTreeMap::<String, Vec<String>>::new();
        while let Some(row) = rows.next()? {
            files.entry(row.get(0)?).or_default().push(row.get(1)?);
        }
        Ok(files)
    }

    /// Where the target's notices under `identity` stand. Only a pending notice's text is read.
    pub(crate) fn notice_state(
        &self,
        target: &str,
        identity: &str,
        refresh_only: bool,
    ) -> rusqlite::Result<NoticeState> {
        let mut stmt = self.0.prepare(
            "SELECT i.state, i.urgent, CASE WHEN i.state = 'pending' THEN i.text END, d.sent_ms \
             FROM inbox i LEFT JOIN deliveries d ON d.id = i.delivery_id WHERE i.target = ?1 \
             AND i.identity = ?2 AND i.state IN ('pending', 'sent', 'in_doubt') ORDER BY i.id DESC",
        )?;
        let address = notice_target(target, identity);
        let rows = stmt.query_map(params![address, identity], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?;
        let mut state = NoticeState::default();
        let mut doubted_ms: Option<i64> = None;
        for row in rows {
            let (s, urgent, text, written) = row?;
            match s.as_str() {
                "pending" => state.pending = state.pending.or(text.map(|t| (t, urgent))),
                "sent" => state.sent = true,
                _ => doubted_ms = doubted_ms.max(written),
            }
        }
        if refresh_only {
            return Ok(state);
        }
        if let Some(at) = doubted_ms {
            state.doubted = !self.0.query_row(
                "SELECT EXISTS (SELECT 1 FROM deliveries WHERE target IN (?1, ?2 || ?1, ?3 || ?1) \
                 AND state = 'delivered' AND sent_ms > ?4)",
                params![target, WORKFLOW_TARGET_PREFIX, RESET_TARGET_PREFIX, at],
                |r| r.get::<_, bool>(0),
            )?;
        }
        state.woke_ms = self.0.query_row(
            "SELECT MAX(sent_ms) FROM (\
                 SELECT d.sent_ms FROM inbox i JOIN deliveries d ON d.id = i.delivery_id \
                 WHERE i.target = ?1 AND i.identity = ?2 AND i.urgent = 1 \
                 UNION ALL \
                 SELECT d.sent_ms FROM meta m JOIN deliveries d ON d.id = m.value \
                 WHERE m.key = 'lead.deferred_alarm' AND d.target IN (?1, ?4 || ?1) AND ?2 = ?3)",
            params![address, identity, IN_DOUBT_NOTICE, RESET_TARGET_PREFIX],
            |r| r.get(0),
        )?;
        Ok(state)
    }

    /// The target's in-doubt entries that are not notices about deliveries in doubt, oldest first:
    /// how many there are, and the first `limit` with each text cut to `chars` characters and the
    /// reason its batch is in doubt.
    pub(crate) fn doubted_entries(
        &self,
        target: &str,
        limit: u32,
        chars: u32,
    ) -> rusqlite::Result<(i64, Vec<DoubtedEntry>)> {
        let mut stmt = self.0.prepare(
            "SELECT i.id, i.sender, substr(i.text, 1, ?3), i.urgent, i.owner, i.identity, i.state, \
             i.delivery_id, i.created_ms, d.detail, COUNT(*) OVER () \
             FROM inbox i LEFT JOIN deliveries d ON d.id = i.delivery_id \
             WHERE i.target IN (?1, ?6 || ?1, ?7 || ?1) AND i.state = 'in_doubt' AND (i.identity IS NULL \
             OR (i.identity <> ?4 AND substr(i.identity, 1, length(?5)) <> ?5)) \
             ORDER BY i.id LIMIT ?2",
        )?;
        let mut count = 0;
        let rows = stmt
            .query_map(
                params![
                    target,
                    limit,
                    chars,
                    IN_DOUBT_NOTICE,
                    IN_DOUBT_PREFIX,
                    WORKFLOW_TARGET_PREFIX,
                    RESET_TARGET_PREFIX
                ],
                |r| {
                    let reason: Option<String> = r.get(9)?;
                    Ok((inbox_from_row(r)?, reason, r.get::<_, i64>(10)?))
                },
            )?
            .map(|row| {
                row.map(|(entry, reason, total)| {
                    count = total;
                    (entry, reason)
                })
            })
            .collect::<rusqlite::Result<_>>()?;
        Ok((count, rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::Workflow;
    use crate::host::inbox::{batch_text, workflow_sender};
    use crate::store::Store;
    use crate::store::tests::open_temp;

    fn admit(target: &str, rid: Option<&str>, text: &str, identity: Option<&str>) -> HostWrite {
        HostWrite::Admit(Admit {
            target: target.into(),
            request_id: rid.map(Into::into),
            digest: format!("d-{text}"),
            sender: "owner".into(),
            text: text.into(),
            urgent: true,
            owner: true,
            identity: identity.map(Into::into),
        })
    }

    #[test]
    fn admission_retires_refused_events_atomically() -> Result<(), crate::store::StoreError> {
        use crate::store::lead::{LeadWrite, write};
        let dir = crate::sys::fs::tests::scratch("refused-events");
        let path = dir.join("cataly.db");
        let mut db = rusqlite::Connection::open(&path)?;
        crate::store::schema::migrate(&mut db, &dir.join("backup"))?;
        db.execute_batch(
            "INSERT INTO meta VALUES ('lead_cursor','0');
             INSERT INTO events(id,at_ms,job,subject,kind,severity,text,urgent,dry)
             VALUES (1,1,'hub','timer','timer.fired','info','one',1,0),
                    (2,1,'hub','job','stream.line','info','two',1,0);",
        )?;
        for restart in [false, true] {
            for (id, target, identity) in [(1, LEAD, "event:1"), (2, "lane", "job:r:event:2")] {
                let states = ["refused", "pending", "sent", "in_doubt", "delivered"];
                for state in states.into_iter().chain(states.into_iter().rev()) {
                    db.execute_batch(
                        "DELETE FROM inbox; DELETE FROM meta WHERE key GLOB 'lead_retry:*';",
                    )?;
                    let tx = db.transaction()?;
                    let page = LeadWrite::RoutePage {
                        through: 2,
                        refused: vec![id],
                    };
                    write(&tx, &page, 1)?;
                    tx.commit()?;
                    let sender = if target == LEAD {
                        HUB_SENDER
                    } else {
                        WATCH_SENDER
                    };
                    let note = Admit {
                        target: target.into(),
                        request_id: None,
                        digest: "d".into(),
                        sender: sender.into(),
                        text: "event".into(),
                        urgent: true,
                        owner: false,
                        identity: Some(identity.into()),
                    };
                    let tx = db.transaction()?;
                    super::admit(&tx, &note, 2)?;
                    if state == "refused" {
                        tx.rollback()?;
                    } else {
                        tx.execute("UPDATE inbox SET state=?1", [state])?;
                        tx.commit()?;
                    }
                    if restart {
                        db = rusqlite::Connection::open(&path)?;
                    }
                    let reads = Reads(db);
                    assert_eq!(reads.meta("lead_cursor")?.as_deref(), Some("2"));
                    let expected = if state == "refused" { vec![id] } else { vec![] };
                    assert_eq!(
                        reads.refused_events()?,
                        expected,
                        "{target} {state} {restart}"
                    );
                    db = reads.0;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn only_actionable_lead_mail_blocks_sleep() -> Result<(), crate::store::StoreError> {
        let dir = crate::sys::fs::tests::scratch("sleep-mail");
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut db, &dir.join("backup"))?;
        let reads = Reads(db);
        for target in ["lead", "workflow:lead", "reset:lead", "work-1"] {
            for (state, urgent, owner, blocks) in [
                ("pending", false, false, false),
                ("pending", true, false, true),
                ("pending", false, true, true),
                ("sent", false, false, true),
                ("in_doubt", true, true, false),
                ("delivered", true, true, false),
            ] {
                reads.0.execute(
                    "INSERT INTO inbox (target, sender, text, urgent, owner, state, created_ms, updated_ms)
                     VALUES (?1, 'hub', 'message', ?2, ?3, ?4, 0, 0)",
                    params![target, urgent, owner, state],
                )?;
                for with_work in [false, true] {
                    assert_eq!(
                        reads.lead_can_sleep(0, with_work)?,
                        target == "work-1" || !blocks,
                        "{target}: {state} urgent={urgent} owner={owner} with_work={with_work}"
                    );
                }
                reads.0.execute("DELETE FROM inbox", [])?;
            }
        }
        Ok(())
    }

    #[test]
    fn late_proof_settles_only_doubted_mailbox_rows() -> Result<(), crate::store::StoreError> {
        let dir = crate::sys::fs::tests::scratch("late-proof");
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut db, &dir.join("backup"))?;
        let mut reads = Reads(db);
        reads.0.execute_batch(
            "INSERT INTO deliveries (id, target, handle, session_id, session_file, kind, text,
                                     state, created_ms, sent_ms) VALUES
             ('a', 'workflow:w', 'h', 's', '/f', 'wake', 'a', 'in_doubt', 1, 1),
             ('b', 'reset:w', 'h', 's', '/f', 'wake', 'b', 'in_doubt', 1, 1),
             ('c', 'w', 'h', 's', '/f', 'wake', 'c', 'in_doubt', 1, 1),
             ('d', 'lead', 'h', 's', '/f', 'wake', 'd', 'in_doubt', 1, 1);
             INSERT INTO inbox (target, sender, text, urgent, owner, identity, state,
                                delivery_id, created_ms, updated_ms)
             SELECT target, 'hub', text, 1, 0, id, state, id, 1, 1 FROM deliveries;
             INSERT INTO inbox (id, target, sender, text, urgent, owner, identity, state,
                                delivery_id, created_ms, updated_ms) VALUES
             (5, 'w', 'hub', 'old', 1, 0, 'old', 'failed', 'a', 1, 1),
             (6, 'lead', 'cataly', 'a', 1, 0, 'in-doubt:a', 'pending', NULL, 2, 2),
             (7, 'lead', 'cataly', 'c', 1, 0, 'in-doubt:c', 'pending', NULL, 2, 2),
             (8, 'lead', 'cataly', 'b', 1, 0, 'in-doubt:b', 'in_doubt', 'd', 2, 2);",
        )?;
        let mut files = reads.doubted_deliveries("w")?;
        let mut ids = files.remove("/f").unwrap();
        ids.sort();
        assert_eq!(ids, ["a", "b", "c"]);
        ids.push("d".into());
        let tx = reads.0.transaction()?;
        resolve(&tx, Resolution::One("c"), "misdelivered", None, 3)?;
        let proof = HostWrite::ConfirmDoubted {
            target: "w".into(),
            ids,
        };
        assert_eq!(write(&tx, &proof, 4)?, HostDone::Rows(2));
        assert_eq!(write(&tx, &proof, 5)?, HostDone::Rows(0));
        let delayed = Admit {
            target: LEAD.into(),
            request_id: None,
            digest: "notice".into(),
            sender: HUB_SENDER.into(),
            text: "already confirmed".into(),
            urgent: true,
            owner: false,
            identity: Some("in-doubt:a".into()),
        };
        assert_eq!(super::admit(&tx, &delayed, 6)?, Admitted::Seen);
        tx.commit()?;
        assert_eq!(reads.delivery("c")?.unwrap().state, "misdelivered");
        assert_eq!(reads.delivery("d")?.unwrap().state, "in_doubt");
        let remembered = reads
            .0
            .prepare("SELECT target, identity FROM once_ids ORDER BY identity")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
        assert_eq!(
            remembered,
            [
                ("workflow:w".into(), "a".into()),
                ("reset:w".into(), "b".into())
            ]
        );
        assert_eq!(reads.inbox_row(5)?.unwrap().state, "failed");
        assert_eq!(reads.inbox_row(6)?.unwrap().state, "failed");
        assert_eq!(reads.inbox_row(7)?.unwrap().state, "pending");
        assert_eq!(reads.inbox_row(8)?.unwrap().state, "in_doubt");
        Ok(())
    }

    #[test]
    fn a_retired_warning_cannot_leave_in_a_prepared_batch() -> rusqlite::Result<()> {
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut db, std::path::Path::new("")).unwrap();
        let mut reads = Reads(db);
        let tx = reads.0.transaction()?;
        tx.execute_batch(
            "INSERT INTO inbox (id, target, sender, text, urgent, owner, identity, state,
                                created_ms, updated_ms) VALUES
             (1, 'lead', 'owner', 'first', 1, 1, NULL, 'pending', 1, 1),
             (2, 'lead', 'cataly', 'old', 1, 0, 'in-doubt:a', 'failed', 1, 2);",
        )?;
        let HostWrite::Admit(admit) = admit(LEAD, Some("next"), "message 2", None) else {
            unreachable!()
        };
        let delivery = DeliveryRow {
            id: "b2".into(),
            target: LEAD.into(),
            handle: "h".into(),
            session_id: "s".into(),
            session_file: "/f".into(),
            kind: "wake".into(),
            text: batch_text("b2", &[("owner", 1, "first"), (HUB_SENDER, 1, "old")]),
            state: "sent".into(),
            resent: false,
            created_ms: 3,
            sent_ms: 3,
            detail: None,
        };
        let stale = HostWrite::Send {
            delivery: delivery.clone(),
            inbox: vec![1, 2],
        };
        assert_eq!(write(&tx, &stale, 3)?, HostDone::Rows(0));
        let with_owner = HostWrite::AdmitSend {
            admit,
            delivery,
            inbox: vec![1, 2],
        };
        assert_eq!(write(&tx, &with_owner, 4)?, HostDone::Queued(3));
        tx.commit()?;
        assert!(reads.delivery("b2")?.is_none());
        let pending = reads.inbox_pending(LEAD)?;
        let texts: Vec<_> = pending.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["first", "message 2"]);
        Ok(())
    }

    #[test]
    fn last_late_proof_retires_the_lead_warning() -> Result<(), crate::store::StoreError> {
        let dir = crate::sys::fs::tests::scratch("late-warning");
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut db, &dir.join("backup"))?;
        let mut reads = Reads(db);
        reads.0.execute_batch(
            "INSERT INTO deliveries (id, target, handle, session_id, session_file, kind, text,
                                     state, created_ms, sent_ms) VALUES
             ('a', 'lead', 'h', 's', '/f', 'wake', 'a', 'in_doubt', 1, 1),
             ('b', 'reset:lead', 'h', 's', '/f', 'wake', 'b', 'in_doubt', 1, 1);
             INSERT INTO inbox (id, target, sender, text, urgent, owner, identity, state,
                                delivery_id, created_ms, updated_ms) VALUES
             (1, 'lead', 'owner', 'a', 1, 1, NULL, 'in_doubt', 'a', 1, 1),
             (2, 'reset:lead', 'hub', 'b', 1, 0, 'reset', 'in_doubt', 'b', 1, 1),
             (3, 'lead', 'cataly', 'old', 1, 0, 'in-doubt:x', 'in_doubt', 'x', 1, 1),
             (4, 'lead', 'cataly', 'alarm', 1, 0, 'latest:in-doubt', 'pending', NULL, 2, 2);",
        )?;
        for (id, warning) in [("a", "pending"), ("b", "failed")] {
            let tx = reads.0.transaction()?;
            let proof = HostWrite::ConfirmDoubted {
                target: LEAD.into(),
                ids: vec![id.into()],
            };
            assert_eq!(write(&tx, &proof, 3)?, HostDone::Rows(1));
            tx.commit()?;
            assert_eq!(reads.inbox_row(4)?.unwrap().state, warning);
            assert_eq!(reads.inbox_row(3)?.unwrap().state, "in_doubt");
        }
        Ok(())
    }

    #[test]
    fn deferred_wake_keeps_only_the_newest_note() -> Result<(), crate::store::StoreError> {
        let dir = crate::sys::fs::tests::scratch("deferred-wake");
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut db, &dir.join("backup"))?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "INSERT INTO deliveries (id, target, handle, session_id, session_file, kind, text,
                                     state, created_ms, sent_ms) VALUES
             ('d1', 'lead', 'h', 's', '/f', 'wake', 'batch', 'sent', 1, 1),
             ('d2', 'lead', 'h', 's', '/f', 'wake', 'other', 'sent', 2, 2);
             INSERT INTO inbox (id, target, sender, text, urgent, owner, identity, state,
                                delivery_id, created_ms, updated_ms) VALUES
             (1, 'lead', 'hub', 'old', 1, 0, 'latest:recap', 'sent', 'd1', 1, 1),
             (2, 'lead', 'hub', 'keep', 1, 0, 'event:1', 'sent', 'd1', 1, 1),
             (3, 'lead', 'hub', 'other', 1, 0, 'event:2', 'sent', 'd2', 2, 2),
             (4, 'lead', 'hub', 'new', 1, 0, 'latest:recap', 'pending', NULL, 3, 3);",
        )?;
        resolve(
            &tx,
            Resolution::One("d2"),
            "delivered",
            Some("confirmed"),
            4,
        )?;
        for id in ["d1", "d2"] {
            let refusal = HostWrite::DeferWake {
                id: id.into(),
                reason: "refused".into(),
            };
            write(&tx, &refusal, 5)?;
        }
        tx.commit()?;
        let reads = Reads(db);
        let attempt = reads.delivery("d1")?.unwrap();
        assert_eq!(attempt.state, "superseded");
        assert_eq!(attempt.detail.as_deref(), Some("refused"));
        assert_eq!(reads.inbox_row(1)?.unwrap().state, "failed");
        let kept = reads.inbox_row(2)?.unwrap();
        assert_eq!(kept.state, "pending");
        assert!(!kept.urgent);
        assert_eq!(kept.delivery_id, None);
        assert_eq!(kept.identity.as_deref(), Some("event:1"));
        assert_eq!(kept.text, "keep");
        assert_eq!(reads.delivery("d2")?.unwrap().state, "delivered");
        assert_eq!(reads.inbox_row(3)?.unwrap().state, "delivered");
        let newer = reads.inbox_row(4)?.unwrap();
        assert_eq!(newer.state, "pending");
        assert!(newer.urgent);
        Ok(())
    }

    #[test]
    fn deferred_wake_trims_only_excess_ordinary_mail() -> Result<(), crate::store::StoreError> {
        let dir = crate::sys::fs::tests::scratch("deferred-overflow");
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut db, &dir.join("backup"))?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "INSERT INTO deliveries (id, target, handle, session_id, session_file, kind, text,
                                     state, created_ms, sent_ms) VALUES
             ('d', 'lead', 'h', 's', '/f', 'wake', 'batch', 'sent', 1, 1);
             INSERT INTO inbox (id, target, sender, text, urgent, owner, identity, state,
                                delivery_id, created_ms, updated_ms) VALUES
             (1, 'lead', 'owner', '', 0, 1, NULL, 'pending', NULL, 0, 0),
             (2, 'lead', 'hub', '', 0, 0, 'lead-handoff:s', 'pending', NULL, 0, 0),
             (3, 'workflow:lead', 'hub', '', 1, 0, NULL, 'pending', NULL, 0, 0),
             (4, 'lead', 'hub', '', 1, 0, 'event:1', 'sent', 'd', 1, 1),
             (5, 'lead', 'hub', '', 0, 0, 'event:2', 'sent', 'd', 1, 1);",
        )?;
        // Leave one ordinary slot for the two returning rows.
        tx.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < ?1)
             INSERT INTO inbox (target, sender, text, urgent, owner, state, created_ms, updated_ms)
             SELECT 'lead', 'hub', '', 0, 0, 'pending', 2, 2 FROM n",
            [INBOX_CAP - 2],
        )?;
        defer_wake(&tx, "d", "refused", 3)?;
        tx.commit()?;
        let reads = Reads(db);
        assert_eq!(reads.inbox_row(4)?.unwrap().state, "failed");
        assert_eq!(reads.inbox_row(5)?.unwrap().state, "pending");
        assert_eq!(
            reads.inbox_open(LEAD)?.len(),
            usize::try_from(INBOX_CAP + 2).unwrap()
        );
        Ok(())
    }

    #[test]
    fn overflow_spares_urgent_while_ordinary_waits() -> Result<(), crate::store::StoreError> {
        let dir = crate::sys::fs::tests::scratch("urgent-overflow");
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut db, &dir.join("backup"))?;
        let tx = db.transaction()?;
        // The oldest message is an urgent reset. The oldest ordinary one is managed work.
        tx.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < ?1)
             INSERT INTO inbox (target, sender, text, urgent, owner, identity, state, created_ms, updated_ms)
             SELECT CASE i WHEN 1 THEN 'reset:lead' WHEN 2 THEN 'workflow:lead' ELSE 'lead' END, 'hub', '', i = 1,
                    0, 'event:' || i, 'pending', 0, 0 FROM n",
            [INBOX_CAP],
        )?;
        let note = Admit {
            target: "lead".into(),
            sender: "hub".into(),
            text: "new".into(),
            identity: None,
            urgent: false,
            owner: false,
            request_id: None,
            digest: String::new(),
        };
        let retired = || {
            tx.prepare("SELECT id FROM inbox WHERE state = 'failed' ORDER BY id")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<i64>>>()
        };
        assert!(matches!(super::admit(&tx, &note, 1)?, Admitted::Stored(_)));
        assert_eq!(retired()?, [2]);
        tx.execute("UPDATE inbox SET urgent = 1 WHERE state = 'pending'", [])?;
        assert!(matches!(super::admit(&tx, &note, 2)?, Admitted::Stored(_)));
        assert_eq!(retired()?, [1, 2]);
        let open: i64 = tx.query_row(
            "SELECT count(*) FROM inbox WHERE state = 'pending'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(open, INBOX_CAP);
        Ok(())
    }

    #[test]
    fn lead_watches_never_displace_an_urgent_obligation() -> Result<(), crate::store::StoreError> {
        let dir = crate::sys::fs::tests::scratch("watch-overflow");
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut db, &dir.join("backup"))?;
        let tx = db.transaction()?;
        tx.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < ?1)
             INSERT INTO inbox (target, sender, text, urgent, owner, state, created_ms, updated_ms)
             SELECT 'lead', 'cataly', 'timer', 1, 0, 'pending', 0, 0 FROM n",
            [INBOX_CAP - 1],
        )?;
        let mut note = Admit {
            target: LEAD.into(),
            sender: WATCH_SENDER.into(),
            text: "watch".into(),
            identity: None,
            urgent: true,
            owner: false,
            request_id: None,
            digest: String::new(),
        };
        super::admit(&tx, &note, 1)?;
        note.sender = "cataly".into();
        super::admit(&tx, &note, 2)?;
        note.sender = WATCH_SENDER.into();
        super::admit(&tx, &note, 3)?;
        tx.commit()?;
        let rows = Reads(db).inbox_open(LEAD)?;
        assert_eq!(rows.len(), usize::try_from(INBOX_CAP).unwrap());
        assert!(rows.iter().all(|row| row.sender == "cataly"));
        Ok(())
    }

    #[test]
    fn admission_merges_pending_rows_without_a_scan() -> Result<(), crate::store::StoreError> {
        use rusqlite::{Connection, StatementStatus};

        let dir = crate::sys::fs::tests::scratch("admission");
        let mut db = Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut db, &dir.join("backup"))?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "INSERT INTO inbox (target, sender, text, urgent, owner, identity, state, created_ms, updated_ms)
             VALUES ('x', 'o', '', 0, 1, NULL, 'pending', 0, 0),
                    ('x', 'c', '', 0, 0, 'lead-handoff:x', 'pending', 0, 0),
                    ('workflow:x', 'c', '', 0, 0, NULL, 'pending', 0, 0),
                    ('x', 'c', '', 0, 0, 'latest:k', 'pending', 0, 0),
                    ('workflow:x', 'c', '', 0, 0, 'latest:k', 'pending', 0, 0),
                    ('x', 'c', '', 0, 0, 'latest:k', 'sent', 0, 0),
                    ('x', 'c', '', 0, 0, 'latest:k', 'in_doubt', 0, 0);",
        )?;
        tx.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 1000)
             INSERT INTO inbox (target, sender, text, urgent, owner, state, created_ms, updated_ms)
             SELECT 'x', 'c', '', 0, 0, CASE WHEN i <= ?1 THEN 'pending' ELSE 'delivered' END, 0, 0 FROM n",
            [INBOX_CAP - 2],
        )?;
        let note = Admit {
            target: "x".into(),
            sender: "c".into(),
            text: "new".into(),
            identity: Some("latest:k".into()),
            urgent: false,
            owner: false,
            request_id: None,
            digest: String::new(),
        };
        assert!(matches!(super::admit(&tx, &note, 1)?, Admitted::Stored(_)));
        // Only the plain copy is replaced. The oldest eligible row across all addresses goes too.
        let retired = tx
            .prepare("SELECT id FROM inbox WHERE state = 'failed' ORDER BY id")?
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(retired, [3, 4]);
        // A cache hit alone does not guarantee that SQLite reused the compiled plan.
        assert!(matches!(super::admit(&tx, &note, 2)?, Admitted::Stored(_)));
        // The second replacement frees its own slot and needs no eviction.
        for (sql, runs) in [(RETIRE_LATEST, 2), (PENDING_COUNT, 2), (RETIRE_OVERFLOW, 1)] {
            let stmt = tx.prepare_cached(sql)?;
            assert_eq!(stmt.get_status(StatementStatus::Run), runs);
            assert_eq!(stmt.get_status(StatementStatus::RePrepare), 0);
            assert_eq!(stmt.get_status(StatementStatus::FullscanStep), 0);
            assert_eq!(stmt.get_status(StatementStatus::Sort), 0);
        }
        Ok(())
    }

    async fn write_rollback_witness(store: &Store) {
        let managed = workflow_sender(Workflow::SuperPlan);
        for (id, sender, brief, sent) in [
            (
                "managedPending",
                managed.as_str(),
                "Plan the waiting work",
                false,
            ),
            ("plainPending", "lead", "Do the waiting work", false),
            (
                "managedSent",
                managed.as_str(),
                "Plan the recovering work",
                true,
            ),
            ("plainSent", "lead", "Do the recovering work", true),
        ] {
            let admit = Admit {
                target: "rollback-lane".into(),
                request_id: Some(id.into()),
                digest: crate::host::inbox::prompt_digest(sender, brief),
                sender: sender.into(),
                text: brief.into(),
                urgent: true,
                owner: false,
                identity: None,
            };
            let write = if sent {
                HostWrite::AdmitSend {
                    admit,
                    delivery: DeliveryRow {
                        id: id.into(),
                        target: "rollback-lane".into(),
                        handle: "attempt".into(),
                        session_id: "session".into(),
                        session_file: "/unused".into(),
                        kind: "wake".into(),
                        text: batch_text(id, &[(sender, 1, brief)]),
                        state: "sent".into(),
                        resent: false,
                        created_ms: 1,
                        sent_ms: if id == "managedSent" { 1 } else { 2 },
                        detail: None,
                    },
                    inbox: vec![],
                }
            } else {
                HostWrite::Admit(admit)
            };
            assert!(matches!(
                store.host(write).await.unwrap(),
                HostDone::Admitted(Admitted::Stored(_))
            ));
        }
    }

    #[tokio::test]
    async fn reopening_keeps_managed_and_ordinary_work_distinct() {
        let (store, writer, dir) = open_temp("workflow-rollback");
        write_rollback_witness(&store).await;
        drop(store);
        writer.join().unwrap().unwrap();

        let db = dir.join("cataly.db");
        // The optional comparison runs the earlier checkout's reader against these exact bytes.
        if let Some(probe) = std::env::var_os("CATALY_PRIOR_WORKFLOW_READER_PROBE") {
            let old = std::process::Command::new(probe)
                .args(["prior_reader_sees_only_ordinary_lane_briefs", "--nocapture"])
                .env("CATALY_WORKFLOW_WITNESS_DB", &db)
                .output()
                .unwrap();
            assert!(
                old.status.success() && String::from_utf8_lossy(&old.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&old.stdout),
                String::from_utf8_lossy(&old.stderr),
            );
            eprint!("{}", String::from_utf8_lossy(&old.stderr));
        }
        let (store, writer) = Store::open(&db, &dir.join("backup")).unwrap();
        store
            .read(|r| {
                // Readers predating managed workflows select only by the ordinary mailbox address.
                let mut legacy = r.0.prepare(
                    "SELECT text FROM inbox WHERE target = 'rollback-lane' AND state = 'pending' \
                     UNION ALL \
                     SELECT text FROM deliveries WHERE target = 'rollback-lane' AND state = 'sent'",
                )?;
                let legacy = legacy
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                assert_eq!(
                    legacy,
                    [
                        "Do the waiting work",
                        "[cataly:plainSent] from lead\nDo the recovering work"
                    ]
                );
                let rows = r.inbox_open("rollback-lane")?;
                let pending: Vec<_> = rows
                    .iter()
                    .filter(|row| row.state == "pending")
                    .map(|row| (sender_workflow(&row.sender), row.text.as_str()))
                    .collect();
                assert_eq!(
                    pending,
                    [
                        (Some(Workflow::SuperPlan), "Plan the waiting work"),
                        (None, "Do the waiting work")
                    ]
                );
                let sent = r.sent_deliveries("rollback-lane")?;
                let workflows: Vec<_> = sent.iter().map(|row| batch_workflow(&row.text)).collect();
                assert_eq!(workflows, [Some(Workflow::SuperPlan), None]);
                Ok(())
            })
            .await
            .unwrap();
        drop(store);
        writer.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn receipts_once_ids_and_resolution() {
        let (store, _writer, _dir) = open_temp("host-rows");
        let first = store
            .host(admit("lead", Some("r1"), "hi", None))
            .await
            .unwrap();
        let HostDone::Admitted(Admitted::Stored(id)) = first else {
            panic!("{first:?}")
        };
        assert_eq!(
            store
                .host(admit("lead", Some("r1"), "hi", None))
                .await
                .unwrap(),
            HostDone::Admitted(Admitted::Earlier(Some(id)))
        );
        assert_eq!(
            store
                .host(admit("lead", Some("r1"), "other", None))
                .await
                .unwrap(),
            HostDone::Admitted(Admitted::Mismatch)
        );
        let once = store
            .host(admit("lead", None, "n", Some("x:1")))
            .await
            .unwrap();
        assert!(matches!(once, HostDone::Admitted(Admitted::Stored(_))));
        assert_eq!(
            store
                .host(admit("lead", None, "n", Some("x:1")))
                .await
                .unwrap(),
            HostDone::Admitted(Admitted::Seen)
        );
        let delivery = DeliveryRow {
            id: "d1".into(),
            target: "lead".into(),
            handle: "h".into(),
            session_id: "s".into(),
            session_file: "/f".into(),
            kind: "wake".into(),
            text: "[cataly:d1]".into(),
            state: "sent".into(),
            resent: false,
            created_ms: 1,
            sent_ms: 1,
            detail: None,
        };
        let open = store.read(|r| r.inbox_open("lead")).await.unwrap();
        store
            .host(HostWrite::Send {
                delivery,
                inbox: open.iter().map(|r| r.id).collect(),
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .read(|r| r.sent_deliveries("lead"))
                .await
                .unwrap()
                .len(),
            1
        );
        store
            .host(HostWrite::Resolve {
                id: "d1".into(),
                state: "in_doubt".into(),
                detail: Some("no answer".into()),
            })
            .await
            .unwrap();
        let rows = store.read(|r| r.inbox_open("lead")).await.unwrap();
        assert!(rows.iter().all(|r| r.state == "in_doubt"), "{rows:?}");
        store
            .host(HostWrite::Resolve {
                id: "d1".into(),
                state: "delivered".into(),
                detail: Some("found in the session transcript".into()),
            })
            .await
            .unwrap();
        let row = store.read(move |r| r.inbox_row(id)).await.unwrap().unwrap();
        assert_eq!(row.state, "delivered");
        assert_eq!(row.delivery_id.as_deref(), Some("d1"));
        // Confirmed identities stay remembered.
        assert_eq!(
            store
                .host(admit("lead", None, "n", Some("x:1")))
                .await
                .unwrap(),
            HostDone::Admitted(Admitted::Seen)
        );
    }
}

#[cfg(test)]
mod receipt_cap {
    use super::*;
    use crate::store::relay::RelayWrite;
    use crate::store::tests::open_temp;

    fn rid(n: usize) -> String {
        format!("discord:600/{n}")
    }

    fn admit_send(n: usize, handle: &str) -> HostWrite {
        HostWrite::AdmitSend {
            admit: Admit {
                target: "lead".into(),
                request_id: Some(rid(n)),
                digest: format!("d-{n}"),
                sender: "owner".into(),
                text: format!("message {n}"),
                urgent: true,
                owner: true,
                identity: None,
            },
            delivery: DeliveryRow {
                id: format!("b{n}"),
                target: "lead".into(),
                handle: handle.into(),
                session_id: "s".into(),
                session_file: "/f".into(),
                kind: "wake".into(),
                text: format!("[cataly:b{n}]"),
                state: "sent".into(),
                resent: false,
                created_ms: 1,
                sent_ms: 1,
                detail: None,
            },
            inbox: Vec::new(),
        }
    }

    fn count(r: &Reads, session: &str) -> rusqlite::Result<i64> {
        r.0.query_row(
            "SELECT COUNT(*) FROM receipts WHERE target = 'lead' AND session = ?1",
            [session],
            |r| r.get(0),
        )
    }

    async fn host_all(store: &crate::store::Store, writes: Vec<HostWrite>) -> Vec<HostDone> {
        let tasks: Vec<_> = writes
            .into_iter()
            .map(|w| {
                let s = store.clone();
                tokio::spawn(async move { s.host(w).await })
            })
            .collect();
        let mut done = Vec::new();
        for t in tasks {
            done.push(t.await.unwrap().unwrap());
        }
        done
    }

    /// Queues `writes` in order before awaiting any answer: the writer applies them in that order,
    /// still committing them as batches. Spawned tasks would race each other to the queue.
    async fn host_in_order(store: &crate::store::Store, writes: Vec<HostWrite>) -> Vec<HostDone> {
        let mut answers = Vec::new();
        for w in writes {
            answers.push(
                store
                    .queue(|r| crate::store::writer::Request::Host(Box::new(w), r))
                    .await
                    .unwrap(),
            );
        }
        let mut done = Vec::new();
        for a in answers {
            done.push(a.await.unwrap().unwrap());
        }
        done
    }

    async fn relay_all(store: &crate::store::Store, writes: Vec<RelayWrite>) {
        let tasks: Vec<_> = writes
            .into_iter()
            .map(|w| {
                let s = store.clone();
                tokio::spawn(async move { s.relay(w).await })
            })
            .collect();
        for t in tasks {
            t.await.unwrap().unwrap();
        }
    }

    #[test]
    fn category_proof_survives_the_cap_and_maintenance_until_settlement() -> rusqlite::Result<()> {
        let mut db = rusqlite::Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut db, std::path::Path::new("")).unwrap();
        let tx = db.transaction()?;
        tx.execute_batch(
            "INSERT INTO lanes (key,state,thread,opened_ms,revision,record)
             VALUES ('work','running','discord:thread',1,1,'{}');
             INSERT INTO positions (relay,room,position,updated_ms) VALUES ('discord','room',1,1);
             INSERT INTO handoffs (relay,room,message,seq,target,request_id,digest,state,
                                    answer,created_ms,updated_ms)
             VALUES ('discord','room','1',1,'work','discord:room:1','d','delivered','waiting',1,1);
             INSERT INTO deliveries (id,target,handle,session_id,session_file,kind,text,state,created_ms,sent_ms)
             VALUES ('batch','work','handle','session','file','wake','body','delivered',1,1);
             INSERT INTO inbox (target,sender,text,urgent,owner,state,delivery_id,created_ms,updated_ms)
             VALUES ('work','owner','body',1,1,'delivered','batch',1,1)",
        )?;
        tx.execute(
            "INSERT INTO receipts (target,request_id,digest,inbox_id,created_ms,session)
             VALUES ('work','discord:room:1',?1,1,1,'handle')",
            [prompt_digest("owner", "body")],
        )?;
        tx.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < ?1)
             INSERT INTO receipts (target,request_id,digest,created_ms,session)
             SELECT 'work','steer-' || i,'steer',2,'handle' FROM n",
            [RECEIPT_CAP],
        )?;
        trim_receipts(&tx, "work", "handle", None)?;
        let retained = || -> rusqlite::Result<bool> {
            tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM handoffs h JOIN receipts r USING (target,request_id)
                 JOIN inbox i ON (i.id,i.target,i.created_ms) = (r.inbox_id,r.target,r.created_ms)
                 JOIN deliveries d ON d.id=i.delivery_id AND d.handle=r.session
                 WHERE h.room='room' AND d.id='batch')",
                [],
                |r| r.get(0),
            )
        };
        assert!(retained()?);
        assert_eq!(
            tx.query_row("SELECT count(*) FROM receipts", [], |r| r.get::<_, i64>(0))?,
            RECEIPT_CAP
        );
        let sweep = |now| {
            maintain(&tx, now)?;
            crate::store::relay::maintain(&tx, now)
        };
        sweep(60_000)?;
        assert!(retained()?);
        let old = FINISHED_KEEP_MS + 2;
        for answer in ["waiting", "posting"] {
            tx.execute("UPDATE handoffs SET answer = ?1", [answer])?;
            sweep(old)?;
            assert!(retained()?, "{answer}");
        }
        tx.execute(
            "UPDATE handoffs SET answer = 'posted', updated_ms = ?1",
            [old],
        )?;
        sweep(old + FINISHED_KEEP_MS + 1)?;
        for table in ["handoffs", "inbox", "deliveries", "receipts"] {
            let count: i64 =
                tx.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
            assert_eq!(count, 0, "{table}");
        }
        Ok(())
    }

    /// Steering applies the same cap at reservation, without losing its current in-flight ID.
    #[tokio::test]
    async fn steering_receipts_are_capped_per_session() {
        let (store, _writer, _dir) = open_temp("steering-receipt-cap");
        store
            .lanes(crate::store::lanes::LaneWrite::Save {
                key: "lead".into(),
                state: "running".into(),
                outcome: None,
                thread: None,
                opened_ms: 1,
                closed_ms: None,
                record: "{\"doubt\":null}".into(),
                expect: None,
                note: None,
                owner: None,
            })
            .await
            .unwrap();
        let reserve = |session: &str, n: i64| HostWrite::SteerReceipt {
            target: "lead".into(),
            request_id: format!("{session}-{n}"),
            digest: "same-text".into(),
            session: session.into(),
            fence: format!("steering {session}-{n}"),
        };
        let settle = |session: &str, n: i64| HostWrite::SettleSteer {
            target: "lead".into(),
            request_id: format!("{session}-{n}"),
            session: session.into(),
            fence: format!("steering {session}-{n}"),
            refused: false,
        };
        // Filling to the cap evicts nothing. Each reservation and then its settlement are queued at
        // once, in order, so the writer commits them as batches instead of one durable write each.
        let fill = (0..RECEIPT_CAP).flat_map(|n| [reserve("h1", n), settle("h1", n)]);
        host_in_order(&store, fill.collect()).await;
        assert_eq!(store.read(|r| count(r, "h1")).await.unwrap(), RECEIPT_CAP);
        for (session, from, to) in [("h1", RECEIPT_CAP, RECEIPT_CAP + 2), ("h2", 0, 1)] {
            for n in from..to {
                store.host(reserve(session, n)).await.unwrap();
                if n >= RECEIPT_CAP {
                    assert_eq!(
                        store.read(move |r| count(r, session)).await.unwrap(),
                        RECEIPT_CAP
                    );
                }
                store.host(settle(session, n)).await.unwrap();
            }
        }
        assert_eq!(store.read(|r| count(r, "h1")).await.unwrap(), RECEIPT_CAP);
        assert_eq!(store.read(|r| count(r, "h2")).await.unwrap(), 1);
        for (id, kept) in [
            ("h1-0", false),
            ("h1-1", false),
            ("h1-2", true),
            ("h1-513", true),
            ("h2-0", true),
        ] {
            assert_eq!(
                store
                    .read(move |r| r.receipt("lead", id))
                    .await
                    .unwrap()
                    .is_some(),
                kept,
                "{id}"
            );
        }
    }

    /// Decision 20: 2,000 owner messages to one room within a week all go in (the old shared cap
    /// refused the 513th and held the room). The session keeps its newest 512 receipts, so a repeat
    /// of a recent one is still caught; an in-doubt one and one whose hand-off the relay has not
    /// settled survive every eviction; another session's receipts do not push them out.
    #[tokio::test]
    async fn settled_receipts_are_evicted_oldest_first_per_session() {
        let (store, _writer, _dir) = open_temp("host-receipt-cap");
        let (in_doubt, unsettled) = (3, 5);
        let room = |n: usize| ("discord".to_string(), "600".to_string(), n.to_string());
        // Messages go in 20 rounds of 100, each step of a round queued at once so the writer
        // commits it as one batch: hand-off, admission and write, outcome, relay settlement.
        for round in 0..20 {
            let ns: Vec<usize> = (round * 100..round * 100 + 100).collect();
            let handed = ns.iter().map(|&n| {
                let (relay, room, message) = room(n);
                RelayWrite::Handed {
                    relay,
                    room,
                    message,
                    seq: i64::try_from(n).unwrap(),
                    target: "lead".into(),
                    request_id: rid(n),
                    digest: format!("d-{n}"),
                    words: None,
                }
            });
            relay_all(&store, handed.collect()).await;
            for (n, done) in ns
                .iter()
                .zip(host_all(&store, ns.iter().map(|&n| admit_send(n, "h1")).collect()).await)
            {
                assert!(
                    matches!(done, HostDone::Admitted(Admitted::Stored(_))),
                    "message {n}: {done:?}"
                );
            }
            let resolved = ns.iter().map(|&n| HostWrite::Resolve {
                id: format!("b{n}"),
                state: if n == in_doubt {
                    "in_doubt"
                } else {
                    "delivered"
                }
                .into(),
                detail: None,
            });
            host_all(&store, resolved.collect()).await;
            let settled = ns.iter().filter(|&&n| n != unsettled).map(|&n| {
                let (relay, room, message) = room(n);
                let state = if n == in_doubt {
                    "in_doubt"
                } else {
                    "delivered"
                };
                RelayWrite::Finish {
                    relay,
                    room,
                    message,
                    state: Some(state.into()),
                }
            });
            relay_all(&store, settled.collect()).await;
        }
        assert_eq!(store.read(|r| count(r, "h1")).await.unwrap(), RECEIPT_CAP);
        // A repeat of a recent message is caught and sends nothing.
        for n in [1999, 1500] {
            let again = store.host(admit_send(n, "h1")).await.unwrap();
            assert!(
                matches!(again, HostDone::Admitted(Admitted::Earlier(Some(_)))),
                "{n}: {again:?}"
            );
        }
        // The in-doubt one still reads in doubt: a repeat of it is never resent.
        let again = store.host(admit_send(in_doubt, "h1")).await.unwrap();
        let HostDone::Admitted(Admitted::Earlier(Some(id))) = again else {
            panic!("{again:?}")
        };
        let row = store.read(move |r| r.inbox_row(id)).await.unwrap().unwrap();
        assert_eq!(row.state, "in_doubt");
        // The relay may still read the unsettled hand-off's receipt again.
        let found = store
            .read(move |r| r.receipt("lead", &rid(unsettled)))
            .await
            .unwrap();
        assert!(found.is_some());
        // The oldest settled receipts went first: the round before the kept ones is cut in part.
        for (n, kept) in [(0, false), (1399, false), (1500, true), (1899, true)] {
            let found = store
                .read(move |r| r.receipt("lead", &rid(n)))
                .await
                .unwrap();
            assert_eq!(found.is_some(), kept, "{n}");
        }
        // A message into the next session counts there.
        store.host(admit_send(2000, "h2")).await.unwrap();
        assert_eq!(store.read(|r| count(r, "h1")).await.unwrap(), RECEIPT_CAP);
        assert_eq!(store.read(|r| count(r, "h2")).await.unwrap(), 1);
    }
}
