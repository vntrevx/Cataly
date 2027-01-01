//! Recover answers from live and retired journals, settle joined requests and follow later turns.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use super::{Core, tag};
use crate::host::{Runtime, Status, inbox};
use crate::log;
use crate::omp::transcript::{self, Reply};
use crate::store::relay::{HandoffRow, OWED_WINDOW_MS, RelayWrite};
use crate::sys::{now_ms, secrets};

/// A work session has a day from inbox admission to take a category message into its journal.
const DESK_WAIT_MS: i64 = 24 * 60 * 60 * 1000;

/// Following the later turns of the newest answered request (DISC-OUT req. 21): the transcript is
/// read again only when it or the request changed.
#[derive(Debug, Default)]
pub(super) struct LaterTurns {
    /// The request ID, session file, its length and whether the session was idle at the last read.
    read: Option<(String, PathBuf, u64, bool)>,
    /// The request whose turns ended (an input followed), so it is not read for them again.
    ended: Option<String>,
    /// The later turn last refused by the outgoing checks, logged once.
    refused: Option<(String, usize)>,
}

/// Who answers handed-off requests with the final messages of its turns: Cataly, or a work session
/// a category hands its messages to (`answer_work`). Its answers are read from its session file
/// and posted as Cataly's are.
struct Answerer {
    /// Its inbox target: [`inbox::LEAD`] or the work session's key.
    target: String,
    file: Option<PathBuf>,
    /// Idle: a final message at the end of its file ended its turn.
    settled: bool,
    /// A turn runs or waits on a dialog.
    in_turn: bool,
    /// This runtime's end events identify the assistant message in the journal.
    tracked_ends: bool,
}

impl<T: Runtime> Core<T> {
    fn prefix(&self) -> String {
        format!("[{} ", self.name)
    }

    /// Reads finished answers from the session files of those who answer this relay's requests
    /// (Cataly, and on Discord each work session a category hands its messages to,
    /// [`Answerer`]) and stores them for posting. Only the lead's later turns are posted as
    /// continuations. Returns whether any original answers may need posting.
    /// `turn_over` is true when the lead's last turn ended and nothing started since,
    /// which the idle readback may not show yet. The first call of a run adds the done
    /// marks that a stop left owed on answers posted within the owed window.
    pub(super) async fn store_answers(self: &Arc<Self>, turn_over: bool) -> Result<bool, String> {
        let name = self.name;
        if self.legacy_progress.get().is_none() {
            let since = now_ms() - OWED_WINDOW_MS;
            let (owed, progress) = self
                .store
                .read(move |r| Ok((r.done_owed(name, since)?, r.pending_legacy_progress(name)?)))
                .await
                .map_err(|e| e.to_string())?;
            for h in owed {
                self.mark_done(&h.room, &h.message);
            }
            let _ = self.legacy_progress.set(progress);
        }
        let (open, newest) = self
            .store
            .read(move |r| {
                let mut open = r.answers_open(name)?;
                if name == crate::relay::discord::intake::NAME {
                    // A pinned route can wait behind the other room's turn for any length
                    // of time. Only an admitted request has an answer clock.
                    open.extend(r.work_answers_open(name, true)?);
                }
                Ok((open, r.answer_newest(name, inbox::LEAD)?))
            })
            .await
            .map_err(|e| e.to_string())?;
        let mut newest = newest.filter(|h| self.later().ended.as_deref() != Some(&h.request_id));
        let mut waiting: HashMap<&str, Vec<&HandoffRow>> = HashMap::new();
        let mut post = false;
        for h in &open {
            if h.answer == "posting" {
                post = true;
            } else {
                // A tag in the transcript can confirm a hand-off before the receipt does.
                waiting.entry(&h.target).or_default().push(h);
            }
        }
        if newest.is_some() {
            waiting.entry(inbox::LEAD).or_default();
        }
        self.reply_offsets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|key, _| waiting.contains_key(key.as_str()));
        // Lookups are kept while their request's answer is open.
        self.lookups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(room, m), _| open.iter().any(|h| h.room == *room && h.message == *m));
        for (target, requests) in waiting {
            let Some(answerer) = self.answerer(target, turn_over).await? else {
                continue;
            };
            let later = if target == inbox::LEAD {
                newest.take()
            } else {
                None
            };
            post |= self.store_answers_of(&answerer, &requests, later).await?;
        }
        Ok(post)
    }

    /// Don't consult a session at all for an empty round or a stored post.
    async fn answerer(&self, target: &str, turn_over: bool) -> Result<Option<Answerer>, String> {
        let lead = target == inbox::LEAD;
        let (snap, saved) = if lead {
            (self.lead.snapshot(), None)
        } else {
            let Some(rec) = self.lanes.answering(target).await? else {
                return Ok(None);
            };
            (self.lanes.snapshot(target), rec.session_file)
        };
        Ok(Some(Answerer {
            target: target.into(),
            file: snap
                .as_ref()
                .and_then(|s| s.session_file.clone())
                .or(saved)
                .map(PathBuf::from),
            settled: (lead && turn_over) || snap.as_ref().is_none_or(|s| s.status == Status::Idle),
            in_turn: snap.as_ref().is_some_and(|s| s.in_turn()),
            tracked_ends: !lead || snap.as_ref().is_some_and(|s| s.runtime == "headless"),
        }))
    }

    /// Whether this journal may have added parts to the outbox.
    async fn store_answers_of(
        self: &Arc<Self>,
        answerer: &Answerer,
        waiting: &[&HandoffRow],
        newest: Option<HandoffRow>,
    ) -> Result<bool, String> {
        let Some(file) = answerer.file.clone() else {
            if answerer.target != inbox::LEAD {
                for h in waiting {
                    self.settle_reply(h, Reply::NotFound, None).await?;
                }
            }
            return Ok(false);
        };
        let metadata = std::fs::metadata(&file).ok();
        let worked = last_work(answerer.in_turn, answerer.settled, metadata.as_ref());
        // The newest answered request's later turns: read again only when something changed.
        let length = metadata.map(|m| m.len());
        let settled = answerer.settled;
        let later = newest.filter(|h| {
            let seen = &self.later().read;
            !matches!((seen, length), (Some((m, f, l, s)), Some(length))
                if *m == h.request_id && *f == file && *l == length && *s == settled)
        });
        if waiting.is_empty() && later.is_none() {
            return Ok(false);
        }
        let tags = waiting
            .iter()
            .copied()
            .chain(later.as_ref())
            .map(|h| tag(self.name, &h.room, &h.message))
            .collect();
        let changes = self.store.boundary_changes();
        let bounds = self.answer_bounds(&file, answerer.tracked_ends).await?;
        let reading = Instant::now();
        let read = transcript::read_replies(
            file.clone(),
            tags,
            self.prefix(),
            settled,
            self.offsets_of(&answerer.target),
            bounds.clone(),
        )
        .await;
        self.answer_latency.read.record(reading.elapsed());
        // One unreadable work journal must not hold the other rooms' durable outboxes.
        let mut replies = match read {
            Ok(replies) => replies,
            Err(e) if answerer.target != inbox::LEAD => {
                log::warn(
                    "work replies not read",
                    &[("work", &answerer.target), ("error", &e)],
                );
                return Ok(false);
            }
            Err(e) => return Err(e.to_string()),
        };
        // A boundary may have been committed while reading entries from the next turn. Let
        // the next round read them together before it stores an answer.
        if changes() && self.answer_bounds(&file, answerer.tracked_ends).await? != bounds {
            return Ok(false);
        }
        if answerer.target == inbox::LEAD {
            self.archived_replies(
                &file,
                waiting
                    .iter()
                    .map(|h| (*h).clone())
                    .chain(later.iter().cloned())
                    .collect(),
                &mut replies,
            )
            .await?;
        }
        let post = replies.iter().any(|r| matches!(r, Reply::Answer { .. }));
        let later_reply = later.as_ref().and_then(|_| replies.pop());
        for (h, reply) in waiting.iter().zip(replies) {
            self.settle_reply(h, reply, worked).await?;
        }
        if let (Some(h), Some(reply)) = (later, later_reply) {
            self.later_turns(&h, reply).await?;
            if let Some(length) = length {
                self.later().read = Some((h.request_id, file, length, settled));
            }
        }
        Ok(post)
    }

    /// The persisted process and turn boundaries in `file` ([`transcript::replies`]).
    async fn answer_bounds(
        &self,
        file: &std::path::Path,
        tracked_ends: bool,
    ) -> Result<crate::store::lead::AnswerBounds, String> {
        let file = file.display().to_string();
        let mut bounds = self
            .store
            .answer_bounds(file)
            .await
            .map_err(|e| e.to_string())?;
        bounds.untracked_ends = !tracked_ends;
        Ok(bounds)
    }

    /// A rollover can bind the successor before a relay reads the previous turn's final answer.
    /// Look up that request's recorded delivery rather than searching unrelated conversations.
    async fn archived_replies(
        &self,
        current: &std::path::Path,
        rows: Vec<HandoffRow>,
        replies: &mut [Reply],
    ) -> Result<(), String> {
        if !replies
            .iter()
            .any(|r| matches!(r, Reply::NotFound | Reply::Pending))
        {
            return Ok(());
        }
        let (name, since) = (self.name, now_ms() - OWED_WINDOW_MS);
        let files = self
            .store
            .read(move |r| r.retired_answer_files(name, since))
            .await
            .map_err(|e| e.to_string())?;
        let mut groups: HashMap<&str, Vec<_>> = HashMap::new();
        for (row, reply) in rows
            .into_iter()
            .zip(replies)
            .filter(|(_, r)| matches!(r, Reply::NotFound | Reply::Pending))
        {
            if let Some(file) = files
                .get(&row.request_id)
                .filter(|file| std::path::Path::new(file) != current)
            {
                groups
                    .entry(file)
                    .or_default()
                    .push((tag(self.name, &row.room, &row.message), reply));
            }
        }
        for (file, group) in groups {
            let tags = group.iter().map(|(key, _)| key.clone()).collect();
            let tracked_ends = self
                .lead
                .snapshot()
                .is_some_and(|s| s.runtime == "headless");
            let bounds = self
                .answer_bounds(std::path::Path::new(file), tracked_ends)
                .await?;
            let offsets = Arc::new(Mutex::new(transcript::ReplyOffsets::default()));
            let archived = transcript::read_replies(
                file.into(),
                tags,
                self.prefix(),
                true,
                offsets.clone(),
                bounds,
            )
            .await;
            match archived {
                Ok(archived) => {
                    for ((key, reply), mut found) in group.into_iter().zip(archived) {
                        if matches!(found, Reply::Joined) {
                            let from = offsets.lock().unwrap_or_else(PoisonError::into_inner);
                            let into = self.offsets_of(inbox::LEAD);
                            let mut into = into.lock().unwrap_or_else(PoisonError::into_inner);
                            into.copy_joined(&from, &key);
                        }
                        if let Reply::Answer { open, .. } = &mut found {
                            *open = false;
                        }
                        if !matches!(found, Reply::NotFound | Reply::Pending) {
                            *reply = found;
                        }
                    }
                }
                Err(error) => log::warn(
                    "archived lead answer could not be read",
                    &[("error", &error)],
                ),
            }
        }
        Ok(())
    }

    /// A joined request waits for the final post, not merely a transcript entry. A missing
    /// or abandoned target without a pending final leaves the earlier request unanswered.
    async fn settle_joined(self: &Arc<Self>, h: &HandoffRow) -> Result<bool, String> {
        let key = tag(self.name, &h.room, &h.message);
        let target = {
            let offsets = self.offsets_of(&h.target);
            let guard = offsets.lock().unwrap_or_else(PoisonError::into_inner);
            guard.joined_target(&key).map(str::to_string)
        };
        let prefix = self.prefix();
        let Some((room, message)) = target
            .as_deref()
            .and_then(|tag| tag.strip_prefix(prefix.as_str()))
            .and_then(|tag| tag.strip_suffix(']'))
            .and_then(|tag| tag.split_once('/'))
        else {
            return Ok(false);
        };
        let (name, target) = (self.name, h.target.clone());
        let (room, message) = (room.to_string(), message.to_string());
        let status = self
            .store
            .read(move |r| r.joined_answer(name, &room, &message, &target))
            .await
            .map_err(|e| e.to_string())?;
        if status == Some(true) {
            self.store
                .relay(RelayWrite::Answer {
                    relay: self.name.into(),
                    room: h.room.clone(),
                    message: h.message.clone(),
                    answer: "posted".into(),
                })
                .await
                .map_err(|e| e.to_string())?;
            self.mark_done(&h.room, &h.message);
        }
        Ok(status.is_some())
    }

    /// Stores what one read found for `h`, a request to the lead. With no answer it stops waiting
    /// only once both its hand-off and the lead's last work (`worked`) are older than the owed
    /// window: while a turn runs, an unfinished turn (`Pending`) and a request still queued behind
    /// it (`NotFound`) keep waiting, and a request queued behind it keeps the window after the turn
    /// ends to reach the transcript (DISC-OUT req. 21-22). A request a later one joined in its turn
    /// is answered by that turn's final message, posted as the later one's reply: it is settled as
    /// posted with its done mark, so nothing reminds the lead of it.
    async fn settle_reply(
        self: &Arc<Self>,
        h: &HandoffRow,
        reply: Reply,
        worked: Option<i64>,
    ) -> Result<(), String> {
        match reply {
            Reply::Answer { text, more, .. } => match self.relay.parts(&secrets::mask(&text)) {
                Ok(parts) => {
                    self.store_first_answer(h, parts, &text, None, None).await?;
                    if h.target == inbox::LEAD {
                        self.store_later(h, &more).await?;
                    }
                }
                Err(why) => {
                    log::warn(
                        "answer not posted",
                        &[("message", &h.message), ("reason", &why)],
                    );
                    self.store
                        .relay(RelayWrite::Answer {
                            relay: self.name.into(),
                            room: h.room.clone(),
                            message: h.message.clone(),
                            answer: "abandoned".into(),
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                }
            },
            Reply::Joined if self.settle_joined(h).await? => {}
            // With the lead idle that long, `Pending` is a turn that ended without an answer and
            // `NotFound` a request that never reached this transcript (another session file, or
            // outside the part read): neither waits on work still running. A request handed for an
            // `answer` call (21a) takes no turn text, also when the lead now runs with "final".
            // A cut ends that turn immediately, not a commitment the lead already reported.
            Reply::Cut | Reply::Joined | Reply::NotFound | Reply::Pending | Reply::Tool => {
                let expired = if matches!(reply, Reply::Cut) {
                    true
                } else if h.target != inbox::LEAD && matches!(reply, Reply::NotFound) {
                    now_ms() - h.created_ms > DESK_WAIT_MS
                } else {
                    let since = worked.map_or(h.created_ms, |w| w.max(h.created_ms));
                    now_ms() - since > OWED_WINDOW_MS
                };
                if !expired {
                    return Ok(());
                }
                if h.target == inbox::LEAD {
                    let (name, room, message) = (self.name, h.room.clone(), h.message.clone());
                    if self
                        .store
                        .read(move |r| r.has_progress(name, &room, &message))
                        .await
                        .map_err(|e| e.to_string())?
                    {
                        return Ok(());
                    }
                }
                self.store
                    .relay(RelayWrite::Answer {
                        relay: self.name.into(),
                        room: h.room.clone(),
                        message: h.message.clone(),
                        answer: "abandoned".into(),
                    })
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    fn later(&self) -> MutexGuard<'_, LaterTurns> {
        self.later.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The request positions kept for the answerer `target`.
    fn offsets_of(&self, target: &str) -> Arc<Mutex<transcript::ReplyOffsets>> {
        let mut offsets = self
            .reply_offsets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(offsets.entry(target.to_string()).or_default())
    }

    /// Follows the newest answered request: its later turns not stored yet are stored, until an
    /// input ends them or the request leaves the session file. A turn still running after the
    /// answer (`Pending`: its final message not written yet) ends nothing.
    async fn later_turns(&self, h: &HandoffRow, reply: Reply) -> Result<(), String> {
        let ended = match reply {
            Reply::Answer { more, open, .. } => {
                self.store_later(h, &more).await?;
                !open
            }
            Reply::Pending => false,
            // A request handed for an `answer` call (21a) has no later turns to post.
            Reply::NotFound | Reply::Joined | Reply::Tool | Reply::Cut => true,
        };
        if ended {
            self.later().ended = Some(h.request_id.clone());
        }
        Ok(())
    }

    /// Stores the final text of each later turn of `h` (DISC-OUT req. 21) not stored yet, as its
    /// own parts after those already stored: posted after the answer where it went, never as the
    /// reply, settling nothing. A turn the outgoing checks refuse is skipped.
    async fn store_later(&self, h: &HandoffRow, more: &[String]) -> Result<(), String> {
        if more.is_empty() {
            return Ok(());
        }
        let stored = self.parts_of(&h.room, &h.message).await?;
        let (Some(last), Some(done)) = (stored.last(), stored.iter().map(|p| p.turn).max()) else {
            return Ok(());
        };
        let mut start = last.idx + 1;
        let done = usize::try_from(done).unwrap_or(usize::MAX);
        for (turn, text) in (1..).zip(more).skip(done) {
            let split = match self.relay.parts(&secrets::mask(text)) {
                Ok(split) => split,
                Err(why) => {
                    let mut later = self.later();
                    if !matches!(&later.refused, Some((m, t)) if *m == h.request_id && *t == turn) {
                        log::warn(
                            "later turn not posted",
                            &[("message", &h.message), ("turn", &turn), ("reason", &why)],
                        );
                        later.refused = Some((h.request_id.clone(), turn));
                    }
                    continue;
                }
            };
            let parts = (start..)
                .zip(split)
                .map(|(idx, p)| {
                    let idx = usize::try_from(idx).unwrap_or(usize::MAX);
                    (
                        self.relay.nonce(&h.room, &h.message, idx),
                        p.text,
                        p.newline_after,
                    )
                })
                .collect::<Vec<_>>();
            let count = i64::try_from(parts.len()).unwrap_or(i64::MAX);
            self.store
                .relay(RelayWrite::Continue {
                    recall: self.recall(format!("{}:answer:{turn}", h.message), text),
                    relay: self.name.into(),
                    room: h.room.clone(),
                    source: h.message.clone(),
                    turn: i64::try_from(turn).unwrap_or(i64::MAX),
                    start,
                    parts,
                })
                .await
                .map_err(|e| e.to_string())?;
            start = start.saturating_add(count);
        }
        Ok(())
    }
}

/// When an answerer last worked (ms): now while its turn runs or waits on a dialog (`in_turn`),
/// else the last write to its session file, which ended its last turn. Nothing is kept, so a
/// restart neither loses the time nor gives an untouched transcript a fresh window.
fn last_work(in_turn: bool, settled: bool, file: Option<&std::fs::Metadata>) -> Option<i64> {
    if !settled && in_turn {
        return Some(now_ms());
    }
    file.and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|t| i64::try_from(t.as_millis()).ok())
}
