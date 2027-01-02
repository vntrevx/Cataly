//! Confirmed relay receipts: routing and follow-up proof outlive the original post bodies.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{
    Reads,
    coord::{self, CoordWrite, TIMER},
};
use crate::relay::pipeline::OCCURRENCE_PROGRESS;

/// Stop marks outlive the maximum registration window and expire with relay receipts.
pub(crate) const END: &str = "promise-end";

/// The receipt anchoring an answer, in the room where it actually went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PostedPart {
    pub(crate) id: i64,
    pub(crate) relay: String,
    pub(crate) room: String,
    pub(crate) message: String,
    pub(crate) source: String,
    pub(crate) turn: i64,
    pub(crate) destination: String,
    pub(crate) at_ms: i64,
}

/// A key can be reopened. A follow-up belongs to the run seen at binding, not its replacement.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WorkRun {
    pub(crate) opened_ms: i64,
    pub(crate) run_id: Option<String>,
}

/// A queued notice that new promises are watched, to post where the promising answer went. Its ID
/// is the answer's anchor receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PromiseNotice {
    pub(crate) id: i64,
    pub(crate) destination: String,
    pub(crate) text: String,
}

/// A receipt for the first part doesn't prove delivery of the entire turn.
const CONFIRMED: &str = "NOT EXISTS (SELECT 1 FROM outbox_parts o WHERE o.relay = p.relay \
    AND o.room = p.room AND o.source = p.source AND o.turn = p.turn \
    AND (o.state <> 'confirmed' OR o.uncertain <> 0 OR o.destination IS NULL))";

/// A different turn for the same owner message in the promised destination.
const LATER_TURN: &str = "p.relay = ?1 AND p.destination = ?2 AND p.id > ?3 \
    AND (?4 IS NULL OR p.at_ms >= ?4) AND p.room = ?5 AND p.message = ?8 \
    AND NOT (p.source = ?6 AND p.turn = ?7)";

fn progress(suffix: &str) -> bool {
    suffix.starts_with(super::relay::PROGRESS_SUFFIX) || suffix.starts_with(OCCURRENCE_PROGRESS)
}

/// The request must still be answerable by the lead. Exclude progress and local restart receipts.
/// Restrict the outbox source range to this message and its follow-up keys.
fn latest(
    conn: &Connection,
    relay: &str,
    room: &str,
    message: &str,
) -> rusqlite::Result<Option<PostedPart>> {
    conn.prepare_cached(&format!(
        "SELECT p.id, p.relay, p.room, p.message, p.source, p.turn, p.destination, p.at_ms \
         FROM posted_parts p JOIN handoffs h ON h.relay = p.relay AND h.room = p.room AND h.message = p.message \
         WHERE p.relay = ?1 AND p.room = ?2 AND p.message = ?3 AND p.source BETWEEN ?3 AND ?3 || '~~' \
         AND p.source NOT BETWEEN ?3 || ?5 AND ?3 || ?5 || '~' AND p.source <> ?3 || ?6 \
         AND p.source NOT BETWEEN ?3 || ?7 AND ?3 || ?7 || '~~' \
         AND h.target = ?4 AND h.state IN ('handed', 'delivered', 'in_doubt') AND h.answer = 'posted' \
         AND {CONFIRMED} ORDER BY p.id DESC LIMIT 1"
    ))?
    .query_row(
        params![
            relay,
            room,
            message,
            crate::host::inbox::LEAD,
            super::relay::PROGRESS_SUFFIX,
            super::relay::RESTART_RESULT_SUFFIX,
            OCCURRENCE_PROGRESS,
        ],
        receipt,
    )
    .optional()
}

fn receipt(r: &rusqlite::Row<'_>) -> rusqlite::Result<PostedPart> {
    Ok(PostedPart {
        id: r.get(0)?,
        relay: r.get(1)?,
        room: r.get(2)?,
        message: r.get(3)?,
        source: r.get(4)?,
        turn: r.get(5)?,
        destination: r.get(6)?,
        at_ms: r.get(7)?,
    })
}

/// The shared v20 trigger queues automatic classification for old writers. A confirmation
/// from this writer is explicit-only, even after a downgrade.
pub(super) fn confirm_explicit(
    tx: &Transaction<'_>,
    relay: &str,
    room: &str,
    source: &str,
    idx: i64,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE posted_parts SET pending = 0 WHERE relay = ?1 AND room = ?2 \
         AND source = ?3 AND idx = ?4 AND pending = 1",
    )?
    .execute(params![relay, room, source, idx])?;
    Ok(())
}

/// `promised` survives the watch and its notice. Recheck the answer here because a later
/// receipt or a reset can race the preparation of the watch.
pub(super) fn register(
    tx: &Transaction<'_>,
    anchor: &PostedPart,
    watch: &CoordWrite,
    notice: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    if latest(tx, &anchor.relay, &anchor.room, &anchor.message)?.as_ref() != Some(anchor)
        || tx.execute(
            "UPDATE posted_parts SET promised = 1 WHERE id = ?1 AND promised = 0",
            [anchor.id],
        )? == 0
    {
        return Ok(false);
    }
    settle(tx, anchor)?;
    coord::write(tx, watch, now)?;
    queue_notice(tx, anchor, notice, now)?;
    Ok(true)
}

// An old writer might have confirmed the first parts before this writer finished the turn.
fn settle(tx: &Transaction<'_>, anchor: &PostedPart) -> rusqlite::Result<bool> {
    Ok(tx.execute(
        "UPDATE posted_parts SET pending = 0 WHERE pending = 1 AND relay = ?1 AND room = ?2 \
         AND source = ?3 AND turn = ?4 AND destination = ?5 AND id <= ?6",
        params![
            anchor.relay,
            anchor.room,
            anchor.source,
            anchor.turn,
            anchor.destination,
            anchor.id
        ],
    )? != 0)
}

/// The legacy queue entry is the claim. Reset, another registration or a failed transaction
/// must not leave a partial set of watches, or resurrect a previously delivered notice.
pub(super) fn import(
    tx: &Transaction<'_>,
    anchor: &PostedPart,
    changes: &[CoordWrite],
    promised: bool,
    notice: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    if !settle(tx, anchor)? {
        return Ok(());
    }
    if promised {
        tx.execute(
            "UPDATE posted_parts SET promised = 1 WHERE id = ?1",
            [anchor.id],
        )?;
    }
    for change in changes {
        coord::write(tx, change, now)?;
    }
    if let Some(text) = notice {
        queue_notice(tx, anchor, text, now)?;
    }
    Ok(())
}

fn queue_notice(
    tx: &Transaction<'_>,
    anchor: &PostedPart,
    notice: &str,
    now: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO promise_notices (id, relay, destination, text, at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![anchor.id, anchor.relay, anchor.destination, notice, now],
    )?;
    Ok(())
}

/// Deleting the notice is the claim: whoever deletes it sends it, before the network call.
pub(super) fn take_notice(tx: &Transaction<'_>, relay: &str, id: i64) -> rusqlite::Result<bool> {
    Ok(tx.execute(
        "DELETE FROM promise_notices WHERE relay = ?1 AND id = ?2",
        params![relay, id],
    )? == 1)
}

pub(crate) struct LegacyAnswers {
    pub(crate) answers: Vec<(PostedPart, String)>,
    pub(crate) posting: bool,
}

impl Reads {
    /// Only pre-upgrade receipts are pending. Group by the place the words actually went;
    /// the newest part may have been confirmed by this version after an interrupted send.
    pub(crate) fn legacy_answers(&self) -> rusqlite::Result<LegacyAnswers> {
        let mut pending = self.0.prepare(&format!(
            "SELECT p.id, p.relay, p.room, p.message, p.source, p.turn, p.destination, p.at_ms, \
             EXISTS (SELECT 1 FROM outbox_parts o WHERE o.relay = p.relay AND o.room = p.room \
                AND o.source = p.source AND o.turn = p.turn AND o.state = 'pending'), \
             p.promised = 0 AND {CONFIRMED} AND EXISTS (SELECT 1 FROM handoffs h WHERE h.relay = p.relay \
                AND h.room = p.room AND h.message = p.message AND h.target = ?1 \
                AND h.state IN ('handed','delivered','in_doubt')) \
             FROM posted_parts p WHERE p.id IN (SELECT (SELECT MAX(g.id) FROM posted_parts g \
                WHERE g.relay = b.relay AND g.room = b.room AND g.source = b.source \
                AND g.turn = b.turn AND g.destination = b.destination) \
                FROM posted_parts b WHERE b.pending = 1) ORDER BY p.id"
        ))?;
        let mut rows = pending.query([crate::host::inbox::LEAD])?;
        let mut answers = Vec::new();
        let mut posting = false;
        while let Some(row) = rows.next()? {
            if row.get::<_, bool>(8)? {
                posting = true;
                continue;
            }
            let a = receipt(row)?;
            let suffix = a.source.strip_prefix(&a.message).unwrap_or_default();
            let mut text = String::new();
            if row.get::<_, bool>(9)?
                && !progress(suffix)
                && suffix != super::relay::RESTART_RESULT_SUFFIX
            {
                let mut parts = self.0.prepare(
                    "SELECT idx, text, newline_after FROM outbox_parts WHERE relay = ?1 AND room = ?2 \
                     AND source = ?3 AND turn = ?4 AND destination = ?5 AND files IS NULL ORDER BY idx"
                )?;
                let mut parts =
                    parts.query(params![a.relay, a.room, a.source, a.turn, a.destination])?;
                let mut previous = None;
                while let Some(part) = parts.next()? {
                    let index: i64 = part.get(0)?;
                    if let Some((next, newline)) = previous {
                        text.push(if newline || index != next { '\n' } else { ' ' });
                    }
                    text.push_str(part.get_ref(1)?.as_str()?.trim());
                    previous = Some((index.saturating_add(1), part.get::<_, bool>(2)?));
                }
            }
            answers.push((a, text));
        }
        Ok(LegacyAnswers { answers, posting })
    }

    /// Prefer an exact named work key. Otherwise use the old thread/origin link only
    /// when it identifies a single run; never guess between multiple lanes.
    pub(crate) fn legacy_lane(
        &self,
        a: &PostedPart,
        named: impl Fn(&str) -> bool,
    ) -> rusqlite::Result<Option<String>> {
        let mut stmt = self.0.prepare(
            "SELECT key, COALESCE(thread = ?1 || ':' || ?2 OR json_extract(record, '$.origin') = \
             ?1 || ':' || ?3 || '/' || ?4, 0) FROM lanes \
             WHERE (state <> 'closed' OR closed_ms >= ?5) AND json_valid(record) \
             ORDER BY length(key) DESC, key",
        )?;
        let mut rows = stmt.query(params![a.relay, a.destination, a.room, a.message, a.at_ms])?;
        let mut linked = None;
        let mut multiple = false;
        while let Some(row) = rows.next()? {
            let key = row.get_ref(0)?.as_str()?;
            if named(key) {
                return Ok(Some(key.to_owned()));
            }
            if row.get::<_, bool>(1)? {
                multiple |= linked.is_some();
                linked = Some(key.to_owned());
            }
        }
        Ok(if multiple { None } else { linked })
    }

    /// The receipt high-water mark, including IDs removed by maintenance or relay reset.
    pub(crate) fn last_post_id(&self) -> rusqlite::Result<i64> {
        self.0.query_row(
            "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'posted_parts'), 0)",
            [],
            |r| r.get(0),
        )
    }

    pub(crate) fn post_exists(&self, id: i64) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM posted_parts WHERE id = ?1)",
            [id],
            |r| r.get(0),
        )
    }

    pub(crate) fn promise_anchor(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<Option<PostedPart>> {
        latest(&self.0, relay, room, message)
    }

    /// A lane may have finished between the answer and registration.
    pub(crate) fn promise_run(&self, key: &str, since: i64) -> rusqlite::Result<Option<WorkRun>> {
        self.0
            .prepare_cached(
                "SELECT opened_ms, json_extract(record, '$.run_id') FROM lanes \
             WHERE key = ?1 AND (state <> 'closed' OR closed_ms >= ?2) AND json_valid(record)",
            )?
            .query_row(params![key, since], |r| {
                Ok(WorkRun {
                    opened_ms: r.get(0)?,
                    run_id: r.get(1)?,
                })
            })
            .optional()
    }

    /// Queued promise notices of one relay, oldest first.
    pub(crate) fn promise_notices(
        &self,
        relay: &str,
        limit: u32,
    ) -> rusqlite::Result<Vec<PromiseNotice>> {
        self.0
            .prepare_cached(
                "SELECT id, destination, text FROM promise_notices WHERE relay = ?1 \
                 ORDER BY id LIMIT ?2",
            )?
            .query_map(params![relay, limit], |r| {
                Ok(PromiseNotice {
                    id: r.get(0)?,
                    destination: r.get(1)?,
                    text: r.get(2)?,
                })
            })?
            .collect()
    }

    /// One-offs require a reply to this request. Progress, replies to other occurrences
    /// and answers registering their own follow-ups don't count. For work the entire
    /// reply must follow the trigger, not just its last part.
    pub(crate) fn followed_answer(
        &self,
        anchor: &PostedPart,
        since_ms: Option<i64>,
    ) -> rusqlite::Result<bool> {
        let mut stmt = self.0.prepare_cached(&format!(
            "SELECT p.source FROM posted_parts p WHERE {LATER_TURN} AND {CONFIRMED} \
             AND NOT EXISTS (SELECT 1 FROM posted_parts g \
             WHERE g.relay = p.relay AND g.room = p.room AND g.source = p.source AND g.turn = p.turn \
             AND (g.promised = 1 OR g.at_ms < ?4))"
        ))?;
        let mut rows = stmt.query(params![
            anchor.relay,
            anchor.destination,
            anchor.id,
            since_ms,
            anchor.room,
            anchor.source,
            anchor.turn,
            anchor.message
        ])?;
        while let Some(row) = rows.next()? {
            let source = row.get_ref(0)?.as_str()?;
            let suffix = source.strip_prefix(&anchor.message).unwrap_or(source);
            if !crate::relay::pipeline::promise_outbox(suffix)
                && !progress(suffix)
                && suffix != super::relay::RESTART_RESULT_SUFFIX
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Newest fully confirmed follow-up to this request in the repeat's room.
    pub(crate) fn followed_post(
        &self,
        anchor: &PostedPart,
        after: i64,
        since_ms: Option<i64>,
    ) -> rusqlite::Result<Option<(i64, i64)>> {
        self.0
            .prepare_cached(&format!(
                "SELECT id, at_ms FROM posted_parts p WHERE {LATER_TURN} AND {CONFIRMED} ORDER BY id DESC LIMIT 1"
            ))?
            .query_row(
                params![
                    anchor.relay,
                    anchor.destination,
                    after.max(anchor.id),
                    since_ms,
                    anchor.room,
                    anchor.source,
                    anchor.turn,
                    anchor.message,
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
    }

    pub(crate) fn timer_follow_up(
        &self,
        relay: &str,
        room: &str,
        message: &str,
        after: i64,
    ) -> rusqlite::Result<bool> {
        timer_post(&self.0, relay, room, message, after).map(|post| post.is_some())
    }
}

fn timer_post(
    conn: &Connection,
    relay: &str,
    room: &str,
    message: &str,
    after: i64,
) -> rusqlite::Result<Option<i64>> {
    // An original part from before the migration can locate the room but is not proof.
    conn.prepare_cached(&format!(
        "WITH promised AS (SELECT id, source, turn, destination FROM posted_parts \
             WHERE relay = ?1 AND room = ?2 AND message = ?3 AND promised = 1 \
             ORDER BY id DESC LIMIT 1), \
         target AS (SELECT COALESCE( \
             (SELECT destination FROM promised), \
             (SELECT destination FROM ( \
                 SELECT idx, destination, 0 AS legacy FROM posted_parts \
                 WHERE relay = ?1 AND room = ?2 AND source = ?3 AND turn = 0 \
                 UNION ALL SELECT idx, destination, 1 FROM outbox_parts WHERE relay = ?1 \
                 AND room = ?2 AND source = ?3 AND turn = 0 AND state = 'confirmed' \
                 AND destination IS NOT NULL) ORDER BY idx DESC, legacy LIMIT 1), \
             CASE WHEN NOT EXISTS (SELECT 1 FROM outbox_parts WHERE relay = ?1 AND room = ?2 \
                 AND source = ?3 AND turn = 0 AND state = 'pending') THEN ?2 END) AS destination) \
         SELECT id FROM posted_parts p WHERE relay = ?1 AND {CONFIRMED} \
         AND id > MAX(?4, COALESCE((SELECT id FROM promised), 0)) \
         AND destination = (SELECT destination FROM target) \
         AND NOT (room = ?2 AND source = COALESCE((SELECT source FROM promised), ?3) \
                  AND turn = COALESCE((SELECT turn FROM promised), 0)) ORDER BY id DESC LIMIT 1"
    ))?
    .query_row(params![relay, room, message, after], |r| r.get(0))
    .optional()
}

/// Keep at least relay retention. A live timer, including one on a long-lived cron, needs the
/// last original part's destination and only the latest proof of a follow-up in that room.
pub(super) fn maintain(tx: &Transaction<'_>, old: i64) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached(
        "SELECT CASE WHEN json_valid(doc) THEN CASE WHEN json_type(doc, '$.message') = 'text' \
         THEN json_extract(doc, '$.message') END END FROM coord WHERE kind = ?1",
    )?;
    let timers = stmt.query_map([TIMER], |r| r.get::<_, Option<String>>(0))?;
    let mut keep = Vec::new();
    for timer in timers {
        let Some(reference) = timer? else { continue };
        let Some((relay, place)) = reference.split_once(':') else {
            continue;
        };
        let Some((room, message)) = place.rsplit_once('/') else {
            continue;
        };
        keep.extend(
            tx.prepare_cached(
                "SELECT id FROM posted_parts WHERE relay = ?1 AND room = ?2 AND source = ?3 \
                 AND turn = 0 ORDER BY idx DESC LIMIT 1",
            )?
            .query_row(params![relay, room, message], |r| r.get::<_, i64>(0))
            .optional()?,
        );
        keep.extend(
            tx.prepare_cached(
                "SELECT id FROM posted_parts WHERE relay = ?1 AND room = ?2 AND message = ?3 \
                 AND promised = 1 ORDER BY id DESC LIMIT 1",
            )?
            .query_row(params![relay, room, message], |r| r.get::<_, i64>(0))
            .optional()?,
        );
        keep.extend(timer_post(tx, relay, room, message, 0)?);
    }
    tx.execute(
        "DELETE FROM posted_parts WHERE at_ms < ?1 AND id NOT IN (SELECT value FROM json_each(?2))",
        params![old, serde_json::json!(keep).to_string()],
    )?;
    tx.execute("DELETE FROM promise_notices WHERE at_ms < ?1", [old])?;
    tx.execute(
        "DELETE FROM coord WHERE kind = ?1 AND at_ms < ?2",
        params![END, old],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::store::coord::PROMISE;
    use crate::store::relay::{self, KEEP_MS, RelayWrite};
    use crate::store::schema;

    type Part<'a> = (&'a str, &'a str, &'a str, i64);

    fn db() -> Reads {
        let mut conn = Connection::open_in_memory().unwrap();
        schema::migrate(&mut conn, Path::new("")).unwrap();
        Reads(conn)
    }

    fn queued(db: &Reads, part: Part<'_>, dest: Option<&str>, turn: i64, caption: bool) {
        let (relay, room, source, idx) = part;
        db.0.execute(
            "INSERT INTO outbox_parts (relay, room, source, idx, text, nonce, state, created_ms, \
             updated_ms, destination, turn, files) VALUES (?1, ?2, ?3, ?4, 'words', 'nonce', \
             'pending', 1, 1, ?5, ?6, ?7)",
            params![
                relay,
                room,
                source,
                idx,
                dest,
                turn,
                caption.then_some("[]")
            ],
        )
        .unwrap();
    }

    fn change(db: &mut Reads, change: &RelayWrite, at: i64) {
        let tx = db.0.transaction().unwrap();
        relay::write(&tx, change, at).unwrap();
        tx.commit().unwrap();
    }

    fn confirm(db: &mut Reads, part: Part<'_>, at: i64) -> i64 {
        let (relay, room, source, idx) = part;
        change(
            db,
            &RelayWrite::PartDone {
                relay: relay.into(),
                room: room.into(),
                source: source.into(),
                idx,
                remote: "remote".into(),
                linked: false,
            },
            at,
        );
        db.last_post_id().unwrap()
    }

    fn handoff(db: &mut Reads, message: &str) {
        change(
            db,
            &RelayWrite::Handed {
                relay: "discord".into(),
                room: "request".into(),
                message: message.into(),
                seq: message.parse().unwrap(),
                target: crate::host::inbox::LEAD.into(),
                request_id: format!("discord:request:{message}"),
                digest: "digest".into(),
                words: None,
            },
            1,
        );
    }

    fn anchor(db: &Reads, message: &str) -> Option<PostedPart> {
        db.promise_anchor("discord", "request", message).unwrap()
    }

    #[test]
    fn receipt_order_follows_confirmation_not_the_clock() {
        let mut db = db();
        handoff(&mut db, "42");
        let first = ("discord", "request", "42", 0);
        let next = ("discord", "request", "42~later", 0);
        queued(&db, first, Some("thread"), 0, false);
        queued(&db, next, Some("elsewhere"), 2, false);
        let early = confirm(&mut db, first, 30);
        let late = confirm(&mut db, next, 20);
        assert!(late > early);
        assert_eq!(confirm(&mut db, next, 40), late);
        assert_eq!(
            anchor(&db, "42").unwrap(),
            PostedPart {
                id: late,
                relay: "discord".into(),
                room: "request".into(),
                message: "42".into(),
                source: "42~later".into(),
                turn: 2,
                destination: "elsewhere".into(),
                at_ms: 20,
            }
        );
    }

    #[test]
    fn promises_and_timers_only_count_confirmed_follow_ups_in_the_actual_room() {
        let mut db = db();
        let original = ("discord", "request", "42", 0);
        let sibling = ("discord", "request", "42", 1);
        let next_turn = ("discord", "request", "42", 2);
        handoff(&mut db, "42");
        queued(&db, original, Some("thread"), 0, false);
        let mark = confirm(&mut db, original, 10);
        let anchor = anchor(&db, "42").unwrap();
        queued(&db, sibling, Some("thread"), 0, false);
        confirm(&mut db, sibling, 11);
        let wrong_room = ("discord", "request", "42~wrong", 0);
        queued(&db, wrong_room, Some("request"), 0, false);
        confirm(&mut db, wrong_room, 12);
        let wrong_relay = ("slack", "request", "42~wrong", 0);
        queued(&db, wrong_relay, Some("thread"), 0, false);
        confirm(&mut db, wrong_relay, 13);
        queued(&db, next_turn, Some("thread"), 1, false);

        assert_eq!(db.followed_post(&anchor, mark, None).unwrap(), None);
        assert!(!db.timer_follow_up("discord", "request", "42", 0).unwrap());
        // The wall clock moved back. A later receipt still keeps a timed promise.
        let follow = confirm(&mut db, next_turn, 9);
        assert_eq!(
            db.followed_post(&anchor, mark, None).unwrap(),
            Some((follow, 9))
        );
        assert_eq!(db.followed_post(&anchor, mark, Some(10)).unwrap(), None);
        assert!(
            !db.timer_follow_up("discord", "request", "42", follow)
                .unwrap()
        );
        assert!(
            db.timer_follow_up("discord", "request", "42", mark)
                .unwrap()
        );

        // Other requests in this thread count for a timer, but not for this repeat.
        for other in [
            ("discord", "request", "43", 0),
            ("discord", "other", "42~update", 0),
        ] {
            queued(&db, other, Some("thread"), 0, false);
            assert!(confirm(&mut db, other, 14) > follow);
            assert_eq!(db.followed_post(&anchor, follow, None).unwrap(), None);
        }
        assert!(
            db.timer_follow_up("discord", "request", "42", follow)
                .unwrap()
        );
    }

    #[test]
    fn a_local_control_receipt_is_not_a_lead_follow_up() {
        let mut db = db();
        let control = ("discord", "room", "43", 0);
        let original = answer(&mut db, "42", 10);
        change(
            &mut db,
            &RelayWrite::Handed {
                relay: "discord".into(),
                room: "room".into(),
                message: "43".into(),
                seq: 2,
                target: relay::SUPERKIT_TARGET.into(),
                request_id: "control".into(),
                digest: "digest".into(),
                words: None,
            },
            11,
        );
        queued(&db, control, Some("thread"), 0, false);
        assert_eq!(confirm(&mut db, control, 12), original.id);
        assert_eq!(
            db.followed_post(&original, original.id, None).unwrap(),
            None
        );
        assert!(
            db.promise_anchor("discord", "room", "43")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn timer_waits_for_the_original_destination_instead_of_using_the_parent() {
        let mut db = db();
        let initial = ("discord", "parent", "42", 0);
        let unrelated = ("discord", "parent", "43", 0);
        queued(&db, initial, Some("thread"), 0, false);
        queued(&db, unrelated, Some("parent"), 0, false);
        confirm(&mut db, unrelated, 10);
        assert!(!db.timer_follow_up("discord", "parent", "42", 0).unwrap());

        confirm(&mut db, initial, 11);
        let follow = ("discord", "thread", "44", 0);
        queued(&db, follow, Some("thread"), 0, false);
        confirm(&mut db, follow, 12);
        assert!(db.timer_follow_up("discord", "parent", "42", 0).unwrap());
    }

    #[test]
    fn a_thread_workers_receipt_is_not_a_lead_answer() {
        let mut db = db();
        handoff(&mut db, "42");
        db.0.execute("UPDATE handoffs SET target = 'worker'", [])
            .unwrap();
        let part = ("discord", "request", "42", 0);
        queued(&db, part, Some("thread"), 0, false);
        confirm(&mut db, part, 10);
        assert!(anchor(&db, "42").is_none());
    }

    #[test]
    fn pending_and_uncertain_siblings_block_the_entire_answer() {
        let mut db = db();
        handoff(&mut db, "42");
        let first = ("discord", "request", "42", 0);
        let last = ("discord", "request", "42", 1);
        queued(&db, first, Some("thread"), 0, false);
        queued(&db, last, Some("parent"), 0, true);
        confirm(&mut db, first, 10);
        assert!(anchor(&db, "42").is_none());
        let id = confirm(&mut db, last, 10);
        let posted = anchor(&db, "42").unwrap();
        assert_eq!(posted.id, id);
        assert_eq!(posted.destination, "parent");
        db.0.execute(
            "UPDATE outbox_parts SET state='dropped', uncertain=1 WHERE idx=0",
            [],
        )
        .unwrap();
        assert!(anchor(&db, "42").is_none());
        assert!(!save(&mut db, &posted, "stale").unwrap());
    }

    #[test]
    fn reset_forgets_receipts_but_never_reuses_the_cutoff() {
        let mut db = db();
        let part = ("discord", "room", "42", 0);
        queued(&db, part, Some("room"), 0, false);
        let before = confirm(&mut db, part, 10);
        change(
            &mut db,
            &RelayWrite::Reset {
                relay: "discord".into(),
            },
            20,
        );
        assert_eq!(db.last_post_id().unwrap(), before);
        assert!(!db.post_exists(before).unwrap());
        queued(&db, part, Some("room"), 0, false);
        assert!(confirm(&mut db, part, 30) > before);
    }

    #[test]
    fn old_timer_evidence_outlives_its_outbox_but_not_the_timer() {
        let mut db = db();
        let initial = ("discord", "request", "42", 0);
        let older = ("discord", "other_request", "43", 0);
        let latest = ("discord", "other_request", "44", 0);
        queued(&db, initial, Some("thread"), 0, false);
        let cutoff = confirm(&mut db, initial, 10);
        queued(&db, older, Some("thread"), 0, false);
        let expendable = confirm(&mut db, older, 11);
        queued(&db, latest, Some("thread"), 0, false);
        let kept = confirm(&mut db, latest, 12);
        db.0.execute(
            "INSERT INTO coord (kind, id, doc, version, at_ms) VALUES (?1, 'timer', ?2, 1, 1)",
            params![TIMER, r#"{"message":"discord:request/42"}"#],
        )
        .unwrap();
        let clean = |db: &mut Reads| {
            let tx = db.0.transaction().unwrap();
            relay::maintain(&tx, KEEP_MS + 20).unwrap();
            tx.commit().unwrap();
        };

        clean(&mut db);
        assert!(!db.post_exists(expendable).unwrap());
        assert!(
            db.timer_follow_up("discord", "request", "42", cutoff)
                .unwrap()
        );
        assert!(db.post_exists(kept).unwrap());
        db.0.execute("DELETE FROM coord WHERE kind = ?1", [TIMER])
            .unwrap();
        clean(&mut db);
        assert!(
            !db.timer_follow_up("discord", "request", "42", cutoff)
                .unwrap()
        );
        assert!(!db.post_exists(kept).unwrap());
        assert_eq!(db.last_post_id().unwrap(), kept);
    }

    fn save(db: &mut Reads, anchor: &PostedPart, body: &str) -> rusqlite::Result<bool> {
        let tx = db.0.transaction().unwrap();
        let change = RelayWrite::SetPromise {
            anchor: anchor.clone(),
            watch: CoordWrite::Put {
                kind: PROMISE.into(),
                id: "watch".into(),
                doc: body.into(),
                expect: None,
            },
            notice: "noted".into(),
        };
        let done = relay::write(&tx, &change, 20)?;
        tx.commit().unwrap();
        Ok(done == relay::RelayDone::PromiseSet(true))
    }

    fn answer(db: &mut Reads, message: &str, at: i64) -> PostedPart {
        handoff(db, message);
        let part = ("discord", "request", message, 0);
        queued(db, part, Some("thread"), 0, false);
        confirm(db, part, at);
        anchor(db, message).unwrap()
    }

    #[test]
    fn only_the_current_receipt_can_register_a_watch_and_one_notice() {
        let mut db = db();
        let first = answer(&mut db, "42", 10);
        let next = ("discord", "request", "42~later", 0);
        queued(&db, next, Some("elsewhere"), 0, false);
        confirm(&mut db, next, 11);
        let latest = anchor(&db, "42").unwrap();
        assert!(!save(&mut db, &first, "1").unwrap());
        assert!(save(&mut db, &latest, "2").unwrap());
        assert!(!save(&mut db, &latest, "3").unwrap());
        assert_eq!(db.coord(PROMISE, "watch").unwrap().unwrap().body, "2");
        assert_eq!(
            db.promise_notices("discord", 10).unwrap(),
            [PromiseNotice {
                id: latest.id,
                destination: "elsewhere".into(),
                text: "noted".into(),
            }]
        );
        let reset = answer(&mut db, "43", 12);
        change(
            &mut db,
            &RelayWrite::Reset {
                relay: "discord".into(),
            },
            13,
        );
        assert!(!save(&mut db, &reset, "4").unwrap());
        assert_eq!(db.promise_notices("discord", 10).unwrap(), []);
    }

    #[test]
    fn a_failed_notice_rolls_back_registration_and_leaves_the_receipt_usable() {
        let mut db = db();
        let anchor = answer(&mut db, "42", 10);
        db.0.execute_batch(
            "CREATE TEMP TRIGGER refuse BEFORE INSERT ON promise_notices \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
        assert!(save(&mut db, &anchor, "1").is_err());
        assert!(db.coord(PROMISE, "watch").unwrap().is_none());
        assert_eq!(db.promise_notices("discord", 10).unwrap(), []);
        db.0.execute_batch("DROP TRIGGER refuse").unwrap();
        assert!(save(&mut db, &anchor, "2").unwrap());
    }

    #[test]
    fn a_notice_is_claimed_once_by_its_own_relay_and_expires() {
        let mut db = db();
        let anchor = answer(&mut db, "42", 10);
        assert!(save(&mut db, &anchor, "1").unwrap());
        let take = |db: &mut Reads, account: &str| {
            let tx = db.0.transaction().unwrap();
            let done = relay::write(
                &tx,
                &RelayWrite::TakePromiseNotice {
                    relay: account.into(),
                    id: anchor.id,
                },
                30,
            )
            .unwrap();
            tx.commit().unwrap();
            done
        };
        assert_eq!(
            take(&mut db, "slack"),
            relay::RelayDone::PromiseNoticeTaken(false)
        );
        assert_eq!(
            take(&mut db, "discord"),
            relay::RelayDone::PromiseNoticeTaken(true)
        );
        assert_eq!(
            take(&mut db, "discord"),
            relay::RelayDone::PromiseNoticeTaken(false)
        );
        assert_eq!(db.promise_notices("discord", 10).unwrap().len(), 0);

        assert!(!save(&mut db, &anchor, "again").unwrap());
        let old = answer(&mut db, "43", 11);
        assert!(save(&mut db, &old, "2").unwrap());
        let tx = db.0.transaction().unwrap();
        relay::maintain(&tx, 20 + KEEP_MS - 1).unwrap();
        tx.commit().unwrap();
        assert_eq!(db.promise_notices("discord", 10).unwrap().len(), 1);
        let tx = db.0.transaction().unwrap();
        relay::maintain(&tx, 20 + KEEP_MS + 1).unwrap();
        tx.commit().unwrap();
        assert_eq!(db.promise_notices("discord", 10).unwrap().len(), 0);
    }
}
