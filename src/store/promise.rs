//! Confirmed relay posts: order and routing outlast the outbox text used to inspect them.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{Reads, coord::TIMER};

/// One actually posted outbox part, with text available only while it is pending inspection.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) text: Option<String>,
}

pub(super) fn mark_read(tx: &Transaction<'_>, id: i64) -> rusqlite::Result<()> {
    tx.execute("UPDATE posted_parts SET pending = 0 WHERE id = ?1", [id])?;
    Ok(())
}

impl Reads {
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

    pub(crate) fn pending_posts(&self, limit: u32) -> rusqlite::Result<Vec<PostedPart>> {
        let mut stmt = self.0.prepare_cached(
            "SELECT p.id, p.relay, p.room, p.message, p.source, p.turn, p.destination, p.at_ms, o.text \
             FROM posted_parts p LEFT JOIN outbox_parts o ON o.relay = p.relay AND o.room = p.room \
             AND o.source = p.source AND o.idx = p.idx AND o.state = 'confirmed' AND o.files IS NULL \
             WHERE p.pending = 1 ORDER BY p.id LIMIT ?1",
        )?;
        stmt.query_map([limit], |r| {
            Ok(PostedPart {
                id: r.get(0)?,
                relay: r.get(1)?,
                room: r.get(2)?,
                message: r.get(3)?,
                source: r.get(4)?,
                turn: r.get(5)?,
                destination: r.get(6)?,
                at_ms: r.get(7)?,
                text: r.get(8)?,
            })
        })?
        .collect()
    }

    /// Newest later receipt in the same actual room, excluding all parts of the promising turn.
    pub(crate) fn followed_post(
        &self,
        anchor: &PostedPart,
        after: i64,
        since_ms: i64,
    ) -> rusqlite::Result<Option<(i64, i64)>> {
        self.0
            .prepare_cached(
                "SELECT id, at_ms FROM posted_parts WHERE relay = ?1 AND destination = ?2 \
                 AND id > ?3 AND at_ms >= ?4 AND NOT (room = ?5 AND source = ?6 AND turn = ?7) \
                 ORDER BY id DESC LIMIT 1",
            )?
            .query_row(
                params![
                    anchor.relay,
                    anchor.destination,
                    after.max(anchor.id),
                    since_ms,
                    anchor.room,
                    anchor.source,
                    anchor.turn,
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

    /// Any uninspected part of this request might make a new promise, even in a different room
    /// or when a later part of the same answer has already been inspected.
    pub(crate) fn timer_latest_pending(
        &self,
        relay: &str,
        room: &str,
        message: &str,
        after: i64,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM posted_parts WHERE relay = ?1 AND room = ?2 \
             AND message = ?3 AND id > ?4 AND pending = 1)",
            params![relay, room, message, after],
            |r| r.get(0),
        )
    }
}

fn timer_post(
    conn: &Connection,
    relay: &str,
    room: &str,
    message: &str,
    after: i64,
) -> rusqlite::Result<Option<i64>> {
    // Use the first confirmed original part, in part order. An original part from before the
    // migration can still locate the room, but never counts as a receipt after the cutoff.
    conn.prepare_cached(
        "WITH target AS (SELECT COALESCE( \
             (SELECT destination FROM ( \
                 SELECT idx, destination, 0 AS legacy FROM posted_parts \
                 WHERE relay = ?1 AND room = ?2 AND source = ?3 AND turn = 0 \
                 UNION ALL SELECT idx, destination, 1 FROM outbox_parts WHERE relay = ?1 \
                 AND room = ?2 AND source = ?3 AND turn = 0 AND state = 'confirmed' \
                 AND destination IS NOT NULL) ORDER BY idx, legacy LIMIT 1), ?2) AS destination) \
         SELECT id FROM posted_parts WHERE relay = ?1 AND id > ?4 \
         AND destination = (SELECT destination FROM target) \
         AND NOT (room = ?2 AND source = ?3 AND turn = 0) ORDER BY id DESC LIMIT 1",
    )?
    .query_row(params![relay, room, message, after], |r| r.get(0))
    .optional()
}

/// Keep at least relay retention. A live timer, including one on a long-lived cron, needs the
/// first original part's destination and only the latest proof of a follow-up in that room.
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
                 AND turn = 0 ORDER BY idx LIMIT 1",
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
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

    #[test]
    fn receipt_order_follows_confirmation_and_ack_leaves_the_receipt() {
        let mut db = db();
        let first_queued = ("slack", "channel", "123.456~timer~2", 0);
        let caption = ("slack", "channel", "123.457", 0);
        let no_destination = ("slack", "channel", "123.458", 0);
        queued(&db, first_queued, Some("thread"), 2, false);
        queued(&db, caption, Some("channel"), 0, true);
        queued(&db, no_destination, None, 0, false);

        assert_eq!(confirm(&mut db, no_destination, 10), 0);
        let early = confirm(&mut db, caption, 30);
        let late = confirm(&mut db, first_queued, 20);
        assert!(
            late > early,
            "a clock jump does not reorder confirmed posts"
        );
        assert_eq!(confirm(&mut db, first_queued, 40), late);
        let all = db.pending_posts(10).unwrap();
        assert_eq!(db.pending_posts(1).unwrap(), all[..1]);
        assert_eq!(all[0].message, "123.457");
        assert!(all[0].text.is_none(), "file captions are not read as words");
        assert_eq!(
            all[1],
            PostedPart {
                id: late,
                relay: "slack".into(),
                room: "channel".into(),
                message: "123.456".into(),
                source: "123.456~timer~2".into(),
                turn: 2,
                destination: "thread".into(),
                at_ms: 20,
                text: Some("words".into()),
            }
        );

        change(&mut db, &RelayWrite::PostRead { id: early }, 50);
        assert_eq!(db.pending_posts(10).unwrap(), all[1..]);
        assert!(db.post_exists(early).unwrap());
    }

    #[test]
    fn promises_and_timers_only_count_confirmed_follow_ups_in_the_actual_room() {
        let mut db = db();
        let original = ("discord", "request", "42", 0);
        let sibling = ("discord", "request", "42", 1);
        let next_turn = ("discord", "request", "42", 2);
        queued(&db, original, Some("thread"), 0, false);
        let mark = confirm(&mut db, original, 10);
        let anchor = db.pending_posts(1).unwrap().pop().unwrap();
        queued(&db, sibling, Some("thread"), 0, false);
        let sibling = confirm(&mut db, sibling, 11);
        change(&mut db, &RelayWrite::PostRead { id: sibling }, 11);
        let wrong_room = ("discord", "request", "42~wrong", 0);
        queued(&db, wrong_room, Some("request"), 0, false);
        let wrong_room = confirm(&mut db, wrong_room, 12);
        let wrong_relay = ("slack", "request", "42~wrong", 0);
        queued(&db, wrong_relay, Some("thread"), 0, false);
        confirm(&mut db, wrong_relay, 13);
        queued(&db, next_turn, Some("thread"), 1, false);

        assert_eq!(db.followed_post(&anchor, mark, 0).unwrap(), None);
        assert!(!db.timer_follow_up("discord", "request", "42", 0).unwrap());
        let follow = confirm(&mut db, next_turn, 14);
        assert_eq!(
            db.followed_post(&anchor, mark, 14).unwrap(),
            Some((follow, 14))
        );
        assert_eq!(db.followed_post(&anchor, mark, 15).unwrap(), None);
        assert!(
            db.timer_follow_up("discord", "request", "42", mark)
                .unwrap()
        );
        assert!(
            !db.timer_follow_up("discord", "request", "42", follow)
                .unwrap()
        );
        assert!(
            db.timer_latest_pending("discord", "request", "42", mark)
                .unwrap()
        );
        change(&mut db, &RelayWrite::PostRead { id: follow }, 15);
        assert!(
            db.timer_latest_pending("discord", "request", "42", mark)
                .unwrap()
        );
        change(&mut db, &RelayWrite::PostRead { id: wrong_room }, 15);
        assert!(
            !db.timer_latest_pending("discord", "request", "42", mark)
                .unwrap()
        );
        assert!(
            db.timer_follow_up("discord", "request", "42", mark)
                .unwrap()
        );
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
        assert_eq!(db.pending_posts(1).unwrap().len(), 0);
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
        let pending = db.pending_posts(10).unwrap();
        assert!(pending.iter().any(|p| p.id == kept && p.text.is_none()));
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
}
