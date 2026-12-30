//! Prove the current thread scope before reading a message or making a queue entry.

use super::super::{
    Gate, HistoryError, Intake, LOOKUP_TIMEOUT, LOOKUPS_MAX, NAME, RelayWrite, Runtime, Snowflake,
    now_ms, str_field, types,
};
use super::{Key, Stage};
use crate::relay::discord::channel_kind;
use twilight_model::channel::ChannelType;

impl<T: Runtime> Intake<T> {
    /// A new thread can briefly return 403 or 404. Don't make that a negative cache
    /// entry, and don't fill the pending set forever with deleted or private rooms.
    fn refused(&self, key: Key) -> Result<(), &'static str> {
        if let Some(entry) = self.scope().pending.0.get_mut(&key) {
            entry.refusals = entry.refusals.saturating_add(1);
            if entry.refusals < 3 {
                return Err("thread or message not readable; retrying");
            }
        }
        self.lookup_error(
            key,
            "not queued; check View Channel and Read Message History, then resend",
        );
        Ok(())
    }

    async fn parent(&self, key: Key) -> Result<Option<Snowflake>, &'static str> {
        let (room, _) = key;
        {
            let mut scope = self.scope();
            if let Some(&parent) = scope.threads.get(&room) {
                return Ok(Some(parent));
            }
            if let Some(index) = scope.lookups.iter().position(|(r, _)| *r == room)
                && let Some(hit) = scope.lookups.remove(index)
            {
                scope.lookups.push_back(hit);
                return Ok(hit.1);
            }
        }
        let parent = match tokio::time::timeout(LOOKUP_TIMEOUT, self.rest.channel(room)).await {
            Ok(Ok(info)) if str_field(&info, "id").and_then(Snowflake::parse) == Some(room) => {
                match channel_kind(&info) {
                    Some(kind) if kind.is_thread() => Some(
                        str_field(&info, "parent_id")
                            .and_then(Snowflake::parse)
                            .ok_or("thread has no parent; retrying")?,
                    ),
                    Some(_) => None,
                    None => return Err("channel has no type; retrying"),
                }
            }
            Ok(Err(e)) if e.closed() || e.status == Some(404) => {
                self.refused(key)?;
                return Ok(None);
            }
            _ => return Err("thread lookup failed or timed out; retrying"),
        };
        let mut scope = self.scope();
        if scope.lookups.len() >= LOOKUPS_MAX {
            scope.lookups.pop_front();
        }
        scope.lookups.push_back((room, parent));
        Ok(parent)
    }

    fn authorized(&self, key: Key, parent: Snowflake) -> Result<bool, &'static str> {
        let (_, message) = key;
        let config = self.in_force();
        let scope = self.scope();
        if !config.follow_threads
            || !config.channels.contains(&parent)
            || !scope
                .pending
                .0
                .get(&key)
                .is_some_and(|e| e.parents.contains(&parent.to_string()))
        {
            return Ok(false);
        }
        // Config publication precedes the watch probe. As for queued messages,
        // absence while still configured is not evidence that the parent left scope.
        let Some(p) = scope.listed.get(&parent) else {
            return Err("watched parent unavailable; retrying");
        };
        Ok((p.forum()
            || matches!(
                p.kind,
                ChannelType::GuildText | ChannelType::GuildAnnouncement
            ))
            && p.added_after.is_none_or(|at| message.seq() > at))
    }

    async fn admitted(&self, (room, message): Key) -> Result<bool, String> {
        self.store
            .read(move |r| r.admitted(NAME, &room.to_string(), &message.to_string(), message.seq()))
            .await
            .map_err(|e| e.to_string())
    }

    /// The exact GET is the only copy that can replace a lost original. Once it
    /// fails verification, pass that key before releasing it to ordinary history.
    async fn reject(&self, key: Key, reason: &str) -> Result<(), String> {
        self.lookup_error(key, reason);
        {
            let mut scope = self.scope();
            let merged = scope.next_revision();
            if let Some(entry) = scope.pending.0.get_mut(&key) {
                entry.stage = Stage::Pass(merged);
            }
        }
        self.pass_rejected(key).await
    }

    pub(super) async fn pass_rejected(&self, key: Key) -> Result<(), String> {
        self.write(RelayWrite::Pass {
            relay: NAME.into(),
            room: key.0.to_string(),
            seq: key.1.seq(),
        })
        .await?;
        if !self.admitted(key).await? {
            // An older owner in the merged prefix has not finished yet.
            self.wake.notify_one();
            return Err("not queued; waiting for earlier messages".into());
        }
        Ok(())
    }

    pub(super) async fn resolve(&self, key: Key) -> Result<(), String> {
        let (room, message) = key;
        if !self.settings().follow_threads {
            return Ok(());
        }
        if self.admitted(key).await? && !self.scope().in_snapshot(room, message, false) {
            return Ok(());
        }
        let Some(parent) = self.parent(key).await? else {
            return Ok(());
        };
        if !self.authorized(key, parent)? {
            return Ok(());
        }
        match self.read_room(room, Some(parent), Some(message)).await {
            Ok(true) => {}
            Ok(false) => return Err("earlier thread messages still pending; retrying".into()),
            Err(HistoryError::Rest(e)) if e.closed() || e.status == Some(404) => {
                return self.refused(key).map_err(String::from);
            }
            Err(HistoryError::Rest(e)) => return Err(format!("thread history: {e}; retrying")),
            Err(HistoryError::Store(e)) => return Err(e),
            Err(HistoryError::InvalidOrder) => {
                return Err("thread history was not in descending order".into());
            }
        }
        let mark = room.seq().max(Snowflake::at_ms(self.started_ms));
        self.write(RelayWrite::Baseline {
            relay: NAME.into(),
            room: room.to_string(),
            position: mark.min(message.seq() - 1),
            parent: Some(parent.to_string()),
        })
        .await?;
        let live = self
            .scope()
            .pending
            .0
            .get(&key)
            .and_then(|entry| entry.live.clone());
        let raw = if let Some(raw) = live {
            serde_json::from_str(&raw).map_err(|_| "invalid live message; retrying")?
        } else {
            match tokio::time::timeout(LOOKUP_TIMEOUT, self.rest.message(room, message)).await {
                Ok(Ok(raw))
                    if raw
                        .get("edited_timestamp")
                        .is_none_or(serde_json::Value::is_null) =>
                {
                    raw
                }
                Ok(Ok(_)) => {
                    return self
                        .reject(key, "message edited before recovery; not queued")
                        .await;
                }
                Ok(Err(e)) if e.closed() || e.unknown_message() => {
                    return self.refused(key).map_err(String::from);
                }
                _ => return Err("message recovery failed or timed out; retrying".into()),
            }
        };
        if types::ids(&raw) != Some((message, room))
            || types::gate(&raw, &self.owners) != Gate::Owner
        {
            return self
                .reject(key, "owner message could not be verified; not queued")
                .await;
        }
        // A reload may have removed the parent while the message or baseline was in flight.
        if !self.authorized(key, parent)? {
            return Ok(());
        }
        self.scope().follow_thread(room, parent);
        if !self.take(&raw, room, Some(parent), None).await {
            return Err("thread message not queued; retrying".into());
        }
        self.shared.set(|h| h.last_event_ms = Some(now_ms()));
        Ok(())
    }
}
