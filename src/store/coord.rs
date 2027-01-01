//! Coordination records (DESIGN 7.3 "Jobs" and "Evidence", milestone 3b): one JSON document per
//! (kind, id) with a write counter, so each record has one writer and a compare-and-swap. Kinds are
//! named by their owners (`lanes::coord`); the store knows none of their fields.

use rusqlite::{OptionalExtension, Transaction, params};

use super::Reads;

/// The kind of Cataly's timers (`hub::timers`). Relay retention reads their `message` field: a
/// hand-off a timer names is kept while the timer lasts.
pub(crate) const TIMER: &str = "timer";
/// Owner-authorized, one-shot OMP usage resets (`hub::resets`).
pub(crate) const USAGE_RESET: &str = "usage_reset";
/// The kind of the follow-ups Cataly promised the owner (`relay::promise`).
pub(crate) const PROMISE: &str = "promise";
/// The kind of the decisions board's open decisions (`hub::decisions`), one per key.
pub(crate) const DECISION: &str = "decision";

/// One stored document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Doc {
    pub(crate) id: String,
    pub(crate) version: i64,
    pub(crate) at_ms: i64,
    pub(crate) body: String,
}

/// Every coordination mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CoordWrite {
    /// Writes a document. `expect: Some(0)` creates it (refused when it exists), `Some(v)` needs the
    /// stored version `v`, `None` writes whatever is there.
    Put {
        kind: String,
        id: String,
        doc: String,
        expect: Option<i64>,
    },
    Delete {
        kind: String,
        id: String,
    },
    /// Replaces the document (`doc`), or deletes it (`None`), only while it reads exactly `old`:
    /// a document deleted and written again since it was read is never touched, whatever its
    /// version.
    Swap {
        kind: String,
        id: String,
        old: String,
        doc: Option<String>,
    },
    /// Applies `write` and appends `notice` in the same transaction, the notice only when the
    /// write took effect: a stop between the two can neither lose the event nor record it twice.
    WithNotice {
        write: Box<CoordWrite>,
        notice: Box<super::NewEvent>,
    },
    /// Admit the request with the document change, never on a lost compare-and-swap.
    WithReceipt {
        write: Box<CoordWrite>,
        target: String,
        request_id: String,
        digest: String,
    },
    /// Spend the owner's word only if this [`CoordWrite::Put`] wins its compare-and-swap.
    WithOwner {
        put: Box<CoordWrite>,
        owner: super::lead::OwnerAdmission,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CoordDone {
    /// The new version.
    Saved(i64),
    /// The stored version differs from the one expected.
    Moved,
    /// The owner message could not be spent.
    Refused(String),
    Done,
}

impl CoordDone {
    pub(crate) fn applied(&self) -> bool {
        matches!(self, Self::Saved(_) | Self::Done)
    }
}

pub(super) fn version(tx: &Transaction<'_>, kind: &str, id: &str) -> rusqlite::Result<Option<i64>> {
    tx.query_row(
        "SELECT version FROM coord WHERE kind = ?1 AND id = ?2",
        params![kind, id],
        |r| r.get(0),
    )
    .optional()
}

pub(super) fn replace(
    tx: &Transaction<'_>,
    kind: &str,
    id: &str,
    old: &str,
    doc: &str,
    now: i64,
) -> rusqlite::Result<usize> {
    tx.execute(
        "UPDATE coord SET version = version + 1, at_ms = ?4, doc = ?5 \
         WHERE kind = ?1 AND id = ?2 AND doc = ?3",
        params![kind, id, old, now, doc],
    )
}

fn put(
    tx: &Transaction<'_>,
    write: &CoordWrite,
    owner: Option<&super::lead::OwnerAdmission>,
    now: i64,
) -> rusqlite::Result<CoordDone> {
    let CoordWrite::Put {
        kind,
        id,
        doc,
        expect,
    } = write
    else {
        return Err(rusqlite::Error::InvalidQuery);
    };
    let stored = version(tx, kind, id)?;
    if let Some(want) = expect
        && stored.unwrap_or(0) != *want
    {
        return Ok(CoordDone::Moved);
    }
    if let Some(owner) = owner
        && let super::lead::LeadDone::Refused(why) = super::lead::spend_once(tx, owner, now)?
    {
        return Ok(CoordDone::Refused(why));
    }
    let version = stored.unwrap_or(0) + 1;
    tx.execute(
        "INSERT INTO coord (kind, id, version, at_ms, doc) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (kind, id) DO UPDATE SET version = ?3, at_ms = ?4, doc = ?5",
        params![kind, id, version, now, doc],
    )?;
    Ok(CoordDone::Saved(version))
}

pub(crate) fn write(tx: &Transaction<'_>, w: &CoordWrite, now: i64) -> rusqlite::Result<CoordDone> {
    match w {
        CoordWrite::Put { .. } => put(tx, w, None, now),
        CoordWrite::WithOwner { put: doc, owner } => put(tx, doc, Some(owner), now),
        CoordWrite::Delete { kind, id } => {
            tx.execute(
                "DELETE FROM coord WHERE kind = ?1 AND id = ?2",
                params![kind, id],
            )?;
            Ok(CoordDone::Done)
        }
        CoordWrite::Swap { kind, id, old, doc } => {
            let changed = match doc {
                Some(doc) => replace(tx, kind, id, old, doc, now)?,
                None => tx.execute(
                    "DELETE FROM coord WHERE kind = ?1 AND id = ?2 AND doc = ?3",
                    params![kind, id, old],
                )?,
            };
            Ok(if changed == 0 {
                CoordDone::Moved
            } else {
                CoordDone::Done
            })
        }
        CoordWrite::WithNotice {
            write: inner,
            notice,
        } => {
            let done = write(tx, inner, now)?;
            if done.applied() {
                super::writer::append_events(tx, vec![notice.as_ref().clone()])?;
            }
            Ok(done)
        }
        CoordWrite::WithReceipt {
            write: inner,
            target,
            request_id,
            digest,
        } => {
            let done = write(tx, inner, now)?;
            if done.applied() {
                tx.execute(
                    "INSERT INTO receipts (target, request_id, digest, created_ms) VALUES (?1, ?2, ?3, ?4)",
                    params![target, request_id, digest, now],
                )?;
            }
            Ok(done)
        }
    }
}

impl Reads {
    pub(crate) fn coord(&self, kind: &str, id: &str) -> rusqlite::Result<Option<Doc>> {
        self.0
            .query_row(
                "SELECT id, version, at_ms, doc FROM coord WHERE kind = ?1 AND id = ?2",
                params![kind, id],
                |r| {
                    Ok(Doc {
                        id: r.get(0)?,
                        version: r.get(1)?,
                        at_ms: r.get(2)?,
                        body: r.get(3)?,
                    })
                },
            )
            .optional()
    }

    /// Every document of a kind, by id.
    pub(crate) fn coord_all(&self, kind: &str) -> rusqlite::Result<Vec<Doc>> {
        let mut docs = Vec::new();
        self.coord_each(kind, |doc| docs.push(doc))?;
        Ok(docs)
    }

    /// Visits documents in id order without collecting their bodies.
    pub(crate) fn coord_each(
        &self,
        kind: &str,
        mut visit: impl FnMut(Doc),
    ) -> rusqlite::Result<()> {
        let mut stmt = self.0.prepare_cached(
            "SELECT id, version, at_ms, doc FROM coord WHERE kind = ?1 ORDER BY id",
        )?;
        let mut rows = stmt.query(params![kind])?;
        while let Some(r) = rows.next()? {
            visit(Doc {
                id: r.get(0)?,
                version: r.get(1)?,
                at_ms: r.get(2)?,
                body: r.get(3)?,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::open_temp;

    fn put(id: &str, expect: Option<i64>) -> CoordWrite {
        CoordWrite::Put {
            kind: "item".into(),
            id: id.into(),
            doc: format!("{{\"id\":\"{id}\"}}"),
            expect,
        }
    }

    #[tokio::test]
    async fn compare_and_swap_and_trim() {
        let (store, _h, _dir) = open_temp("store-coord");
        assert_eq!(
            store.coord(put("a", Some(0))).await.unwrap(),
            CoordDone::Saved(1)
        );
        assert_eq!(
            store.coord(put("a", Some(0))).await.unwrap(),
            CoordDone::Moved
        );
        assert_eq!(
            store.coord(put("a", Some(1))).await.unwrap(),
            CoordDone::Saved(2)
        );
        assert_eq!(
            store.coord(put("a", None)).await.unwrap(),
            CoordDone::Saved(3)
        );
        for id in ["b", "c", "d"] {
            store.coord(put(id, None)).await.unwrap();
        }
        let all = store.read(|r| r.coord_all("item")).await.unwrap();
        let ids: Vec<&str> = all.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c", "d"]);
        let one = store.read(|r| r.coord("item", "d")).await.unwrap().unwrap();
        assert_eq!(one.version, 1);

        // A stale task version does not consume the owner's stop. A replay cannot
        // change even a newer version of the task.
        let stop = |version| CoordWrite::WithOwner {
            put: Box::new(put("d", Some(version))),
            owner: crate::store::lead::OwnerAdmission {
                identity: "work.stop:d:discord:123/456".into(),
                admitted_ms: crate::sys::now_ms(),
            },
        };
        assert_eq!(store.coord(stop(0)).await.unwrap(), CoordDone::Moved);
        assert_eq!(store.coord(stop(1)).await.unwrap(), CoordDone::Saved(2));
        assert!(matches!(
            store.coord(stop(2)).await.unwrap(),
            CoordDone::Refused(_)
        ));
        assert_eq!(
            store
                .read(|r| r.coord("item", "d"))
                .await
                .unwrap()
                .unwrap()
                .version,
            2
        );
    }

    #[tokio::test]
    async fn a_notice_commits_with_its_write_or_not_at_all() {
        let (store, _h, dir) = open_temp("store-coord-notice");
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        let with = |write: CoordWrite| CoordWrite::WithNotice {
            write: Box::new(write),
            notice: Box::new(crate::store::tests::event("hub", "timer.fired", &[])),
        };
        let notices = async || store.read(|r| r.events_after(0, 10)).await.unwrap().len();
        assert_eq!(
            store.coord(with(put("a", Some(0)))).await.unwrap(),
            CoordDone::Saved(1)
        );
        assert_eq!(notices().await, 1);
        // A write that does not take effect records no notice.
        assert_eq!(
            store.coord(with(put("a", Some(0)))).await.unwrap(),
            CoordDone::Moved
        );
        assert_eq!(notices().await, 1);
        // A notice that fails takes the write back with it.
        db.execute_batch(
            "CREATE TRIGGER fail_notice BEFORE INSERT ON events
             BEGIN SELECT RAISE(ABORT, 'forced notice failure'); END;",
        )
        .unwrap();
        let delete = CoordWrite::Delete {
            kind: "item".into(),
            id: "a".into(),
        };
        let error = store.coord(with(delete.clone())).await.unwrap_err();
        assert!(error.to_string().contains("forced notice failure"));
        assert!(
            store
                .read(|r| r.coord("item", "a"))
                .await
                .unwrap()
                .is_some()
        );
        db.execute_batch("DROP TRIGGER fail_notice").unwrap();
        assert_eq!(store.coord(with(delete)).await.unwrap(), CoordDone::Done);
        assert!(
            store
                .read(|r| r.coord("item", "a"))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(notices().await, 2);
    }
}
