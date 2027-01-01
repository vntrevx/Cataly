//! Relay lookups on the store's read connections. Checks shared with mutations use the
//! same predicates on the writer's transaction, without taking another snapshot.

use rusqlite::{OptionalExtension, Row, params};

use super::{
    Counts, DONE_MARK, FAILED_ROOM, FINAL_SUFFIX, HandoffRow, OWED_OUTSTANDING, OwedRow,
    PROGRESS_SUFFIX, PartRow, PositionRow, QueueKey, QueueRow, RESTART_RESULT_SUFFIX, RESUMABLE,
    Reads, RecallRow, Report, STOP_TARGET, SUPERKIT_TARGET, SwitchRoute, admission_bytes,
    failed_hold, host, legacy_progress, original_owner_word, owner_preview, read_original,
    restart_result_allowed,
};
use crate::host::inbox;

const POSITION_COLUMNS: &str = "room, position, parent, held";
const QUEUE_COLUMNS: &str = "room, message, seq, parent, position_at, raw, created_ms";
const HANDOFF_COLUMNS: &str =
    "room, message, seq, target, request_id, digest, state, answer, created_ms";
const OPEN_ANSWER: &str = "h.answer IN ('waiting', 'posting') AND \
    (h.state IN ('handed', 'delivered') OR (h.state = 'in_doubt' AND h.answer = 'posting'))";
/// 1 once every part of hand-off `h`'s own answer (turn 0) is confirmed, 0 before, NULL with
/// none stored. A later turn (DISC-OUT req. 21) never changes it, posted, pending or lost.
const ORIGINAL_POSTED: &str = "(SELECT MIN(o.state = 'confirmed') FROM outbox_parts o \
    WHERE o.relay = h.relay AND o.room = h.room AND o.source = h.message AND o.turn = 0)";

fn position_from_row(r: &Row<'_>) -> rusqlite::Result<PositionRow> {
    Ok(PositionRow {
        room: r.get(0)?,
        position: r.get(1)?,
        parent: r.get(2)?,
        held: r.get(3)?,
    })
}

fn queue_from_row(r: &Row<'_>) -> rusqlite::Result<QueueRow> {
    Ok(QueueRow {
        room: r.get(0)?,
        message: r.get(1)?,
        seq: r.get(2)?,
        parent: r.get(3)?,
        position_at: r.get(4)?,
        raw: r.get(5)?,
        created_ms: r.get(6)?,
    })
}

fn handoff_from_row(r: &Row<'_>) -> rusqlite::Result<HandoffRow> {
    Ok(HandoffRow {
        room: r.get(0)?,
        message: r.get(1)?,
        seq: r.get(2)?,
        target: r.get(3)?,
        request_id: r.get(4)?,
        digest: r.get(5)?,
        state: r.get(6)?,
        answer: r.get(7)?,
        created_ms: r.get(8)?,
    })
}

impl Reads {
    /// Check a suspended bot task's two reserved identifiers without loading task bodies.
    pub(crate) fn bot_reservation(
        &self,
        key: &str,
        thread: Option<&str>,
    ) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row(
                "SELECT id FROM coord WHERE kind = ?1 AND id = ?2 \
             UNION ALL SELECT 'discord:' || ?3 FROM coord \
             WHERE ?3 IS NOT NULL AND kind = ?1 AND doc ->> '$.thread' = ?3 LIMIT 1",
                params![crate::lanes::bots::TASK, key, thread],
                |row| row.get(0),
            )
            .optional()
    }

    pub(crate) fn restart_result_allowed(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<bool> {
        restart_result_allowed(&self.0, relay, room, message)
    }

    pub(crate) fn failed_hold<'a>(
        &self,
        relay: &str,
        room: &str,
        reason: &'a str,
    ) -> rusqlite::Result<Option<&'a str>> {
        failed_hold(&self.0, relay, room, reason)
    }

    pub(crate) fn positions(&self, relay: &str) -> rusqlite::Result<Vec<PositionRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {POSITION_COLUMNS} FROM positions WHERE relay = ?1 ORDER BY room"
        ))?;
        stmt.query_map([relay], position_from_row)?.collect()
    }

    pub(crate) fn position(
        &self,
        relay: &str,
        room: &str,
    ) -> rusqlite::Result<Option<PositionRow>> {
        self.0
            .query_row(
                &format!("SELECT {POSITION_COLUMNS} FROM positions WHERE relay = ?1 AND room = ?2"),
                params![relay, room],
                position_from_row,
            )
            .optional()
    }

    /// A lookup can outlive the arrival commit, even the hand-off. Never fetch another
    /// copy of a message already admitted or passed by this room's cursor.
    pub(crate) fn admitted(
        &self,
        relay: &str,
        room: &str,
        message: &str,
        seq: i64,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM arrival_queue WHERE relay = ?1 AND room = ?2 AND message = ?3) \
             OR EXISTS (SELECT 1 FROM handoffs WHERE relay = ?1 AND room = ?2 AND message = ?3) \
             OR EXISTS (SELECT 1 FROM positions WHERE relay = ?1 AND room = ?2 AND position >= ?4)",
            params![relay, room, message, seq],
            |r| r.get(0),
        )
    }

    /// The queue's order, lowest message first (DISC-IN req. 26), without the messages.
    pub(crate) fn queue_keys(&self, relay: &str) -> rusqlite::Result<Vec<QueueKey>> {
        let mut stmt = self.0.prepare(
            "SELECT room, message, seq FROM arrival_queue WHERE relay = ?1 ORDER BY seq, id",
        )?;
        stmt.query_map([relay], |r| {
            Ok(QueueKey {
                room: r.get(0)?,
                message: r.get(1)?,
                seq: r.get(2)?,
            })
        })?
        .collect()
    }

    /// Only an unclaimed head can wait for a thread recipient. Rank before excluding
    /// hand-offs: a pinned retry blocks later arrivals even if their route is ambiguous.
    pub(crate) fn discord_thread_conflicts(
        &self,
    ) -> rusqlite::Result<Vec<(QueueKey, Vec<String>)>> {
        let mut stmt = self.0.prepare(
            "WITH ranked AS (
                SELECT room, message, seq,
                       row_number() OVER (PARTITION BY room ORDER BY seq, id) AS place
                FROM arrival_queue WHERE relay = 'discord'
             )
             SELECT q.room, q.message, q.seq FROM ranked q
             JOIN positions p ON p.relay = 'discord' AND p.room = q.room
             WHERE q.place = 1 AND p.held IS NULL AND NOT EXISTS (
                SELECT 1 FROM handoffs h
                WHERE h.relay = 'discord' AND h.room = q.room AND h.message = q.message
             ) ORDER BY q.room",
        )?;
        let mut rows = stmt.query([])?;
        let mut conflicts = Vec::new();
        while let Some(row) = rows.next()? {
            let room: String = row.get(0)?;
            let owners = self.open_keys_in_thread(&format!("discord:{room}"))?;
            if owners.len() > 1 {
                let head = QueueKey {
                    room,
                    message: row.get(1)?,
                    seq: row.get(2)?,
                };
                conflicts.push((head, owners.into_iter().map(|(key, _)| key).collect()));
            }
        }
        Ok(conflicts)
    }

    /// One queued message; `None` once it left the queue.
    pub(crate) fn queue_row(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<Option<QueueRow>> {
        self.0
            .query_row(
                &format!(
                    "SELECT {QUEUE_COLUMNS} FROM arrival_queue \
                     WHERE relay = ?1 AND room = ?2 AND message = ?3"
                ),
                params![relay, room, message],
                queue_from_row,
            )
            .optional()
    }

    /// Time here is admission to this hub, not the original message time during catch-up.
    pub(crate) fn queue_summary(&self, relay: &str) -> rusqlite::Result<(i64, Option<i64>)> {
        self.0
            .prepare_cached("SELECT COUNT(*), MIN(created_ms) FROM arrival_queue WHERE relay = ?1")?
            .query_row([relay], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// Include threads absent from the active listing in the restart history read.
    pub(crate) fn queued_rooms(
        &self,
        relay: &str,
    ) -> rusqlite::Result<Vec<(String, Option<String>)>> {
        self.0
            .prepare("SELECT DISTINCT room, parent FROM arrival_queue WHERE relay = ?1")?
            .query_map([relay], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    /// Whether any message waits in the queue.
    pub(crate) fn queue_waiting(&self, relay: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM arrival_queue WHERE relay = ?1)",
            [relay],
            |r| r.get(0),
        )
    }

    /// Decision 15 for a live arrival: the room's position when an `Arrive` of this message would
    /// queue it now and nothing of it is stored yet (no queue item, no hand-off), else `None`. The
    /// room must already have a position and not be held, so a crash before the arrival commits
    /// leaves the message to the catch-up read.
    pub(crate) fn arrives_at_once(
        &self,
        relay: &str,
        room: &str,
        message: &str,
        seq: i64,
        bytes: usize,
    ) -> rusqlite::Result<Option<i64>> {
        let found: Option<(i64, Option<String>)> = self
            .0
            .query_row(
                "SELECT position, held FROM positions WHERE relay = ?1 AND room = ?2",
                params![relay, room],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((position, None)) = found else {
            return Ok(None);
        };
        if position >= seq {
            return Ok(None);
        }
        let (known, used): (bool, i64) = self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM handoffs WHERE relay = ?1 AND room = ?2 AND message = ?3) \
             OR EXISTS (SELECT 1 FROM arrival_queue WHERE relay = ?1 AND room = ?2 AND message = ?3), \
             (SELECT COALESCE(SUM(bytes), 0) FROM arrival_queue WHERE relay = ?1)",
            params![relay, room, message],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((!known && admission_bytes(used, bytes).is_some()).then_some(position))
    }

    /// The relay's state document.
    pub(crate) fn relay_state(&self, relay: &str) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row(
                "SELECT doc FROM relay_state WHERE relay = ?1",
                [relay],
                |r| r.get(0),
            )
            .optional()
    }

    /// The newest `limit` earlier-conversation rows of a space since `since_ms`, newest first.
    pub(crate) fn recall(
        &self,
        relay: &str,
        space: &str,
        since_ms: i64,
        limit: u32,
    ) -> rusqlite::Result<Vec<RecallRow>> {
        let mut stmt = self.0.prepare(
            "SELECT at_ms, who, conversation, message, text FROM recall \
             WHERE relay = ?1 AND space = ?2 AND at_ms >= ?3 ORDER BY at_ms DESC, id DESC LIMIT ?4",
        )?;
        stmt.query_map(params![relay, space, since_ms, limit], |r| {
            Ok(RecallRow {
                at_ms: r.get(0)?,
                who: r.get(1)?,
                conversation: r.get(2)?,
                message: r.get(3)?,
                text: r.get(4)?,
            })
        })?
        .collect()
    }

    pub(crate) fn flag(&self, relay: &str, flag: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM relay_flags WHERE relay = ?1 AND flag = ?2)",
            params![relay, flag],
            |r| r.get(0),
        )
    }

    pub(crate) fn handoff(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<Option<HandoffRow>> {
        self.0
            .query_row(
                &format!(
                    "SELECT {HANDOFF_COLUMNS} FROM handoffs WHERE relay = ?1 AND room = ?2 AND message = ?3"
                ),
                params![relay, room, message],
                handoff_from_row,
            )
            .optional()
    }

    /// The pending reply route and the inbox request from that same hand-off.
    pub(crate) fn switch_route(
        &self,
        relay: &str,
        room: &str,
        message: &str,
        admitted_ms: i64,
    ) -> rusqlite::Result<Option<(SwitchRoute, String)>> {
        let Some(binding) = self.reset_binding(relay)? else {
            return Ok(None);
        };
        let Some(hand) = self.handoff(relay, room, message)? else {
            return Ok(None);
        };
        if hand.target != inbox::LEAD
            || hand.created_ms != admitted_ms
            || !matches!(hand.state.as_str(), "handed" | "delivered")
            || hand.answer != "waiting"
        {
            return Ok(None);
        }
        let route = SwitchRoute {
            binding,
            room: hand.room,
            message: hand.message,
            digest: hand.digest,
            admitted_ms,
            discord: None,
        };
        Ok(Some((route, hand.request_id)))
    }

    /// The owner's own words of a message handed off to `target`, and when it was admitted: the
    /// proof an owner-bound lead op cites (plan §7). `None` when no such hand-off exists; the text
    /// is empty when the owner wrote nothing of his own (a forward, an attachment alone).
    pub(crate) fn owner_word(
        &self,
        relay: &str,
        room: &str,
        message: &str,
        target: &str,
    ) -> rusqlite::Result<Option<(String, i64)>> {
        self.0
            .query_row(
                "SELECT o.text, o.admitted_ms FROM handoffs h JOIN owed_replies o \
                 ON o.relay = h.relay AND o.room = h.room AND o.message = h.message \
                 WHERE h.relay = ?1 AND h.room = ?2 AND h.message = ?3 AND h.target = ?4 \
                 AND h.state IN ('handed', 'delivered')",
                params![relay, room, message, target],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
    }

    /// The owner's own words, admission time and exact delivered envelope. The relay
    /// records its target before delivery, so require the matching confirmed inbox entry.
    pub(crate) fn thread_owner_word(
        &self,
        relay: &str,
        room: &str,
        message: &str,
        key: &str,
    ) -> rusqlite::Result<Option<(String, i64, String)>> {
        self.0
            .query_row(
                "SELECT h.thread_owner_text, h.created_ms, r.digest, i.text FROM handoffs h \
                 JOIN receipts r ON r.target = h.target AND r.request_id = h.request_id \
                 JOIN inbox i ON i.id = r.inbox_id AND i.target = h.target AND i.created_ms = r.created_ms \
                 JOIN lanes l ON l.key = h.target AND l.thread = 'discord:' || h.room \
                 WHERE h.relay = 'discord' AND h.relay = ?1 AND h.room = ?2 AND h.message = ?3 AND h.target = ?4 \
                 AND h.state IN ('handed', 'delivered') AND h.thread_owner_text IS NOT NULL \
                 AND i.owner = 1 AND i.sender = 'owner' AND i.state = 'delivered'",
                params![relay, room, message, key],
                |r| {
                    // Retention can remove an inbox row before an open receipt. SQLite
                    // may reuse its ID; the receipt must still match the delivered envelope.
                    let envelope: String = r.get(3)?;
                    if inbox::prompt_digest("owner", &envelope) != r.get::<_, String>(2)? {
                        return Ok(None);
                    }
                    Ok(Some((r.get(0)?, r.get(1)?, envelope)))
                },
            )
            .optional()
            .map(Option::flatten)
    }

    /// An original, platform-authenticated owner message eligible to authorize a control.
    /// Legacy owed replies and messages containing examples never carry this proof.
    pub(crate) fn original_owner_word(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<Option<(String, i64, i64)>> {
        original_owner_word(&self.0, relay, room, message, None)
    }

    /// Verbatim owner evidence, and whether its end proves a sentence boundary. Older
    /// writers kept only a preview, even for the separate text after a Slack address.
    pub(crate) fn persona_word(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<Option<(String, i64, bool)>> {
        read_original(&self.0, relay, room, message, None, |r| {
            let text: String = r.get(0)?;
            let (preview, boundary) = owner_preview(&text);
            let complete = !boundary || preview.len() < text.len() || r.get::<_, bool>(3)?;
            Ok((text, r.get(2)?, complete))
        })
    }

    /// The final part contains a fresh proposal ID. Pick its outbox source, then prove
    /// the entire original turn in order. Never combine parts of different follow-ups.
    pub(crate) fn guidance_confirmed(
        &self,
        relay: &str,
        room: &str,
        request: &str,
        destination: &str,
        parts: &[String],
    ) -> rusqlite::Result<bool> {
        let Some(last) = parts.last() else {
            return Ok(false);
        };
        let mut statement = self.0.prepare(
            "SELECT idx, text, state = 'confirmed' AND uncertain = 0 AND destination IS ?6 \
                    AND remote IS NOT NULL AND files IS NULL, remote \
             FROM outbox_parts WHERE relay = ?1 AND room = ?2 AND turn = 0 AND source = (\
                SELECT source FROM outbox_parts WHERE relay = ?1 AND room = ?2 \
                AND (source = ?3 OR source BETWEEN ?3 || '~' AND ?3 || '~~') \
                AND turn = 0 AND idx = ?4 AND text = ?5) ORDER BY idx",
        )?;
        let mut rows = statement.query(params![
            relay,
            room,
            request,
            i64::try_from(parts.len() - 1).unwrap_or(i64::MAX),
            last,
            destination
        ])?;
        let mut previous = 0;
        for (idx, expected) in (0_i64..).zip(parts) {
            let Some(row) = rows.next()? else {
                return Ok(false);
            };
            if row.get::<_, i64>(0)? != idx
                || row.get_ref(1)?.as_str()? != expected
                || !row.get::<_, bool>(2)?
            {
                return Ok(false);
            }
            // Local indices cannot prove that each post got its own receipt in
            // this order. Compare Slack timestamps at their full precision.
            let remote = row.get_ref(3)?.as_str()?;
            let position = match relay {
                "slack" => crate::relay::slack::ts_seq(remote).and_then(|n| u64::try_from(n).ok()),
                "discord" | "telegram" if remote.bytes().all(|b| b.is_ascii_digit()) => {
                    remote.parse::<u64>().ok()
                }
                _ => None,
            };
            let Some(next) = position.filter(|n| *n > previous) else {
                return Ok(false);
            };
            previous = next;
        }
        Ok(rows.next()?.is_none())
    }

    /// Another selection for this proposal at or after the cited one invalidates it.
    /// Equal platform times cannot prove which selection was last.
    pub(crate) fn guidance_superseded(
        &self,
        relay: &str,
        room: &str,
        message: &str,
        sent_ms: i64,
        prefix: &str,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM owed_replies WHERE relay = ?1 AND room = ?2 \
             AND message != ?3 AND original_owner_sent_ms >= ?4 \
             AND instr(ltrim(COALESCE(superkit_text, text)), ?5) = 1)",
            params![relay, room, message, sent_ms, prefix],
            |r| r.get(0),
        )
    }

    pub(crate) fn controls_posting(&self, relay: &str) -> rusqlite::Result<Vec<HandoffRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {HANDOFF_COLUMNS} FROM handoffs WHERE relay = ?1 AND target = ?2 \
             AND state = 'delivered' AND answer = 'posting' ORDER BY created_ms, seq"
        ))?;
        stmt.query_map(params![relay, SUPERKIT_TARGET], handoff_from_row)?
            .collect()
    }

    /// Hand-offs to the lead whose answer is still to be read or posted, oldest first. A lane
    /// answers in its own thread, so its hand-offs never get a lead answer. One in doubt counts
    /// only while an answer the lead gave to it is being posted.
    pub(crate) fn answers_open(&self, relay: &str) -> rusqlite::Result<Vec<HandoffRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {HANDOFF_COLUMNS} FROM handoffs h WHERE relay = ?1 AND target = ?2 AND {OPEN_ANSWER} \
             ORDER BY created_ms, seq"
        ))?;
        stmt.query_map(params![relay, inbox::LEAD], handoff_from_row)?
            .collect()
    }

    /// One sweep per intake, including after a downgrade. Keep only pending legacy
    /// progress keys. Renaming sources would break earlier readers and partial receipts.
    pub(crate) fn pending_legacy_progress(
        &self,
        relay: &str,
    ) -> rusqlite::Result<std::collections::HashSet<(String, String)>> {
        let mut candidates = std::collections::HashSet::new();
        let mut stmt = self.0.prepare_cached(
            "SELECT room, source, substr(source, instr(source, '~')) FROM outbox_parts \
             WHERE relay = ?1 AND state = 'pending' \
             AND instr(source, '~') > 0",
        )?;
        let mut rows = stmt.query([relay])?;
        while let Some(row) = rows.next()? {
            if crate::relay::pipeline::follow_up_outbox(row.get_ref(2)?.as_str()?) {
                candidates.insert((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
            }
        }
        let mut progress = std::collections::HashSet::new();
        if !candidates.is_empty() {
            legacy_progress(
                &self.0,
                "FROM events WHERE at_ms BETWEEN ?1 AND ?2",
                (i64::MIN, i64::MAX),
                |name, room, source| {
                    if name == relay
                        && let Some(key) = candidates.take(&(room.to_string(), source))
                    {
                        progress.insert(key);
                    }
                    Ok(())
                },
            )?;
        }
        Ok(progress)
    }

    /// Pending reports and independent follow-ups retain their own sources.
    pub(crate) fn report_pending(
        &self,
        relay: &str,
    ) -> rusqlite::Result<Vec<(HandoffRow, String, Report)>> {
        // Group pending sources first, then look up one exact hand-off per report.
        // An untried tail must not bypass an uncertain or dropped first part.
        let mut stmt = self.0.prepare_cached(&format!(
            "SELECT h.room, h.message, h.seq, h.target, h.request_id, h.digest, h.state, h.answer, \
             h.created_ms, p.source FROM (\
                 SELECT room, source, MIN(created_ms) AS created_ms, MIN(rowid) AS first FROM outbox_parts \
                 WHERE relay = ?1 AND state = 'pending' AND instr(source, '~') > 0 GROUP BY room, source\
             ) p CROSS JOIN handoffs h ON h.relay = ?1 AND h.room = p.room \
             AND h.message = substr(p.source, 1, instr(p.source, '~') - 1) \
             WHERE h.target = ?2 AND h.state IN ('handed', 'delivered', 'in_doubt') \
             AND CASE WHEN p.source = h.message || ?6 THEN EXISTS (\
                 SELECT 1 FROM restart_follow_ups f WHERE f.relay = h.relay AND f.room = h.room \
                 AND f.message = h.message AND f.inbox_id IS NOT NULL) \
             ELSE instr(p.source, ?3) > 0 OR instr(p.source, ?4) > 0 \
                 OR (h.answer <> 'dropped' AND {RESUMABLE}) END \
             ORDER BY h.created_ms, h.seq, p.created_ms, p.first"
        ))?;
        let mut rows = stmt.query(params![
            relay,
            inbox::LEAD,
            PROGRESS_SUFFIX,
            FINAL_SUFFIX,
            crate::relay::guidance::HEADER,
            RESTART_RESULT_SUFFIX
        ])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            let source: String = row.get(9)?;
            let h = handoff_from_row(row)?;
            let Some(suffix) = source.strip_prefix(&h.message) else {
                continue;
            };
            let report = if suffix.starts_with(PROGRESS_SUFFIX) {
                Report::Progress
            } else if suffix.starts_with(FINAL_SUFFIX) {
                Report::Final
            } else if suffix == RESTART_RESULT_SUFFIX {
                Report::Restart
            } else if crate::relay::pipeline::follow_up_outbox(suffix) {
                Report::FollowUp
            } else {
                continue;
            };
            pending.push((h, source, report));
        }
        Ok(pending)
    }

    pub(crate) fn replacement_pending(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM outbox_parts WHERE relay = ?1 AND room = ?2 \
             AND source BETWEEN ?3 || ?4 AND ?3 || ?4 || '~' AND state = 'pending')",
            params![relay, room, message, FINAL_SUFFIX],
            |r| r.get(0),
        )
    }

    /// `Some(true)` for a confirmed final, also one a later turn failed after, `Some(false)`
    /// while it may still post, `None` when the joined target is no longer answerable by this
    /// session or has been let go.
    pub(crate) fn joined_answer(
        &self,
        relay: &str,
        room: &str,
        message: &str,
        target: &str,
    ) -> rusqlite::Result<Option<bool>> {
        let state = self
            .0
            .query_row(
                &format!(
                    "SELECT answer, {ORIGINAL_POSTED} FROM handoffs h WHERE relay = ?1 AND room = ?2 \
                     AND message = ?3 AND target = ?4 AND state IN ('handed', 'delivered', 'in_doubt')"
                ),
                params![relay, room, message, target],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<bool>>(1)?)),
            )
            .optional()?;
        match state
            .as_ref()
            .map(|(answer, original)| (answer.as_str(), *original))
        {
            Some(("waiting", _)) => Ok(Some(false)),
            Some(("posting", original)) => Ok(original),
            Some(("abandoned", _)) if self.replacement_pending(relay, room, message)? => {
                Ok(Some(false))
            }
            Some(("posted", _) | ("abandoned", Some(true))) => Ok(Some(true)),
            _ => Ok(None),
        }
    }

    pub(crate) fn has_progress(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM owed_replies WHERE relay = ?1 AND room = ?2 \
             AND message = ?3 AND settled_ms IS NULL AND EXISTS (SELECT 1 FROM outbox_parts \
             WHERE relay = ?1 AND room = ?2 AND source BETWEEN ?3 || ?4 AND ?3 || ?4 || '~'))",
            params![relay, room, message, PROGRESS_SUFFIX],
            |r| r.get(0),
        )
    }

    /// An external reply can have finished posting before the lane watch sees the turn end.
    /// Keep completed hand-offs from this turn, not every reply retained for a week.
    pub(crate) fn has_external_handoff(
        &self,
        relay: &str,
        target: &str,
        own: Option<&str>,
        after: i64,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM handoffs WHERE relay = ?1 AND target = ?2 \
             AND room IS NOT ?3 AND (answer IN ('waiting', 'posting') OR updated_ms >= ?4))",
            params![relay, target, own, after],
            |r| r.get(0),
        )
    }

    /// Read all category requests together. A stored reply can outlive the work session;
    /// an ordinary thread hand-off stays `waiting` but is not a category request.
    /// A desk cannot retire during admission. Answer matching, on the other hand, starts
    /// at the inbox receipt, not at the earlier intent to hand the message off.
    pub(crate) fn work_answers_open(
        &self,
        relay: &str,
        admitted_only: bool,
    ) -> rusqlite::Result<Vec<HandoffRow>> {
        let category = host::CATEGORY;
        let mut stmt = self.0.prepare(&format!(
            "SELECT h.room, h.message, h.seq, h.target, h.request_id, h.digest, h.state, h.answer, \
                    COALESCE(i.created_ms, h.created_ms) AS created_ms \
             FROM handoffs h \
             LEFT JOIN receipts r ON ?4 AND r.target = h.target AND r.request_id = h.request_id \
             LEFT JOIN inbox i ON i.id = r.inbox_id AND i.target = h.target AND i.created_ms = r.created_ms \
                 AND i.owner = 1 AND i.sender = 'owner' \
             WHERE h.relay = ?1 AND {OPEN_ANSWER} AND h.target NOT IN (?2, ?3) \
             AND (h.answer = 'posting' OR ((NOT ?4 OR h.state = 'delivered' OR i.id IS NOT NULL) \
                 AND {category})) \
             ORDER BY created_ms, h.seq"
        ))?;
        stmt.query_map(
            params![relay, inbox::LEAD, SUPERKIT_TARGET, admitted_only],
            handoff_from_row,
        )?
        .collect()
    }

    /// The answers being posted, of every answerer, oldest request first.
    pub(crate) fn answers_posting(&self, relay: &str) -> rusqlite::Result<Vec<HandoffRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {HANDOFF_COLUMNS} FROM handoffs WHERE relay = ?1 AND target <> ?2 \
             AND answer = 'posting' AND state IN ('handed', 'delivered', 'in_doubt') \
             ORDER BY created_ms, seq"
        ))?;
        stmt.query_map(params![relay, SUPERKIT_TARGET], handoff_from_row)?
            .collect()
    }

    /// The newest hand-off to `target` with an answer stored: only the last request's turns can
    /// still go on, as the next input ends them.
    pub(crate) fn answer_newest(
        &self,
        relay: &str,
        target: &str,
    ) -> rusqlite::Result<Option<HandoffRow>> {
        self.0
            .query_row(
                &format!(
                    "SELECT {HANDOFF_COLUMNS} FROM handoffs WHERE relay = ?1 AND target = ?2 \
                     AND answer IN ('posting', 'posted', 'abandoned') AND state IN ('handed', 'delivered') \
                     ORDER BY created_ms DESC, seq DESC LIMIT 1"
                ),
                params![relay, target],
                handoff_from_row,
            )
            .optional()
    }

    /// Whether an owner message in `room` was admitted after `since_ms`: a phone escalation for a
    /// question asked there is dropped once he answers in that room.
    pub(crate) fn owner_spoke_since(
        &self,
        relay: &str,
        room: &str,
        since_ms: i64,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM owed_replies WHERE relay = ?1 AND room = ?2 \
             AND admitted_ms > ?3) OR EXISTS(SELECT 1 FROM handoffs WHERE relay = ?1 \
             AND room = ?2 AND created_ms > ?3 AND target = ?4)",
            params![relay, room, since_ms, inbox::LEAD],
            |r| r.get(0),
        )
    }

    /// The owner's messages in one of `rooms` handed on after `since_ms`, to Cataly or a work
    /// session, as `(room, message)`; his stop words and Superkit commands are left out. A message
    /// handed on late may have been written earlier: the decisions board tells by its ID.
    pub(crate) fn owner_messages_since(
        &self,
        relay: &str,
        rooms: &[String],
        since_ms: i64,
    ) -> rusqlite::Result<Vec<(String, String)>> {
        let mut statement = self.0.prepare_cached(
            "SELECT room, message FROM handoffs WHERE relay = ?1 AND room = ?2 \
             AND created_ms > ?3 AND target NOT IN (?4, ?5)",
        )?;
        let mut out = Vec::new();
        for room in rooms {
            let rows = statement.query_map(
                params![relay, room, since_ms, STOP_TARGET, SUPERKIT_TARGET],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// A turn can outlive the follow-up window without posting progress. Its first answer
    /// still belongs to the transcript that received the request.
    pub(crate) fn retired_answer_files(
        &self,
        relay: &str,
        since: i64,
    ) -> rusqlite::Result<std::collections::HashMap<String, String>> {
        let mut stmt = self.0.prepare(
            "SELECT h.request_id, d.session_file FROM handoffs h \
             JOIN receipts r ON (r.target, r.request_id) = (h.target, h.request_id) \
             JOIN inbox i ON i.id = r.inbox_id \
             JOIN deliveries d ON d.id = i.delivery_id AND d.target = h.target \
             WHERE h.relay = ?1 AND h.target = ?2 AND (h.answer = 'waiting' OR \
               (h.created_ms >= ?3 AND h.answer IN ('posting', 'posted'))) \
               AND h.state IN ('handed', 'delivered') \
               AND EXISTS (SELECT 1 FROM sessions s WHERE s.session_file = d.session_file \
                           AND s.role = 'lead' AND s.stop_how = 'rolled_over')",
        )?;
        stmt.query_map(params![relay, inbox::LEAD, since], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect()
    }

    pub(crate) fn parts(
        &self,
        relay: &str,
        room: &str,
        source: &str,
    ) -> rusqlite::Result<Vec<PartRow>> {
        let mut stmt = self.0.prepare(
            "SELECT idx, text, nonce, destination, state, uncertain, turn, files, retry_done, attempted_ms FROM outbox_parts \
             WHERE relay = ?1 AND room = ?2 AND source = ?3 ORDER BY idx",
        )?;
        stmt.query_map(params![relay, room, source], |r| {
            Ok(PartRow {
                idx: r.get(0)?,
                text: r.get(1)?,
                nonce: r.get(2)?,
                destination: r.get(3)?,
                state: r.get(4)?,
                uncertain: r.get(5)?,
                turn: r.get(6)?,
                files: r.get(7)?,
                retry_done: r.get(8)?,
                attempted_ms: r.get(9)?,
            })
        })?
        .collect()
    }

    pub(crate) fn read_marked(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM read_marks WHERE relay = ?1 AND room = ?2 AND message = ?3)",
            params![relay, room, message],
            |r| r.get(0),
        )
    }

    /// Only `FailedTurn` creates these markers. Ordinary abandoned answers owe no warning.
    pub(crate) fn failed_marks(&self, relay: &str) -> rusqlite::Result<Vec<(String, String)>> {
        let mut stmt = self.0.prepare_cached(
            "SELECT substr(room, length(?2) + 1), message FROM read_marks \
             WHERE relay = ?1 AND room BETWEEN ?2 AND ?2 || '~' ORDER BY at_ms, room, message",
        )?;
        stmt.query_map(params![relay, FAILED_ROOM], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    /// Only the failed child's own receipts can select a room for its notice.
    pub(crate) fn room_of_deliveries(
        &self,
        relay: &str,
        target: &str,
        handle: &str,
        deliveries: &[String],
    ) -> rusqlite::Result<Option<String>> {
        let deliveries = serde_json::to_string(deliveries)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        self.0
            .query_row(
                "SELECT h.room FROM handoffs h JOIN receipts r \
                 ON (r.target, r.request_id) = (h.target, h.request_id) \
                 JOIN inbox i ON i.id = r.inbox_id WHERE h.relay = ?1 AND h.target = ?2 \
                 AND r.session = ?3 AND i.owner = 1 \
                 AND i.delivery_id IN (SELECT value FROM json_each(?4)) ORDER BY i.id DESC LIMIT 1",
                params![relay, target, handle, deliveries],
                |r| r.get(0),
            )
            .optional()
    }

    /// Recheck just before the reaction: a newer answer, deletion or reset wins.
    pub(crate) fn failure_current(
        &self,
        relay: &str,
        room: &str,
        message: &str,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM handoffs WHERE relay = ?1 AND room = ?2 AND message = ?3 \
             AND answer = 'abandoned' AND state IN ('handed', 'delivered') \
             AND EXISTS (SELECT 1 FROM read_marks WHERE relay = ?1 AND room = ?4 || ?2 AND message = ?3) \
             AND NOT EXISTS (SELECT 1 FROM read_marks WHERE relay = ?1 AND room = ?2 AND message = ?3 || ?5))",
            params![relay, room, message, FAILED_ROOM, DONE_MARK],
            |r| r.get(0),
        )
    }

    /// Hand-offs whose answer was posted since `since_ms` and whose done mark is not recorded. The
    /// answer is posted once its own parts are, whatever later turn still waits to follow it or
    /// was lost after it (DISC-OUT req. 21, 30).
    pub(crate) fn done_owed(
        &self,
        relay: &str,
        since_ms: i64,
    ) -> rusqlite::Result<Vec<HandoffRow>> {
        let mut stmt = self.0.prepare(&format!(
            "SELECT {HANDOFF_COLUMNS} FROM handoffs h WHERE relay = ?1 AND updated_ms >= ?2 AND target <> ?4 \
             AND (answer = 'posted' OR (answer IN ('posting', 'abandoned') AND {ORIGINAL_POSTED} = 1)) \
             AND NOT EXISTS (SELECT 1 FROM read_marks m WHERE m.relay = h.relay \
             AND m.room = h.room AND m.message = h.message || ?3) ORDER BY created_ms, seq"
        ))?;
        stmt.query_map(
            params![relay, since_ms, DONE_MARK, SUPERKIT_TARGET],
            handoff_from_row,
        )?
        .collect()
    }

    /// All outstanding owed replies, across relays and without an admission-time cutoff, and the
    /// restart follow-ups whose result is not confirmed, unless their inbox entry failed.
    pub(crate) fn owed_reply_count(&self) -> rusqlite::Result<i64> {
        self.0.query_row(
            &format!(
                "SELECT (SELECT COUNT(*) FROM owed_replies o WHERE {OWED_OUTSTANDING}) + \
                 (SELECT COUNT(*) FROM restart_follow_ups f WHERE NOT COALESCE( \
                  (SELECT MIN(p.state = 'confirmed') FROM outbox_parts p WHERE p.relay = f.relay \
                   AND p.room = f.room AND p.source = f.message || ?1), 0) \
                  AND NOT EXISTS (SELECT 1 FROM inbox i WHERE i.id = f.inbox_id AND i.state = 'failed'))"
            ),
            [RESTART_RESULT_SUFFIX],
            |r| r.get(0),
        )
    }

    /// Owed replies admitted since `since_ms`, newest first.
    pub(crate) fn owed(&self, relay: &str, since_ms: i64) -> rusqlite::Result<Vec<OwedRow>> {
        let mut stmt = self.0.prepare(
            "SELECT room, message, admitted_ms, text, settled_ms FROM owed_replies WHERE relay = ?1 \
             AND admitted_ms >= ?2 ORDER BY admitted_ms DESC LIMIT 200",
        )?;
        stmt.query_map(params![relay, since_ms], |r| {
            Ok(OwedRow {
                room: r.get(0)?,
                message: r.get(1)?,
                admitted_ms: r.get(2)?,
                text: r.get(3)?,
                settled_ms: r.get(4)?,
            })
        })?
        .collect()
    }

    pub(crate) fn open_questions(&self, relay: &str) -> rusqlite::Result<Vec<(String, String)>> {
        let mut stmt = self
            .0
            .prepare("SELECT room, message FROM open_questions WHERE relay = ?1")?;
        stmt.query_map([relay], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub(crate) fn relay_counts(&self, relay: &str, since_ms: i64) -> rusqlite::Result<Counts> {
        let count = |sql: &str, extra: Option<i64>| -> rusqlite::Result<i64> {
            match extra {
                Some(v) => self.0.query_row(sql, params![relay, v], |r| r.get(0)),
                None => self.0.query_row(sql, [relay], |r| r.get(0)),
            }
        };
        let (queued, oldest_queued_ms) = self.queue_summary(relay)?;
        Ok(Counts {
            rooms: count("SELECT COUNT(*) FROM positions WHERE relay = ?1", None)?,
            held: count(
                "SELECT COUNT(*) FROM positions WHERE relay = ?1 AND held IS NOT NULL",
                None,
            )?,
            queued,
            oldest_queued_ms,
            answers_waiting: self.0.query_row(
                "SELECT COUNT(*) FROM handoffs WHERE relay = ?1 AND target = ?2 \
                 AND answer IN ('waiting', 'posting')",
                params![relay, inbox::LEAD],
                |r| r.get(0),
            )?,
            owed_open: count(
                "SELECT COUNT(*) FROM owed_replies WHERE relay = ?1 AND settled_ms IS NULL \
                 AND admitted_ms >= ?2",
                Some(since_ms),
            )?,
            owed_settled: count(
                "SELECT COUNT(*) FROM owed_replies WHERE relay = ?1 AND settled_ms IS NOT NULL",
                None,
            )?,
        })
    }
}
