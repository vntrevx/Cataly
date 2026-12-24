//! Discord review ownership outlives both the instruction and its delivery receipts.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{OWED_WINDOW_MS, Reads, original_owner_word};
use crate::store::coord::{self, CoordWrite};

pub(super) const KIND: &str = "discord-review";

/// The last instruction in one room. Keep a release too: it overrides older instructions
/// and distinguishes earlier feedback from work arriving after the release.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ReviewRoute {
    /// The coordination key, which may be the requested room's parent.
    #[serde(skip)]
    pub(crate) room: String,
    pub(crate) seq: i64,
    pub(crate) external: bool,
}

impl Reads {
    /// `parent` is the verified Discord parent, when known before a position exists.
    pub(crate) fn discord_review(
        &self,
        room: &str,
        parent: Option<&str>,
    ) -> rusqlite::Result<Option<ReviewRoute>> {
        effective(&self.0, room, parent)
    }
}

/// Two coordination keys at most, in one snapshot. Prefer the room on an exact tie.
fn effective(
    db: &Connection,
    room: &str,
    parent: Option<&str>,
) -> rusqlite::Result<Option<ReviewRoute>> {
    db.prepare_cached(
        "SELECT id, json_extract(doc, '$.seq') AS seq, json_extract(doc, '$.external') \
         FROM coord WHERE kind = ?1 AND id IN (?2, COALESCE(?3, \
             (SELECT parent FROM positions WHERE relay = 'discord' AND room = ?2))) \
         ORDER BY seq DESC, id = ?2 DESC LIMIT 1",
    )?
    .query_row(params![KIND, room, parent], |r| {
        Ok(ReviewRoute {
            room: r.get(0)?,
            seq: r.get(1)?,
            external: r.get(2)?,
        })
    })
    .optional()
}

impl ReviewRoute {
    pub(super) fn apply(&self, tx: &Transaction<'_>, now: i64) -> rusqlite::Result<bool> {
        let current = effective(tx, &self.room, None)?;
        if let Some(route) = &current
            && route.seq >= self.seq
        {
            return Ok(route == self);
        }
        // A release is not a blind reset. Without a reservation it must not suppress
        // ordinary messages still waiting for intake.
        if !self.external && !current.is_some_and(|route| route.external) {
            return Ok(false);
        }
        if !self.authorized(tx, now)? {
            return Ok(false);
        }
        let change = CoordWrite::Put {
            kind: KIND.into(),
            id: self.room.clone(),
            doc: serde_json::to_string(self)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
            expect: None,
        };
        coord::write(tx, &change, now)?;
        Ok(true)
    }

    /// Recheck the source under the writer lock so an intervening reset wins. Intake
    /// authenticates and parses local commands before any hand-off; a queued retry of a
    /// hand-off must never pass as a local command when its lead proof is invalid.
    fn authorized(&self, tx: &Transaction<'_>, now: i64) -> rusqlite::Result<bool> {
        let message = self.seq.to_string();
        if let Some((text, _, admitted)) =
            original_owner_word(tx, "discord", &self.room, &message, Some(self.seq))?
        {
            return Ok(!text.trim().is_empty() && (now - OWED_WINDOW_MS..=now).contains(&admitted));
        }
        tx.prepare_cached(
            "SELECT 1 FROM arrival_queue q WHERE q.relay = 'discord' AND q.room = ?1 \
             AND q.message = ?2 AND q.seq = ?3 AND NOT EXISTS (SELECT 1 FROM handoffs h \
             WHERE h.relay = q.relay AND h.room = q.room AND h.message = q.message)",
        )?
        .exists(params![self.room, message, self.seq])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::inbox;
    use crate::store::relay::{KEEP_MS, OwnerWords, RelayDone, RelayWrite, tests::arrive, write};
    use crate::store::tests::open_temp;

    fn route(room: &str, seq: i64, external: bool) -> ReviewRoute {
        ReviewRoute {
            room: room.into(),
            seq,
            external,
        }
    }

    #[tokio::test]
    async fn discord_review_orders_channel_and_thread_instructions_across_retention_and_reset() {
        let (store, _writer, _dir) = open_temp("discord-review-order");
        let read = |room: &'static str, parent: Option<&'static str>| {
            store.read(move |r| r.discord_review(room, parent))
        };
        let apply = async |room: &str, seq, external| {
            store
                .relay(RelayWrite::DiscordReview(route(room, seq, external)))
                .await
                .unwrap()
        };
        let applied = RelayDone::DiscordReview(true);
        let refused = RelayDone::DiscordReview(false);
        for (room, seq) in [("1", 10), ("2", 20), ("1", 30), ("2", 40), ("1", 50)] {
            store.relay(arrive(room, seq)).await.unwrap();
        }
        // Discover the parent after a thread was already followed and held.
        store
            .relay(RelayWrite::Hold {
                relay: "discord".into(),
                room: "2".into(),
                reason: "policy".into(),
            })
            .await
            .unwrap();
        store
            .relay(RelayWrite::Baseline {
                relay: "discord".into(),
                room: "2".into(),
                position: 0,
                parent: Some("1".into()),
            })
            .await
            .unwrap();
        let position = store
            .read(|r| r.position("discord", "2"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(position.position, 19);
        assert_eq!(position.held.as_deref(), Some("policy"));
        assert_eq!(apply("1", 10, false).await, refused);
        assert_eq!(read("1", None).await.unwrap(), None);
        assert_eq!(apply("1", 30, true).await, applied);
        assert_eq!(apply("2", 20, false).await, refused);
        let channel = Some(route("1", 30, true));
        assert_eq!(read("2", None).await.unwrap(), channel);
        assert_eq!(apply("2", 40, false).await, applied);
        assert_eq!(apply("2", 40, false).await, applied);
        assert_eq!(apply("2", 40, true).await, refused);
        assert_eq!(read("2", None).await.unwrap(), Some(route("2", 40, false)));
        assert_eq!(read("1", None).await.unwrap(), channel);
        assert_eq!(read("3", Some("1")).await.unwrap(), channel);
        assert_eq!(read("3", None).await.unwrap(), None);
        assert_eq!(apply("1", 50, true).await, applied);
        store
            .maintain(crate::sys::now_ms() + KEEP_MS + 1)
            .await
            .unwrap();
        let reset = |relay: &str| {
            store.relay(RelayWrite::Reset {
                relay: relay.into(),
            })
        };
        reset("slack").await.unwrap();
        assert_eq!(read("2", None).await.unwrap(), Some(route("1", 50, true)));
        reset("discord").await.unwrap();
        assert_eq!(read("2", Some("1")).await.unwrap(), None);
        assert_eq!(apply("1", 50, true).await, refused);
    }

    #[test]
    fn discord_review_requires_a_current_original_lead_request_or_unhanded_command() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::store::schema::migrate(&mut db, std::path::Path::new("")).unwrap();
        let tx = db.transaction().unwrap();
        let now = OWED_WINDOW_MS + 10;
        let apply = |seq| {
            let change = RelayWrite::DiscordReview(route("7", seq, true));
            write(&tx, &change, now).unwrap()
        };
        let refused = RelayDone::DiscordReview(false);
        assert_eq!(apply(1), refused);
        for (seq, target, proof, text, admitted) in [
            (1, "work", Some(now), "reserve", now),
            (2, inbox::LEAD, None, "reserve", now),
            (3, inbox::LEAD, Some(now), " ", now),
            (4, inbox::LEAD, Some(1), "reserve", 1),
            (5, inbox::LEAD, Some(now), "reserve", now),
        ] {
            write(&tx, &arrive("7", seq), admitted).unwrap();
            let handed = RelayWrite::Handed {
                relay: "discord".into(),
                room: "7".into(),
                message: seq.to_string(),
                seq,
                target: target.into(),
                request_id: format!("discord:7:{seq}"),
                digest: "d".into(),
                words: Some(OwnerWords::Lead {
                    text: text.into(),
                    original_owner_sent_ms: proof,
                    superkit_text: None,
                }),
            };
            write(&tx, &handed, admitted).unwrap();
            assert_eq!(apply(seq), RelayDone::DiscordReview(seq == 5));
        }
    }
}
