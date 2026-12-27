//! Work thread creation and its write-ahead journal (DISC-OUT req. 53-57).

use tokio::sync::OwnedMutexGuard;

use super::{Lanes, NewThread, Posted, TURN_WAIT, record, turn_lock};
use crate::host::Runtime;
use crate::store::lanes::{JournalRow, LaneDone, LaneWrite};

#[derive(Clone, Copy)]
pub(super) enum ThreadStart<'a> {
    Message(&'a str),
    /// Only constructed after Discord has accepted the owner's command callback.
    Command(&'a str),
}

impl<R: Runtime> Lanes<R> {
    pub(super) fn thread_source(source: &str) -> Result<(&str, &str), String> {
        source
            .strip_prefix("discord:")
            .and_then(|r| r.split_once('/'))
            .filter(|(r, m)| record::origin_ok(&format!("discord:{r}/{m}")))
            .ok_or_else(|| "thread_from must be discord:<room>/<message>".into())
    }

    /// The thread journal's entry for `source`.
    pub(super) async fn journal(&self, source: &str) -> Result<Option<JournalRow>, String> {
        let src = source.to_string();
        self.env
            .store
            .read(move |r| r.journal(&src))
            .await
            .map_err(|e| e.to_string())
    }

    /// A thread for the lane from the owner's message, journaled before the request (DISC-OUT
    /// req. 53-57). Discord gives a message one thread: once another lane's thread from it is
    /// confirmed, this lane's thread is a thread of its own beside the message, journaled under
    /// `<source>#<key>` (req. 55).
    pub(super) async fn start_thread(
        &self,
        key: &str,
        title: &str,
        start: ThreadStart<'_>,
    ) -> Result<String, String> {
        let (ThreadStart::Message(source) | ThreadStart::Command(source)) = start;
        let (room, message) = Self::thread_source(source)?;
        let fingerprint = crate::config::sha256_hex(format!("create:{room}:{title}").as_bytes());
        // Only the first creation owns the message. A waiter reads its durable result,
        // not a live creator's pending row. After cancellation or restart a remaining
        // pending row is uncertainty, never permission to retry.
        let lock = turn_lock(&self.thread_starts, source);
        let guard = tokio::time::timeout(TURN_WAIT, lock.lock_owned())
            .await
            .map_err(|_| format!("busy: thread creation for {source} is still in progress"))?;
        let first = self.journal(source).await?;
        // Siblings have separate journal keys; none waits for another's Discord calls.
        let creating = first.is_none().then_some(guard);
        let alone = first
            .as_ref()
            .is_some_and(|j| j.state == "confirmed" && j.thread.is_some() && j.lane != key);
        let entry = if alone {
            format!("{source}#{key}")
        } else {
            source.to_string()
        };
        let k = key.to_string();
        if let Some(other) = self
            .env
            .store
            .read(move |r| r.journal_of_lane(&k))
            .await
            .map_err(|e| e.to_string())?
            && other != entry
        {
            return Err("this work session already has a thread creation".into());
        }
        let earlier = if alone {
            self.journal(&entry).await?
        } else {
            first
        };
        if let Some(j) = earlier {
            return match (j.state.as_str(), j.thread) {
                ("confirmed", Some(t)) if j.operation == fingerprint && j.lane == key => Ok(format!("discord:{t}")),
                ("created", Some(t)) if j.operation == fingerprint && j.lane == key => Err(Self::unlinked_thread(&t, "the source link was not confirmed")),
                _ => Err("a thread creation for this message is pending or differs; nothing was recreated".into()),
            };
        }
        let journal = |state: &str, thread: Option<String>| LaneWrite::Journal {
            source: entry.clone(),
            lane: key.to_string(),
            parent: room.to_string(),
            operation: fingerprint.clone(),
            state: state.to_string(),
            thread,
        };
        self.write_thread_journal(journal("pending", None)).await?;
        let cut: String = title.chars().take(100).collect();
        let message = matches!(start, ThreadStart::Message(_)).then_some(message);
        match self.env.threads.create(room, message, &cut, alone).await {
            Ok(thread) => self.finish_thread(thread, journal, creating).await,
            Err((false, why)) => {
                self.write_thread_journal(LaneWrite::JournalDrop { source: entry })
                    .await
                    .map_err(|e| {
                        format!("thread not created: {why}; clearing its pending entry failed: {e}")
                    })?;
                Err(format!("thread not created: {why}"))
            }
            Err((true, why)) => Err(format!("thread creation uncertain, left pending: {why}")),
        }
    }

    /// Make the acknowledged ID durable before the membership or source link request.
    async fn finish_thread(
        &self,
        NewThread {
            id,
            opener,
            add_owner,
        }: NewThread,
        journal: impl Fn(&str, Option<String>) -> LaneWrite,
        creating: Option<OwnedMutexGuard<()>>,
    ) -> Result<String, String> {
        let state = if opener.is_some() {
            "created"
        } else {
            "confirmed"
        };
        self.write_thread_journal(journal(state, Some(id.clone())))
            .await
            .map_err(|e| format!("Discord created thread {id}; recording it failed: {e}"))?;
        if opener.is_none() {
            drop(creating);
        }
        if let Some(add_owner) = add_owner {
            add_owner.await;
        }
        if let Some(link) = opener {
            let seed = format!("link:{id}");
            let posted = match self.env.threads.post(&id, &link, &seed, &[]).await {
                Posted::Confirmed => self
                    .write_thread_journal(journal("confirmed", Some(id.clone())))
                    .await
                    .map_err(|e| format!("recording the confirmed source link failed: {e}")),
                Posted::Rejected(why) => Err(format!("source link rejected: {why}")),
                Posted::Uncertain(why) => Err(format!("source link uncertain: {why}")),
            };
            posted.map_err(|why| Self::unlinked_thread(&id, &why))?;
        }
        Ok(format!("discord:{id}"))
    }

    async fn write_thread_journal(&self, write: LaneWrite) -> Result<(), String> {
        match self
            .env
            .store
            .lanes(write)
            .await
            .map_err(|e| e.to_string())?
        {
            LaneDone::Refused(why) => Err(why),
            _ => Ok(()),
        }
    }

    fn unlinked_thread(id: &str, why: &str) -> String {
        format!(
            "Discord created thread {id}, but the work session was not opened: {why}. \
             Check the thread and add the source link if missing, then open with \
             thread=\"discord:{id}\" and the original message as origin, without thread_from or kickoff."
        )
    }
}
