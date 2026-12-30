//! Unknown owner rooms (DISC-IN req. 10). Keep only IDs on disk until Discord proves
//! the parent. A later live pass or history read must not overtake that proof.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;

use super::{
    CATCH_UP_BACKOFF, Intake, LOOKUPS_MAX, NAME, PARENTS_MAX, RelayWrite, Runtime, Snowflake, Stop,
    id, log,
};
use crate::sys::backoff::Backoff;

mod resolve;

type Key = (Snowflake, Snowflake);

// Keep at most one Gateway frame's worth of original text across *all* lookups.
// Beyond this, use the same ID-only recovery as after a restart.
const LIVE_BYTES: usize = 1024 * 1024;

struct Candidate {
    parents: Vec<String>,
    // Prefer the original Gateway message even when history lags or the owner edits it.
    live: Option<Arc<str>>,
    retry_at: Instant,
    backoff: Backoff,
    refusals: u8,
    // A failed state write retries that commit, not the Discord operation.
    stage: Stage,
}

#[derive(Clone, Copy)]
enum Stage {
    Save,
    Lookup,
    /// The prefix was merged in this revision. A rejected key cannot pass it until it drains.
    Pass(u64),
    Retire,
}

impl Candidate {
    fn new(parents: Vec<String>, live: Option<Arc<str>>) -> Self {
        Self {
            parents,
            live,
            retry_at: Instant::now(),
            backoff: CATCH_UP_BACKOFF,
            refusals: 0,
            stage: Stage::Lookup,
        }
    }
}

#[derive(Default)]
pub(super) struct Pending(BTreeMap<Key, Candidate>);

impl Pending {
    pub(super) fn has_original(&self, room: Snowflake, message: Snowflake) -> bool {
        self.0
            .get(&(room, message))
            .is_some_and(|entry| entry.live.is_some())
    }

    pub(super) fn contains(&self, room: Snowflake) -> bool {
        self.first(room).is_some()
    }

    fn oldest(&self, room: Snowflake) -> Option<(Snowflake, Stage)> {
        self.0
            .iter()
            .find(|((r, _), _)| *r == room)
            .map(|((_, id), entry)| (*id, entry.stage))
    }

    pub(super) fn first(&self, room: Snowflake) -> Option<Snowflake> {
        self.oldest(room).map(|(id, _)| id)
    }

    pub(super) fn drain_before(
        &self,
        room: Snowflake,
        history: Option<i64>,
        snapshot: u64,
    ) -> Option<i64> {
        let Some((first, stage)) = self.oldest(room) else {
            return history;
        };
        // A pending key can only narrow an outstanding read, except when its own
        // history has merged the prefix and passing the key needs that prefix to drain.
        Some(match stage {
            Stage::Pass(merged) if merged <= snapshot => first.seq(),
            _ => history.map_or(first.seq(), |before| before.min(first.seq())),
        })
    }

    pub(super) fn discovered(&mut self, room: Snowflake) -> bool {
        if let Some((_, entry)) = self.0.iter_mut().find(|((r, _), _)| *r == room) {
            entry.retry_at = Instant::now();
            return true;
        }
        false
    }

    /// Only the oldest message in each room is eligible. A failing room yields to others.
    fn next(&self) -> Option<(Key, Instant, Stage)> {
        let mut prev = None;
        self.0
            .iter()
            .filter(|((room, _), _)| prev.replace(*room) != Some(*room))
            .min_by_key(|(_, entry)| entry.retry_at)
            .map(|(&key, entry)| (key, entry.retry_at, entry.stage))
    }
}

impl<T: Runtime> Intake<T> {
    pub(super) async fn restore_lookups(&self) -> Result<(), Stop> {
        let Some(doc) = self
            .store
            .read(|r| r.relay_state(NAME))
            .await
            .map_err(|e| Stop::Retry(e.to_string()))?
        else {
            return Ok(());
        };
        let rows: Vec<(String, String, Vec<String>)> = serde_json::from_str(&doc)
            .map_err(|_| Stop::Fatal("invalid pending Discord thread lookups".into()))?;
        if rows.len() > LOOKUPS_MAX || rows.iter().any(|(_, _, p)| p.len() > PARENTS_MAX) {
            return Err(Stop::Fatal(
                "too many pending Discord thread lookups".into(),
            ));
        }
        let mut scope = self.scope();
        for (room, message, parents) in rows {
            let key = (
                id(&room).map_err(Stop::Fatal)?,
                id(&message).map_err(Stop::Fatal)?,
            );
            scope.pending.0.insert(key, Candidate::new(parents, None));
        }
        Ok(())
    }

    /// Publish a removal only after committing it. Until then, a pass or history
    /// read must still see the pending key, even if the queue already has a copy.
    async fn save_lookups(&self, remove: Option<Key>) -> Result<(), String> {
        let doc = {
            let scope = self.scope();
            let rows: Vec<_> = scope
                .pending
                .0
                .iter()
                .filter(|(key, _)| Some(**key) != remove)
                .map(|((r, m), entry)| (r.to_string(), m.to_string(), &entry.parents))
                .collect();
            serde_json::to_string(&rows).map_err(|e| e.to_string())?
        };
        self.write(RelayWrite::State {
            relay: NAME.into(),
            doc,
        })
        .await
        .map(drop)
    }

    pub(super) async fn defer_lookup(&self, room: Snowflake, message: Snowflake, raw: &Value) {
        let watch = self.in_force();
        // An explicitly watched but unavailable channel has its own recovery boundary.
        if !watch.follow_threads || watch.channels.contains(&room) {
            return;
        }
        let key = (room, message);
        let _admission = self.admission.lock().await;
        {
            let mut scope = self.scope();
            let pending = &mut scope.pending.0;
            if pending.contains_key(&key) {
                return;
            }
            if pending.len() >= LOOKUPS_MAX {
                drop(scope);
                self.lookup_error(key, "too many pending thread lookups; not queued");
                return;
            }
            let used: usize = pending
                .values()
                .filter_map(|e| e.live.as_ref())
                .map(|s| s.len())
                .sum();
            let raw = raw.to_string();
            let live = (used.saturating_add(raw.len()) <= LIVE_BYTES).then(|| raw.into());
            let parents = watch.channels.iter().map(ToString::to_string).collect();
            pending.insert(key, Candidate::new(parents, live));
        }
        if let Err(why) = self.save_lookups(None).await {
            if let Some(entry) = self.scope().pending.0.get_mut(&key) {
                entry.stage = Stage::Save;
            }
            self.postpone_lookup(key, &format!("thread lookup not saved; retrying: {why}"));
        }
        self.lookup_changed.notify_one();
    }

    fn lookup_error(&self, (room, message): Key, reason: &str) {
        log::warn(
            "Discord thread lookup",
            &[("room", &room), ("message", &message), ("reason", &reason)],
        );
        self.shared
            .set(|h| h.last_error = Some(format!("thread {room}, message {message}: {reason}")));
    }

    fn postpone_lookup(&self, key: Key, why: &str) {
        self.lookup_error(key, why);
        if let Some(entry) = self.scope().pending.0.get_mut(&key) {
            entry.retry_at = Instant::now() + entry.backoff.next_delay();
        }
    }

    async fn process_lookup(&self, key: Key, stage: Stage) -> Result<(), String> {
        if matches!(stage, Stage::Save) {
            let _admission = self.admission.lock().await;
            self.save_lookups(None).await?;
            if let Some(entry) = self.scope().pending.0.get_mut(&key) {
                entry.stage = Stage::Lookup;
            }
        }
        match stage {
            Stage::Lookup | Stage::Save => self.resolve(key).await?,
            Stage::Pass(_) => self.pass_rejected(key).await?,
            Stage::Retire => {}
        }
        if let Some(entry) = self.scope().pending.0.get_mut(&key) {
            entry.stage = Stage::Retire;
        }
        let _admission = self.admission.lock().await;
        self.save_lookups(Some(key)).await?;
        self.scope().pending.0.remove(&key);
        self.wake.notify_one();
        Ok(())
    }

    /// One lookup at a time, cancelled with this intake. Never run REST in Gateway dispatch
    /// or hold the admission lock while waiting for Discord.
    pub(super) async fn resolve_threads(&self) -> std::convert::Infallible {
        loop {
            let next = {
                let _admission = self.admission.lock().await;
                self.scope().pending.next()
            };
            let Some((key, due, stage)) = next else {
                self.lookup_changed.notified().await;
                continue;
            };
            if due > Instant::now() {
                tokio::select! {
                    () = self.lookup_changed.notified() => continue,
                    () = tokio::time::sleep_until(due.into()) => {}
                }
            }
            if let Err(reason) = self.process_lookup(key, stage).await {
                self.postpone_lookup(key, &reason);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Scope;
    use super::*;

    #[test]
    fn only_a_live_original_can_cross_the_first_snapshot() {
        let room = Snowflake::parse("700000000000000007").unwrap();
        let message = Snowflake::parse("800000000000000003").unwrap();
        let key = (room, message);
        for bits in (0..32).chain((0..32).rev()) {
            let mut scope = Scope::default();
            let first = bits & 1 != 0;
            let restarted = bits & 2 != 0;
            let direct = bits & 4 != 0;
            let pending = bits & 8 != 0;
            let original = bits & 16 != 0;
            if pending {
                let raw = original.then(|| Arc::from("original"));
                scope.pending.0.insert(key, Candidate::new(vec![], raw));
            }
            for offset in [-1, 0, 1] {
                if first && !restarted {
                    scope.snapshot(room, room, 1..=message.seq() + offset);
                }
                let expected = match (first, restarted, direct, pending, original) {
                    (true, false, true, _, _) | (true, false, false, true, true) => offset >= 0,
                    _ => false,
                };
                assert_eq!(scope.in_snapshot(room, message, direct), expected);
                if first && !restarted {
                    let starter = message.seq() + offset;
                    scope.snapshot(room, room, starter..=starter);
                }
                assert_eq!(
                    scope.in_snapshot(room, message, direct),
                    expected && offset == 0
                );
            }
        }
    }

    #[test]
    fn only_a_merged_prefix_drains_through_a_renewed_read() {
        let mut scope = Scope::default();
        let room = Snowflake::parse("700000000000000007").unwrap();
        let parent = Snowflake::parse("600000000000000001").unwrap();
        let earlier = Snowflake::parse("800000000000000001").unwrap();
        let pending = Snowflake::parse("800000000000000003").unwrap();
        let key = (room, pending);
        scope.threads.insert(room, parent);
        scope.fence_scope();
        scope.overflow(room, Some(parent), earlier, true);
        assert_eq!(scope.drain_before(room, scope.revision), Some(0));

        scope
            .pending
            .0
            .insert(key, Candidate::new(Vec::new(), None));
        let snapshot = scope.revision;
        scope.overflow(room, Some(parent), earlier, false);
        assert_eq!(scope.drain_before(room, snapshot), Some(0));
        assert_eq!(
            scope.drain_before(room, scope.revision),
            Some(earlier.seq())
        );

        let snapshot = scope.revision;
        let merged = scope.next_revision();
        scope.pending.0.get_mut(&key).unwrap().stage = Stage::Pass(merged);
        assert_eq!(scope.drain_before(room, snapshot), Some(earlier.seq()));
        scope.fence_scope();
        assert_eq!(
            scope.drain_before(room, scope.revision),
            Some(pending.seq())
        );
    }
}
