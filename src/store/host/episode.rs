//! A recovery retains its identity through idle gaps. Only the retry clock ages out.
//! A completed binding or explicit owner request starts a different recovery.

use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;

use super::{HostDone, Reads};
use crate::host::lead::notice::{Cause, Hold};
use crate::sys::backoff::Backoff;

// Age out abandoned retry counters, not live sessions or explicit holds.
const RECOVERY_IDLE: std::time::Duration = std::time::Duration::from_mins(5);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Episode {
    pub(crate) target: String,
    pub(crate) session_id: String,
    pub(crate) started_ms: i64,
    pub(crate) deadline_ms: i64,
    pub(crate) retries: u32,
    pub(crate) next_ms: Option<i64>,
    pub(crate) state: String,
    pub(crate) detail: Option<String>,
    #[serde(skip)]
    pub(crate) cause: Option<Cause>,
}

/// How a start meets the target's recorded episode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Begin {
    /// The owner's explicit retry or reopen: always a fresh episode.
    Reset,
    /// Automatic resume. Inactivity resets the delay, not the owner of an active request.
    Renew,
}
#[derive(Clone, Debug)]
pub(crate) enum Change {
    Begin {
        target: String,
        session_id: String,
        mode: Begin,
    },
    Retry {
        target: String,
        detail: String,
    },
    End {
        target: String,
        state: String,
        detail: Option<String>,
    },
}

fn millis(duration: std::time::Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

pub(in crate::store) fn write(
    tx: &Transaction<'_>,
    change: &Change,
    now: i64,
) -> rusqlite::Result<HostDone> {
    match change {
        Change::Begin {
            target,
            session_id,
            mode,
        } => {
            tx.execute(
                "INSERT INTO startup_episodes(target, session_id, started_ms, deadline_ms, state) VALUES (?1, ?2, ?3, ?4, 'active') \
                 ON CONFLICT(target) DO UPDATE SET session_id = excluded.session_id, \
                 started_ms = CASE WHEN NOT ?5 AND startup_episodes.state = 'active' AND startup_episodes.session_id = excluded.session_id \
                     THEN startup_episodes.started_ms ELSE excluded.started_ms END, deadline_ms = excluded.deadline_ms, \
                 state = 'active', retries = 0, next_ms = NULL, detail = NULL WHERE ?5 OR startup_episodes.state = 'bound' \
                 OR (startup_episodes.state = 'active' AND startup_episodes.deadline_ms <= ?3)",
                params![target, session_id, now, now.saturating_add(millis(RECOVERY_IDLE)), *mode == Begin::Reset])?;
        }
        Change::Retry { target, detail } => {
            let count: u32 = tx.query_row(
                "SELECT retries FROM startup_episodes WHERE target = ?1",
                [target],
                |r| r.get(0),
            )?;
            let delay = Backoff::new(
                std::time::Duration::from_secs(1),
                std::time::Duration::from_mins(1),
            )
            .delay_at(count);
            let next = now.saturating_add(millis(delay));
            tx.execute(
                "UPDATE startup_episodes SET retries = retries + 1, next_ms = ?2, deadline_ms = ?3, detail = ?4 \
                 WHERE target = ?1 AND state = 'active'",
                params![target, next, next.saturating_add(millis(RECOVERY_IDLE)), detail])?;
        }
        Change::End {
            target,
            state,
            detail,
        } => {
            let changed = tx.execute("UPDATE startup_episodes SET state = ?2, next_ms = NULL, detail = ?3 WHERE target = ?1", params![target, state, detail])?;
            // A first successful fresh launch can exit before the first resume attempt.
            // In that case there is a binding, but no retry row to cancel yet.
            if changed == 0 && state == "cancelled" && target == "lead" {
                tx.execute(
                    "INSERT INTO startup_episodes(target, session_id, started_ms, deadline_ms, state, detail) \
                     SELECT 'lead', b.session_id, ?1, ?1, 'cancelled', ?2 FROM lead_anchor a \
                     JOIN lead_bindings b ON b.handle = a.handle WHERE a.singleton = 1",
                    params![now, detail],
                )?;
            }
        }
    }
    Ok(HostDone::Done)
}

fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Episode> {
    let target: String = r.get(0)?;
    let state: String = r.get(6)?;
    let mut detail: Option<String> = r.get(7)?;
    let cause = match state.as_str() {
        "cancelled" => Some(Cause::Stopped),
        "held" if target == crate::host::inbox::LEAD => detail.take().map(|raw| {
            let hold = Hold::stored(raw);
            detail = Some(hold.reason);
            hold.cause
        }),
        _ => None,
    };
    Ok(Episode {
        target,
        session_id: r.get(1)?,
        started_ms: r.get(2)?,
        deadline_ms: r.get(3)?,
        retries: r.get(4)?,
        next_ms: r.get(5)?,
        state,
        detail,
        cause,
    })
}

impl Reads {
    pub(crate) fn startup_episode(&self, target: &str) -> rusqlite::Result<Option<Episode>> {
        self.0.query_row(
            "SELECT target, session_id, started_ms, deadline_ms, retries, next_ms, state, detail FROM startup_episodes WHERE target = ?1",
            [target], from_row).optional()
    }

    /// Every target's episode, by target.
    pub(crate) fn startup_episodes(&self) -> rusqlite::Result<Vec<Episode>> {
        let mut stmt = self.0.prepare(
            "SELECT target, session_id, started_ms, deadline_ms, retries, next_ms, state, detail FROM startup_episodes ORDER BY target",
        )?;
        stmt.query_map([], from_row)?.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn apply(db: &mut Connection, change: &Change, now: i64) {
        let tx = db.transaction().unwrap();
        write(&tx, change, now).unwrap();
        tx.commit().unwrap();
    }

    fn database() -> Connection {
        let mut db = Connection::open_in_memory().unwrap();
        crate::store::schema::migrate(&mut db, std::path::Path::new("/unused")).unwrap();
        db
    }

    fn begin(mode: Begin) -> Change {
        Change::Begin {
            target: "lead".into(),
            session_id: "A".into(),
            mode,
        }
    }

    #[test]
    fn a_long_series_recovers_without_removing_an_ownership_hold() {
        let mut db = database();
        let mut now = 100;
        apply(&mut db, &begin(Begin::Renew), now);
        let retry = Change::Retry {
            target: "lead".into(),
            detail: "timeout, reaped".into(),
        };
        for delay in [1000, 2000, 4000, 8000, 16000, 32000, 60000, 60000] {
            now += 60_000;
            apply(&mut db, &retry, now);
            apply(&mut db, &begin(Begin::Renew), now + 1);
            let (next, state): (i64, String) = db
                .query_row("SELECT next_ms, state FROM startup_episodes", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!((next, state.as_str()), (now + delay, "active"));
            now = next;
        }
        apply(
            &mut db,
            &Change::End {
                target: "lead".into(),
                state: "held".into(),
                detail: Some("writer still running".into()),
            },
            now,
        );
        apply(&mut db, &retry, now + 1);
        apply(&mut db, &begin(Begin::Renew), now + 400_000);
        let held = Reads(db).startup_episode("lead").unwrap().unwrap();
        assert_eq!(held.state, "held");
        assert_eq!(held.next_ms, None);
        assert_eq!(held.detail.as_deref(), Some("writer still running"));
    }
    #[test]
    fn an_idle_gap_resets_the_delay_without_replacing_the_accepted_request() {
        let mut db = database();
        apply(&mut db, &begin(Begin::Renew), 0);
        apply(&mut db, &begin(Begin::Reset), 400_000);
        apply(
            &mut db,
            &Change::Retry {
                target: "lead".into(),
                detail: "timeout".into(),
            },
            501_000,
        );
        apply(&mut db, &begin(Begin::Renew), 900_000);
        let renewed = Reads(db).startup_episode("lead").unwrap().unwrap();
        assert_eq!(
            (
                renewed.started_ms,
                renewed.deadline_ms,
                renewed.retries,
                renewed.state.as_str()
            ),
            (400_000, 1_200_000, 0, "active")
        );
    }
}
