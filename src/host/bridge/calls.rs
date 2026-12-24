//! The tool calls a session's bridge forwarded in this hub run (EXT req. 18), by tool call ID:
//! running ones and the answers of finished ones. A call ID seen again gets the first call's
//! answer while retained, and never runs twice during this hub run.
//!
//! Recent answers stay in memory. Older answers move to a private temporary SQLite database,
//! sealed under a per-run key. Lead and lanes have separate rolling answer budgets. Eviction
//! drops the payload but keeps the digest of caller + ID on disk: expired is not unseen.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::digest::{Context, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension};
use tokio::sync::{oneshot, watch};

use crate::sys::now_ms;

/// Finished calls whose answers stay in memory per side; beyond half of it, the oldest move to
/// the archive.
const KEPT: usize = 256;
/// Answer bytes those calls hold at most per side.
const KEPT_BYTES: usize = 8 << 20;
/// Calls running at once per side; a call beyond them is refused.
const RUNNING: usize = 256;
/// Maximum retained answers and sealed bytes per side, excluding the digest index.
const ARCHIVED: usize = 1 << 17;
const ARCHIVED_BYTES: usize = 128 << 20;
/// Answers sent to the archive at once.
const SPILL: usize = 64;
/// Archive jobs waiting at most: answers being written and archived answers being read.
const QUEUE: usize = 1024;

/// Whose call it is. A lookup sees only the calls of its own side: Cataly's calls, or one work
/// session connection's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Caller {
    Lead,
    Lane(String),
}

impl Caller {
    fn is_lane(&self) -> bool {
        matches!(self, Self::Lane(_))
    }
}

/// A finished call's answer, as the bridge was or would have been given it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Answer {
    pub(crate) text: String,
    pub(crate) error: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum State {
    Running,
    Done(Answer),
    /// The call's task ended without an answer (it panicked; the hub went on).
    Lost,
}

/// Where one call stands, as [`Seen::wait`] read it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Done(Answer),
    Running,
    Lost,
}

struct Call {
    serial: u64,
    caller: Caller,
    id: String,
    op: String,
    started_ms: i64,
    state: watch::Sender<State>,
    saving: Option<u32>,
}

impl Call {
    fn finished(&self) -> bool {
        *self.state.borrow() != State::Running
    }

    fn bytes(&self) -> usize {
        let text = match &*self.state.borrow() {
            State::Done(answer) => answer.text.len(),
            State::Running | State::Lost => 0,
        };
        text + self.op.len() + self.id.len()
    }
}

#[derive(Default)]
struct Hot {
    calls: VecDeque<Call>,
    next: u64,
    /// Number of writes queued. Also the generation for a negative archive lookup.
    tickets: u32,
    archive: Option<SyncSender<Job>>,
}

#[derive(Default)]
struct Shared {
    hot: Mutex<Hot>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Hot> {
        self.hot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The archive confirmed or failed one write: a confirmed call leaves memory for the index.
    fn saved(&self, ticket: u32, saved: Result<(), String>) {
        let mut hot = self.lock();
        if let Some((at, call)) = hot
            .calls
            .iter_mut()
            .enumerate()
            .find(|(_, c)| c.saving == Some(ticket))
        {
            match saved {
                Ok(()) => {
                    hot.calls.remove(at);
                }
                Err(why) => {
                    // Keep the original answer live. A later spill uses a new ticket.
                    call.saving = None;
                    drop(hot);
                    crate::log::warn("tool answer kept in memory", &[("reason", &why)]);
                }
            }
        }
    }
}

/// The registry; cheap to share.
#[derive(Clone, Default)]
pub(crate) struct Calls {
    inner: Arc<Shared>,
}

/// A call seen before: what it is and how to wait for its answer.
pub(crate) struct Seen {
    pub(crate) op: String,
    pub(crate) started_ms: i64,
    state: watch::Receiver<State>,
}

impl Seen {
    fn fixed(op: String, started_ms: i64, state: State) -> Self {
        Self {
            op,
            started_ms,
            state: watch::Sender::new(state).subscribe(),
        }
    }

    /// The call's outcome, waiting while it runs: at most `limit`, or until it ends without one.
    pub(crate) async fn wait(mut self, limit: Option<Duration>) -> Outcome {
        let ended = self.state.wait_for(|s| *s != State::Running);
        let state = match limit {
            Some(limit) => match tokio::time::timeout(limit, ended).await {
                Ok(read) => read.map(|s| s.clone()),
                Err(_) => return Outcome::Running,
            },
            None => ended.await.map(|s| s.clone()),
        };
        match state {
            Ok(State::Done(answer)) => Outcome::Done(answer),
            Ok(State::Running) => Outcome::Running,
            Ok(State::Lost) | Err(_) => Outcome::Lost,
        }
    }
}

/// The running call this hub must answer; dropped without [`Running::finish`] it is lost.
pub(crate) struct Running {
    calls: Calls,
    serial: u64,
    done: bool,
}

impl Running {
    pub(crate) fn finish(mut self, answer: Answer) {
        self.calls.set(self.serial, State::Done(answer));
        self.done = true;
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.done {
            self.calls.set(self.serial, State::Lost);
        }
    }
}

/// What [`Calls::begin`] found.
pub(crate) enum Begun {
    /// A new call: run it, then finish it.
    New(Running),
    /// Nothing runs: the answer is the first call's with this call ID, or the refusal of a call
    /// that found no room.
    Answered(Seen),
}

enum Admit {
    Yes,
    Full,
    No(String),
}

impl Calls {
    /// Admit under the hot lock, never hold it across I/O. If a write was queued during a
    /// miss, the same ID could have run and left memory in the meantime. Probe again.
    pub(crate) async fn begin(&self, caller: &Caller, id: &str, op: &str) -> Begun {
        let mut checked = 0;
        let mut retried = false;
        loop {
            let generation = {
                let mut hot = self.inner.lock();
                if let Some(seen) = find(&hot.calls, caller, id) {
                    return Begun::Answered(seen);
                }
                if checked == hot.tickets {
                    let why = match Self::room(&hot, caller) {
                        Admit::Yes => return Begun::New(self.push(&mut hot, caller, id, op)),
                        Admit::Full if !retried => {
                            // The single FIFO reader observes all earlier writes before a miss.
                            // One new spill can clear a prior write failure without spinning.
                            retried = true;
                            self.spill(&mut hot, caller.is_lane());
                            continue;
                        }
                        Admit::Full => "its archive of earlier calls is busy".to_string(),
                        Admit::No(why) => why,
                    };
                    return refused(
                        op,
                        format!(
                            "Cataly refused call {id} ({op}): {why}. Nothing ran; make it again as a new call later"
                        ),
                    );
                }
                hot.tickets
            };
            match self.read(caller, id).await {
                Ok(Some(seen)) => return Begun::Answered(seen),
                Ok(None) => checked = generation,
                Err(why) => {
                    return refused(
                        op,
                        format!(
                            "Cannot verify the prior answer for call {id} ({why}); it was not run again. \
                     Check what it would have changed before making a new call"
                        ),
                    );
                }
            }
        }
    }

    pub(crate) async fn lookup(&self, caller: &Caller, id: &str) -> Result<Option<Seen>, String> {
        {
            let hot = self.inner.lock();
            let seen = find(&hot.calls, caller, id);
            if seen.is_some() || hot.tickets == 0 {
                return Ok(seen);
            }
        }
        self.read(caller, id).await
    }

    fn push(&self, hot: &mut Hot, caller: &Caller, id: &str, op: &str) -> Running {
        let serial = hot.next;
        hot.next += 1;
        hot.calls.push_back(Call {
            serial,
            caller: caller.clone(),
            id: id.to_string(),
            op: op.to_string(),
            started_ms: now_ms(),
            state: watch::Sender::new(State::Running),
            saving: None,
        });
        Running {
            calls: self.clone(),
            serial,
            done: false,
        }
    }

    /// Whether `caller`'s side has room for one more call.
    fn room(hot: &Hot, caller: &Caller) -> Admit {
        let lane = caller.is_lane();
        let (mut running, mut kept, mut bytes) = (0, 0, 0);
        for call in hot.calls.iter().filter(|c| c.caller.is_lane() == lane) {
            if call.finished() {
                kept += 1;
                bytes += call.bytes();
            } else {
                running += 1;
            }
        }
        if running >= RUNNING {
            return Admit::No(format!("{RUNNING} calls from this side are still running"));
        }
        if kept < KEPT && bytes < KEPT_BYTES {
            return Admit::Yes;
        }
        Admit::Full
    }

    fn set(&self, serial: u64, state: State) {
        let mut hot = self.inner.lock();
        let Some(call) = hot.calls.iter().find(|c| c.serial == serial) else {
            return;
        };
        call.state.send_replace(state);
        let lane = call.caller.is_lane();
        self.spill(&mut hot, lane);
    }

    /// Sends the oldest finished answers of one side to the archive while that side keeps more
    /// than half of its in-memory room.
    fn spill(&self, hot: &mut Hot, lane: bool) {
        let unsaved = |c: &Call| c.caller.is_lane() == lane && c.saving.is_none() && c.finished();
        let (mut kept, mut bytes) = hot
            .calls
            .iter()
            .filter(|c| unsaved(c))
            .fold((0, 0), |(n, b), c| (n + 1, b + c.bytes()));
        let over = |kept: usize, bytes: usize| kept > KEPT / 2 || bytes > KEPT_BYTES / 2;
        if !over(kept, bytes) {
            return;
        }
        let jobs = if let Some(jobs) = &hot.archive {
            jobs
        } else {
            let (jobs, queue) = mpsc::sync_channel(QUEUE);
            let shared = Arc::downgrade(&self.inner);
            if let Err(error) = std::thread::Builder::new()
                .name("cataly-calls".into())
                .spawn(move || serve(&queue, &shared, ARCHIVED))
            {
                crate::log::warn("tool call archive unavailable", &[("error", &error)]);
                return;
            }
            hot.archive.insert(jobs)
        };
        let tickets = &mut hot.tickets;
        for call in hot.calls.iter_mut().filter(|c| unsaved(c)).take(SPILL) {
            if !over(kept, bytes) {
                break;
            }
            let payload_bytes = call.bytes();
            let Some(next) = tickets.checked_add(1) else {
                return;
            };
            let job = Job::Put {
                lane,
                ticket: *tickets,
                digest: digest(&call.caller, &call.id),
                record: Record {
                    op: call.op.clone(),
                    started_ms: call.started_ms,
                    state: call.state.borrow().clone(),
                },
            };
            if jobs.try_send(job).is_err() {
                return;
            }
            call.saving = Some(*tickets);
            *tickets = next;
            kept -= 1;
            bytes -= payload_bytes;
        }
    }

    /// One archived call's record, read off the hub's threads.
    async fn read(&self, caller: &Caller, id: &str) -> Result<Option<Seen>, String> {
        let (reply, answer) = oneshot::channel();
        let job = Job::Get {
            digest: digest(caller, id),
            reply,
        };
        let sent = match &self.inner.lock().archive {
            Some(jobs) => jobs.try_send(job).map_err(|e| match e {
                TrySendError::Full(_) => "its archive of earlier calls is busy".to_string(),
                TrySendError::Disconnected(_) => "its archive of earlier calls stopped".to_string(),
            }),
            None => Err("its archive of earlier calls is not open".into()),
        };
        sent?;
        let record = answer
            .await
            .map_err(|_| "its archive of earlier calls stopped".to_string())??;
        Ok(record.map(|r| Seen::fixed(r.op, r.started_ms, r.state)))
    }
}

fn find(calls: &VecDeque<Call>, caller: &Caller, id: &str) -> Option<Seen> {
    calls
        .iter()
        .find(|c| c.caller == *caller && c.id == id)
        .map(|c| Seen {
            op: c.op.clone(),
            started_ms: c.started_ms,
            state: c.state.subscribe(),
        })
}

fn refused(op: &str, text: String) -> Begun {
    Begun::Answered(Seen::fixed(
        op.into(),
        now_ms(),
        State::Done(Answer { text, error: true }),
    ))
}

/// SHA-256 of the caller's kind, the length and bytes of its name, then the call ID: distinct
/// callers and IDs never share an encoding.
fn digest(caller: &Caller, id: &str) -> [u8; 32] {
    let mut context = Context::new(&SHA256);
    match caller {
        Caller::Lead => context.update(&[0]),
        Caller::Lane(handle) => {
            context.update(&[1]);
            context.update(&handle.len().to_le_bytes());
            context.update(handle.as_bytes());
        }
    }
    context.update(id.as_bytes());
    <[u8; 32]>::try_from(context.finish().as_ref()).unwrap_or_default()
}

/// A finished call as the archive keeps it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Record {
    op: String,
    started_ms: i64,
    state: State,
}

enum Job {
    Put {
        lane: bool,
        ticket: u32,
        digest: [u8; 32],
        record: Record,
    },
    Get {
        digest: [u8; 32],
        reply: oneshot::Sender<Result<Option<Record>, String>>,
    },
}

#[derive(Default)]
struct Window {
    retained: VecDeque<(u32, usize)>,
    bytes: usize,
}

impl Window {
    fn retain(
        &mut self,
        db: &Connection,
        ticket: u32,
        size: usize,
        limit: usize,
    ) -> Result<(), String> {
        self.retained.push_back((ticket, size));
        self.bytes += size;
        while self.retained.len() > limit || self.bytes > ARCHIVED_BYTES {
            let Some((old, bytes)) = self.retained.front().copied() else {
                break;
            };
            db.prepare_cached("UPDATE call SET sealed = NULL WHERE ticket = ?1")
                .and_then(|mut expire| expire.execute([old]))
                .map_err(|e| format!("could not expire an archived answer: {e}"))?;
            self.retained.pop_front();
            self.bytes -= bytes;
        }
        Ok(())
    }
}

/// The archive's thread: it owns the database and the key, and ends with the registry.
fn serve(jobs: &Receiver<Job>, shared: &Weak<Shared>, limit: usize) {
    let mut archive: Option<Archive> = None;
    let (mut lead, mut lanes) = (Window::default(), Window::default());
    for job in jobs {
        match job {
            Job::Put {
                lane,
                ticket,
                digest,
                record,
            } => {
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                let window = if lane { &mut lanes } else { &mut lead };
                let saved = (|| {
                    let db = match &archive {
                        Some(db) => db,
                        None => archive.insert(Archive::open()?),
                    };
                    let size = db.put(ticket, &digest, &record)?;
                    // The insert already committed. A failed trim must not replay it.
                    if let Err(why) = window.retain(&db.db, ticket, size, limit) {
                        crate::log::warn("tool answer expiry deferred", &[("reason", &why)]);
                    }
                    Ok(())
                })();
                shared.saved(ticket, saved);
            }
            Job::Get { digest, reply } => {
                // Until the first successful open all answers are still in memory.
                let _ = reply.send(archive.as_ref().map_or(Ok(None), |db| db.get(&digest)));
            }
        }
    }
}

/// Sealed records by ticket. Nothing in it is readable without the key, which never leaves
/// memory; each ticket seals one record, so no nonce repeats.
struct Archive {
    db: Connection,
    seal: LessSafeKey,
}

impl Archive {
    fn open() -> Result<Self, String> {
        let mut key = [0u8; 32];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| "no secure random key for its archive of earlier calls".to_string())?;
        let seal = UnboundKey::new(&CHACHA20_POLY1305, &key)
            .map(LessSafeKey::new)
            .map_err(|_| "its archive of earlier calls has no key".to_string());
        key.fill(0);
        let seal = seal?;
        // An empty name is a private temporary database, deleted when it closes.
        let db = Connection::open("")
            .and_then(|db| {
                db.execute_batch(
                    "PRAGMA journal_mode = MEMORY; PRAGMA synchronous = OFF; \
                     PRAGMA cache_size = -256; \
                     CREATE TABLE call (ticket INTEGER PRIMARY KEY, digest BLOB UNIQUE NOT NULL, sealed BLOB);",
                )?;
                Ok(db)
            })
            .map_err(|e| format!("its archive of earlier calls could not open: {e}"))?;
        Ok(Self { db, seal })
    }

    fn put(&self, ticket: u32, digest: &[u8; 32], record: &Record) -> Result<usize, String> {
        let mut sealed = serde_json::to_vec(record).map_err(|e| e.to_string())?;
        self.seal
            .seal_in_place_append_tag(nonce(ticket), aad(ticket, digest), &mut sealed)
            .map_err(|_| "an answer could not be sealed".to_string())?;
        self.db
            .prepare_cached("INSERT INTO call (ticket, digest, sealed) VALUES (?1, ?2, ?3)")
            .and_then(|mut insert| insert.execute((ticket, digest, &sealed)))
            .map(|_| sealed.len())
            .map_err(|e| format!("its archive of earlier calls failed: {e}"))
    }

    fn get(&self, digest: &[u8; 32]) -> Result<Option<Record>, String> {
        let row = self
            .db
            .prepare_cached("SELECT ticket, sealed FROM call WHERE digest = ?1")
            .and_then(|mut select| {
                select.query_row([digest], |row| {
                    Ok((row.get::<_, u32>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
                })
            })
            .optional()
            .map_err(|e| format!("its archive of earlier calls failed: {e}"))?;
        let Some((ticket, sealed)) = row else {
            return Ok(None);
        };
        let mut sealed = sealed.ok_or("this call already ran; its answer expired")?;
        let plain = self
            .seal
            .open_in_place(nonce(ticket), aad(ticket, digest), &mut sealed)
            .map_err(|_| "the archived answer failed its integrity check".to_string())?;
        serde_json::from_slice(plain)
            .map(Some)
            .map_err(|_| "the archived answer is malformed".into())
    }
}

fn nonce(ticket: u32) -> Nonce {
    let mut nonce = [0u8; NONCE_LEN];
    if let Some((_, tail)) = nonce.split_last_chunk_mut::<4>() {
        *tail = ticket.to_le_bytes();
    }
    Nonce::assume_unique_for_key(nonce)
}

/// Binds a record to its ticket and to the call it answers.
fn aad(ticket: u32, digest: &[u8; 32]) -> Aad<[u8; 36]> {
    let mut aad = [0u8; 36];
    if let Some((head, tail)) = aad.split_first_chunk_mut::<4>() {
        *head = ticket.to_le_bytes();
        tail.copy_from_slice(digest);
    }
    Aad::from(aad)
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    use super::*;

    fn answer(text: &str, error: bool) -> Answer {
        Answer {
            text: text.into(),
            error,
        }
    }

    async fn new(calls: &Calls, caller: &Caller, id: &str) -> Running {
        match calls.begin(caller, id, "digest").await {
            Begun::New(running) => running,
            Begun::Answered(seen) => panic!("{id} was not run: {:?}", seen.wait(None).await),
        }
    }

    async fn answered(calls: &Calls, caller: &Caller, id: &str) -> Outcome {
        match calls.begin(caller, id, "digest").await {
            Begun::New(_) => panic!("{id} ran twice"),
            Begun::Answered(seen) => seen.wait(Some(Duration::ZERO)).await,
        }
    }

    async fn read_back(calls: &Calls, caller: &Caller, id: &str) -> Option<Outcome> {
        let seen = calls.lookup(caller, id).await.unwrap()?;
        Some(seen.wait(Some(Duration::ZERO)).await)
    }

    /// Fills `caller`'s side past its in-memory room, so older answers are archived.
    async fn archive_past_memory(calls: &Calls, caller: &Caller, prefix: &str) -> usize {
        let total = KEPT * 2 + 3;
        for n in 0..total {
            let running = new(calls, caller, &format!("{prefix}{n}")).await;
            if n == 1 {
                drop(running);
            } else {
                running.finish(answer(&format!("answer {n}"), n.is_multiple_of(3)));
            }
        }
        total
    }

    fn first(n: usize) -> Outcome {
        if n == 1 {
            Outcome::Lost
        } else {
            Outcome::Done(answer(&format!("answer {n}"), n.is_multiple_of(3)))
        }
    }

    #[tokio::test]
    async fn a_call_is_answered_once_and_read_back_by_its_own_side_only() {
        let calls = Calls::default();
        let Begun::New(running) = calls.begin(&Caller::Lead, "c1", "work.open").await else {
            panic!("a new call ID runs");
        };
        let Begun::Answered(again) = calls.begin(&Caller::Lead, "c1", "work.open").await else {
            panic!("the same call ID does not run twice");
        };
        let seen = calls.lookup(&Caller::Lead, "c1").await.unwrap().unwrap();
        assert_eq!(seen.op, "work.open");
        let lane = Caller::Lane("h".into());
        assert!(calls.lookup(&lane, "c1").await.unwrap().is_none());
        assert!(calls.lookup(&Caller::Lead, "c2").await.unwrap().is_none());
        assert_eq!(
            read_back(&calls, &Caller::Lead, "c1").await,
            Some(Outcome::Running)
        );
        let waiting = tokio::spawn(seen.wait(Some(Duration::from_secs(30))));
        running.finish(answer("opened", false));
        assert_eq!(
            waiting.await.unwrap(),
            Outcome::Done(answer("opened", false))
        );
        assert_eq!(
            again.wait(None).await,
            Outcome::Done(answer("opened", false))
        );
        let Begun::New(failing) = calls.begin(&Caller::Lead, "c2", "work.send").await else {
            panic!("another call ID runs");
        };
        failing.finish(answer("no such work session", true));
        assert_eq!(
            read_back(&calls, &Caller::Lead, "c2").await,
            Some(Outcome::Done(answer("no such work session", true))),
            "an error is an answer too"
        );
    }

    #[tokio::test]
    async fn calls_past_the_memory_room_keep_their_exact_answer_and_never_run_again() {
        let calls = Calls::default();
        let lane = Caller::Lane("h".into());
        let total = archive_past_memory(&calls, &Caller::Lead, "f").await;
        {
            let hot = calls.inner.lock();
            assert!(hot.calls.len() <= KEPT, "{}", hot.calls.len());
        }
        for n in [0, 1, 2, 3, KEPT, total - 1] {
            let id = format!("f{n}");
            assert_eq!(answered(&calls, &Caller::Lead, &id).await, first(n), "{id}");
            assert_eq!(
                read_back(&calls, &Caller::Lead, &id).await,
                Some(first(n)),
                "{id}"
            );
        }
        let archived = calls.lookup(&Caller::Lead, "f0").await.unwrap().unwrap();
        assert_eq!(archived.op, "digest");
        assert!(
            read_back(&calls, &lane, "f0").await.is_none(),
            "own side only"
        );
        assert!(read_back(&calls, &Caller::Lead, "never").await.is_none());
        new(&calls, &lane, "f0").await.finish(answer("lane", false));
        assert_eq!(
            answered(&calls, &lane, "f0").await,
            Outcome::Done(answer("lane", false))
        );
        assert_eq!(
            answered(&calls, &Caller::Lead, "f0").await,
            first(0),
            "a lane's call ID never answers for Cataly's"
        );
    }

    #[tokio::test]
    async fn a_failed_write_can_recover_without_repeating_the_call() {
        let calls = Calls::default();
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        calls.inner.lock().archive = Some(tx);
        let big = "x".repeat(KEPT_BYTES);
        new(&calls, &Caller::Lead, "posted")
            .await
            .finish(answer(&big, false));
        let Job::Put { ticket, .. } = rx.try_recv().unwrap() else {
            panic!("missing write")
        };
        calls
            .inner
            .saved(ticket, Err("temporary disk failure".into()));
        assert_eq!(
            answered(&calls, &Caller::Lead, "posted").await,
            Outcome::Done(answer(&big, false))
        );

        let weak = Arc::downgrade(&calls.inner);
        std::thread::spawn(move || serve(&rx, &weak, ARCHIVED));
        new(&calls, &Caller::Lead, "next")
            .await
            .finish(answer("ok", false));
        assert_eq!(
            answered(&calls, &Caller::Lead, "posted").await,
            Outcome::Done(answer(&big, false))
        );
    }

    #[tokio::test]
    async fn a_large_answer_moves_to_the_archive_and_reads_back_whole() {
        let calls = Calls::default();
        let big = "x".repeat(KEPT_BYTES);
        new(&calls, &Caller::Lead, "big")
            .await
            .finish(answer(&big, false));
        new(&calls, &Caller::Lead, "next")
            .await
            .finish(answer("ok", false));
        assert_eq!(
            answered(&calls, &Caller::Lead, "big").await,
            Outcome::Done(answer(&big, false))
        );
    }

    #[tokio::test]
    async fn a_side_with_every_call_running_refuses_new_ones_and_keeps_the_other_side_open() {
        let calls = Calls::default();
        let lane = Caller::Lane("h".into());
        let mut running = Vec::new();
        for n in 0..RUNNING {
            running.push(new(&calls, &lane, &format!("r{n}")).await);
        }
        let Begun::Answered(refused) = calls.begin(&lane, "more", "report").await else {
            panic!("a call beyond every running one is refused");
        };
        let Outcome::Done(Answer { text, error: true }) = refused.wait(None).await else {
            panic!("a refusal is an error");
        };
        assert!(
            text.contains("more") && text.contains("still running"),
            "{text}"
        );
        for n in 0..RUNNING {
            assert_eq!(
                read_back(&calls, &lane, &format!("r{n}")).await,
                Some(Outcome::Running),
                "no running call is dropped"
            );
        }
        new(&calls, &Caller::Lead, "answer")
            .await
            .finish(answer("posted", false));
        assert_eq!(answered(&calls, &lane, "r0").await, Outcome::Running);
        running.remove(0).finish(answer("reported", false));
        new(&calls, &lane, "more").await.finish(answer("ok", false));
        assert_eq!(
            answered(&calls, &lane, "r0").await,
            Outcome::Done(answer("reported", false))
        );
    }

    #[tokio::test]
    async fn expiring_an_answer_never_replays_it_or_stops_new_calls() {
        let calls = Calls::default();
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let weak = Arc::downgrade(&calls.inner);
        std::thread::spawn(move || serve(&rx, &weak, 1));
        calls.inner.lock().archive = Some(tx);
        let lane = Caller::Lane("h".into());
        for n in 0..KEPT / 2 + 2 {
            new(&calls, &lane, &format!("l{n}"))
                .await
                .finish(answer("ok", false));
        }
        new(&calls, &lane, "more")
            .await
            .finish(answer("posted", false));
        let Outcome::Done(Answer { text, error: true }) = answered(&calls, &lane, "l0").await
        else {
            panic!("expired call must not be run again");
        };
        assert!(text.contains("expired"), "{text}");
        assert_eq!(
            answered(&calls, &lane, "l2").await,
            Outcome::Done(answer("ok", false))
        );
        new(&calls, &Caller::Lead, "l0")
            .await
            .finish(answer("independent", false));
    }

    #[tokio::test]
    async fn simultaneous_repeats_run_a_call_once() {
        let calls = Calls::default();
        archive_past_memory(&calls, &Caller::Lead, "f").await;
        for (id, runs) in [("f0", 0), ("fresh", 1)] {
            let (a, b) = tokio::join!(
                calls.begin(&Caller::Lead, id, "digest"),
                calls.begin(&Caller::Lead, id, "digest")
            );
            let new = [&a, &b]
                .iter()
                .filter(|b| matches!(b, Begun::New(_)))
                .count();
            assert_eq!(new, runs, "{id}");
        }
    }

    #[tokio::test]
    async fn a_repeat_dropped_while_reading_or_an_unreadable_archive_never_runs_again() {
        let calls = Calls::default();
        archive_past_memory(&calls, &Caller::Lead, "f").await;
        drop(calls.begin(&Caller::Lead, "f0", "digest").now_or_never());
        assert_eq!(answered(&calls, &Caller::Lead, "f0").await, first(0));
        let (stopped, _) = mpsc::sync_channel(1);
        calls.inner.lock().archive = Some(stopped);
        let Outcome::Done(Answer { text, error: true }) =
            answered(&calls, &Caller::Lead, "f0").await
        else {
            panic!("an unreadable answer is an error");
        };
        assert!(text.contains("not run again"), "{text}");
        assert!(calls.lookup(&Caller::Lead, "f0").await.is_err());
    }

    #[test]
    fn the_archive_seals_each_answer_to_its_call() {
        let archive = Archive::open().unwrap();
        let record = Record {
            op: "secret.show".into(),
            started_ms: 7,
            state: State::Done(answer("plain secret", false)),
        };
        let key = digest(&Caller::Lead, "c1");
        archive.put(0, &key, &record).unwrap();
        assert_eq!(archive.get(&key), Ok(Some(record)));
        let stored: Vec<u8> = archive
            .db
            .query_row("SELECT sealed FROM call", [], |row| row.get(0))
            .unwrap();
        assert!(!stored.windows(12).any(|w| w == b"plain secret"));
        assert_eq!(
            archive.get(&digest(&Caller::Lane(String::new()), "c1")),
            Ok(None)
        );
        archive
            .db
            .execute("UPDATE call SET sealed = sealed || x'00'", [])
            .unwrap();
        assert!(archive.get(&key).is_err(), "a changed record fails closed");
        assert_ne!(
            digest(&Caller::Lane("a".into()), "bc"),
            digest(&Caller::Lane("ab".into()), "c")
        );
    }
}
