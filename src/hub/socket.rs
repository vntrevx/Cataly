//! The control socket (DESIGN 8, HOST req. 71-75): one Unix stream socket, mode 0600, in a 0700
//! directory; peer-credential check; newline JSON with a 1 MiB line cap; 64 connections; 60 s idle
//! close; a request runs to completion even if its caller disconnects.

use std::fmt;
use std::io::{self, ErrorKind};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize as _;
use serde_json::ser::{CharEscape, Formatter};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Semaphore;

use super::Hub;
use super::dispatch::{self, Authority};
use crate::host::Role;
use crate::log;
use crate::proto::{self, EventsParams, MAX_LINE, Response, code, method};
use crate::store::{EventRecord, FollowPage, FollowRead};
use crate::sys::backoff::Backoff;
use crate::sys::peer::check_peer;

const MAX_CONNECTIONS: usize = 64;
const IDLE: Duration = Duration::from_secs(60);
/// A follower that does not take a line within this time is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Keep reusable bodies through short scheduling delays, not a blocked socket.
const BODY_REUSE_GRACE: Duration = Duration::from_millis(8);
/// Combine only frames already in hand, never wait for another event to fill a write.
const FOLLOW_WRITE_BYTES: usize = 8 * 1024;

/// One current endpoint across supervised runs. Accepted streams are independent of it.
#[cfg(unix)]
pub(crate) struct Listener(tokio::sync::Mutex<Endpoint>);

#[cfg(unix)]
impl Listener {
    pub(crate) async fn accept(&self) -> io::Result<Stream> {
        self.0.lock().await.accept().await
    }
}
#[cfg(unix)]
type Stream = tokio::net::UnixStream;
#[cfg(windows)]
pub(crate) type Listener = crate::sys::pipe::Listener;
#[cfg(windows)]
type Stream = crate::sys::pipe::Stream;

/// Binding failed.
#[derive(Debug)]
pub(crate) enum BindError {
    /// Another hub answers on the socket.
    Live,
    Io(std::io::Error),
    #[cfg(unix)]
    Fs(crate::sys::fs::FsError),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Live => f.write_str("another hub answers on the socket"),
            Self::Io(e) => write!(f, "cannot bind the socket: {e}"),
            #[cfg(unix)]
            Self::Fs(e) => e.fmt(f),
        }
    }
}

#[cfg(unix)]
struct Endpoint {
    socket: tokio::net::UnixListener,
    path: std::path::PathBuf,
    identity: (u64, u64),
    check: tokio::time::Interval,
}

#[cfg(unix)]
fn socket_identity(path: &Path) -> io::Result<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() || meta.uid() != crate::sys::own_uid() {
        return Err(io::Error::other("not the owner's socket file"));
    }
    Ok((meta.dev(), meta.ino()))
}

#[cfg(unix)]
fn unlink_socket(path: &Path, identity: (u64, u64)) -> io::Result<()> {
    if socket_identity(path)? != identity {
        return Err(io::Error::other("socket file changed"));
    }
    std::fs::remove_file(path)
}

#[cfg(unix)]
impl Endpoint {
    fn stage(path: &Path) -> io::Result<(tokio::net::UnixListener, std::path::PathBuf)> {
        use std::os::unix::net::SocketAddr;

        use ring::rand::SecureRandom as _;

        // The filesystem can publish a name too long for connect(2), notably a worker
        // bridge in a runtime directory that only just fits hub.sock.
        SocketAddr::from_pathname(path)?;
        let width = path.file_name().unwrap_or_default().len();
        let rng = ring::rand::SystemRandom::new();
        for _ in 0..8 {
            let mut bytes = [0; 4];
            rng.fill(&mut bytes)
                .map_err(|_| io::Error::other("cannot name the temporary socket"))?;
            // A one-byte CATALY_SOCKET basename need not limit us to 16 staging names.
            let mut name = crate::sys::hex(&bytes);
            let mut staged = path.with_file_name(&name);
            while name.len() > width && SocketAddr::from_pathname(&staged).is_err() {
                name.pop();
                staged.set_file_name(&name);
            }
            if staged != path {
                match tokio::net::UnixListener::bind(&staged) {
                    Ok(socket) => return Ok((socket, staged)),
                    Err(e) if e.kind() == ErrorKind::AddrInUse => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Err(ErrorKind::AddrInUse.into())
    }

    /// Publish a complete 0600 socket without ever changing permissions on or replacing
    /// the public name. A racing creator wins the link and we keep the previous listener.
    fn publish(path: &Path) -> Result<Self, BindError> {
        const EVERY: Duration = Duration::from_secs(2);

        let dir = path
            .parent()
            .ok_or_else(|| BindError::Io(io::Error::other("the socket path has no directory")))?;
        crate::sys::fs::ensure_private_dir(dir).map_err(BindError::Fs)?;
        let (socket, staged) = Self::stage(path).map_err(BindError::Io)?;
        let identity = socket_identity(&staged).map_err(BindError::Io)?;
        let mut check = tokio::time::interval_at(tokio::time::Instant::now() + EVERY, EVERY);
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut endpoint = Self {
            socket,
            path: staged,
            identity,
            check,
        };
        crate::sys::fs::set_owner_only(&endpoint.path).map_err(BindError::Fs)?;
        let meta = std::fs::symlink_metadata(&endpoint.path).map_err(BindError::Io)?;
        if (meta.dev(), meta.ino()) != identity || meta.mode() & 0o777 != 0o600 {
            return Err(BindError::Io(io::Error::other("socket file changed")));
        }
        std::fs::hard_link(&endpoint.path, path).map_err(BindError::Io)?;
        // Once published, the new socket must keep answering even if temporary cleanup fails.
        let _ = unlink_socket(&endpoint.path, identity);
        endpoint.path = path.to_path_buf();
        Ok(endpoint)
    }

    fn repair_missing(&mut self) -> io::Result<Option<Stream>> {
        use std::os::fd::AsFd as _;
        use std::os::unix::net::UnixListener;

        // Never run the startup probe on a replacement, even a dangling symlink or another socket.
        if !matches!(std::fs::symlink_metadata(&self.path), Err(e) if e.kind() == ErrorKind::NotFound)
        {
            return Ok(None);
        }

        // A successful connect can still be queued on the unlinked listener. Check the kernel
        // queue directly: Tokio may not have delivered its readiness yet when the timer fires.
        let pending = UnixListener::from(self.socket.as_fd().try_clone_to_owned()?);
        match pending.accept() {
            Ok((stream, _)) => {
                self.check.reset_immediately();
                stream.set_nonblocking(true)?;
                return Stream::from_std(stream).map(Some);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        drop(pending);
        // A failed publication waits for the next tick.
        if let Ok(next) = Self::publish(&self.path) {
            *self = next;
        }
        Ok(None)
    }

    async fn accept(&mut self) -> io::Result<Stream> {
        loop {
            tokio::select! {
                biased;
                _ = self.check.tick() => {
                    if let Some(stream) = self.repair_missing()? {
                        return Ok(stream);
                    }
                }
                accepted = self.socket.accept() => return accepted.map(|(stream, _)| stream),
            }
        }
    }
}

#[cfg(unix)]
impl Drop for Endpoint {
    fn drop(&mut self) {
        if let Some(dir) = self.path.parent()
            && crate::sys::fs::check_private_dir(dir).is_ok()
        {
            let _ = unlink_socket(&self.path, self.identity);
        }
    }
}

/// Only startup probes a pre-existing socket, and only a refused connect permits removal.
#[cfg(unix)]
pub(crate) fn bind(path: &Path) -> Result<Listener, BindError> {
    if let Some(dir) = path.parent() {
        crate::sys::fs::check_private_dir(dir).map_err(BindError::Fs)?;
    }
    match socket_identity(path) {
        Ok(identity) => match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => return Err(BindError::Live),
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                unlink_socket(path, identity).map_err(BindError::Io)?;
                log::info(
                    "replacing a stale socket file",
                    &[("path", &path.display())],
                );
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(BindError::Io(e)),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(BindError::Io(e)),
    }
    Endpoint::publish(path).map(|endpoint| Listener(tokio::sync::Mutex::new(endpoint)))
}

#[cfg(windows)]
pub(crate) fn bind(path: &Path) -> Result<Listener, BindError> {
    // A first instance rejects a pre-existing pipe, including one owned by another user. Never
    // connect to it to test whether it is a hub; simply refuse to start.
    crate::sys::pipe::bind(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            BindError::Live
        } else {
            BindError::Io(e)
        }
    })
}

fn transient_accept(error: &io::Error) -> bool {
    #[cfg(unix)]
    let exhausted = matches!(
        rustix::io::Errno::from_io_error(error),
        Some(rustix::io::Errno::MFILE | rustix::io::Errno::NFILE)
    );
    #[cfg(windows)]
    let exhausted = error.raw_os_error() == Some(4); // ERROR_TOO_MANY_OPEN_FILES
    exhausted
        || matches!(
            error.kind(),
            ErrorKind::Interrupted
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset
                | ErrorKind::BrokenPipe
                | ErrorKind::NotConnected
                | ErrorKind::WouldBlock
        )
}

/// One burst of peer disconnects or descriptor pressure is not a failed control task.
/// The caller races this entire wait against shutdown. A success resets the budget.
async fn accept_with_retry<T, F: Future<Output = io::Result<T>>>(
    mut next: impl FnMut() -> F,
) -> io::Result<T> {
    let mut backoff = Backoff::new(Duration::from_millis(20), Duration::from_secs(1));
    for _ in 0..10 {
        match next().await {
            Err(e) if transient_accept(&e) => tokio::time::sleep(backoff.next_delay()).await,
            result => return result,
        }
    }
    next().await
}

/// The accept loop; ends when the hub shuts down.
pub(crate) async fn serve(hub: Arc<Hub>, listener: Arc<Listener>) -> Result<(), std::io::Error> {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    #[cfg(unix)]
    let own_uid = crate::sys::own_uid();
    let mut shutdown = hub.shutdown.clone();
    loop {
        let stream = tokio::select! {
            biased;
            _ = shutdown.changed() => return Ok(()),
            accepted = accept_with_retry(|| listener.accept()) => accepted?,
        };
        #[cfg(unix)]
        let checked = check_peer(&stream, own_uid);
        #[cfg(windows)]
        let checked = check_peer(&stream);
        let peer = match checked {
            Ok(peer) => peer,
            Err(refused) => {
                // Closed without a reply.
                log::warn("control connection refused", &[("reason", &refused)]);
                continue;
            }
        };
        let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
            let mut stream = stream;
            let line = Response::err(0, code::BUSY, "too many connections").to_line();
            let _ = tokio::time::timeout(Duration::from_secs(1), stream.write_all(line.as_bytes()))
                .await;
            continue;
        };
        log::debug("control connection", &[("pid", &peer.pid.unwrap_or(0))]);
        let hub = Arc::clone(&hub);
        crate::sys::spawn_detached(async move {
            connection(&hub, stream, peer.pid).await;
            drop(permit);
        });
    }
}

pub(super) use crate::proto::Line;

/// Reads one line of at most `MAX_LINE` bytes.
pub(super) async fn read_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> Line {
    crate::proto::read_line(reader, MAX_LINE).await
}

async fn send<W: AsyncWrite + Unpin>(writer: &mut W, response: &Response) -> bool {
    send_lines(writer, response.to_line().as_bytes(), None).await
}

async fn send_lines(
    writer: &mut (impl AsyncWrite + Unpin),
    mut lines: &[u8],
    spare: Option<&mut Vec<String>>,
) -> bool {
    let start = tokio::time::Instant::now();
    let mut deadline = start + WRITE_TIMEOUT;
    let mut spare = spare.filter(|bodies| !bodies.is_empty());
    loop {
        let wake = if spare.is_some() {
            start + BODY_REUSE_GRACE
        } else {
            deadline
        };
        let n = match tokio::time::timeout_at(wake, writer.write(lines)).await {
            Ok(Ok(n)) => n,
            Err(_) => {
                let Some(bodies) = spare.take() else {
                    return false;
                };
                // Only the encoded bytes still matter. A cancelled write consumed
                // nothing; keep the unsent suffix and the original line deadline.
                bodies.clear();
                continue;
            }
            Ok(Err(_)) => return false,
        };
        if n == 0 {
            return false;
        }
        if n == lines.len() {
            return true;
        }
        // A short write may finish several lines or just part of one. Only a complete
        // line earns a new timeout; trickling bytes cannot keep a stalled line alive.
        let (sent, rest) = lines.split_at(n);
        if sent.contains(&b'\n') {
            deadline = tokio::time::Instant::now() + WRITE_TIMEOUT;
        }
        lines = rest;
    }
}

/// Where a control connection's process stands (DESIGN 8): inside a session the hub runs, by its
/// own process or an ancestor being that session's OMP process, or outside every session.
struct Placement(Option<Authority>);

impl Placement {
    async fn of(hub: &Hub, pid: Option<i32>) -> Self {
        let Some(pid) = pid.and_then(|p| u32::try_from(p).ok()) else {
            return Self(cfg!(windows).then_some(Authority::Unplaced));
        };
        let chain = crate::sys::ancestry::chain(pid).await;
        if !chain.complete {
            log::debug("control caller ancestry incomplete", &[("pid", &pid)]);
        }
        #[cfg(unix)]
        let placed = hub.links.place(&chain.pids);
        #[cfg(windows)]
        let placed = hub
            .links
            .place_instances(&chain.pids, |pid| chain.birth(pid));
        Self(match placed {
            Some((_, Some(Role::Lead))) => Some(Authority::Lead),
            Some((handle, Some(Role::Lane))) => Some(Authority::Lane(
                hub.lanes.key_of(&handle).await.unwrap_or(handle),
            )),
            Some((_, None)) => Some(Authority::Unplaced),
            #[cfg(windows)]
            None if chain.end == crate::sys::ancestry::ChainEnd::Unverified => {
                log::warn(
                    "owner authority unverified on the Windows control pipe",
                    &[
                        ("pid", &pid),
                        ("verified_hops", &chain.pids.len()),
                        ("reason", &chain.issue.as_deref().unwrap_or("not reported")),
                    ],
                );
                Some(Authority::Unplaced)
            }
            None => None,
        })
    }

    /// The caller's authority. A caller that carries a launch token runs inside a session; when its
    /// session cannot be placed it fails closed and is not the owner.
    fn authority(&self, launch: bool) -> Authority {
        match &self.0 {
            Some(role) => role.clone(),
            None if launch => Authority::Unplaced,
            None => Authority::Owner,
        }
    }
}

async fn connection(hub: &Arc<Hub>, stream: Stream, pid: Option<i32>) {
    #[cfg(unix)]
    let (read, writer) = stream.into_split();
    #[cfg(windows)]
    let (read, writer) = tokio::io::split(stream);
    let mut writer = writer;
    let mut reader = BufReader::new(read);
    let mut placement: Option<Placement> = None;
    loop {
        let line = match tokio::time::timeout(IDLE, read_line(&mut reader)).await {
            Ok(Line::Text(line)) => line,
            Ok(Line::TooLong) => {
                let _ = send(
                    &mut writer,
                    &Response::err(0, code::BAD_REQUEST, "request line over 1 MiB"),
                )
                .await;
                return;
            }
            Ok(Line::Closed) | Err(_) => return,
        };
        if line.trim().is_empty() {
            continue;
        }
        let request = match proto::decode(&line) {
            Ok(request) => request,
            Err(reply) => {
                if !send(&mut writer, &reply).await {
                    return;
                }
                continue;
            }
        };
        if request.method == method::EVENTS_FOLLOW {
            follow(hub, request.id, request.params, &mut reader, &mut writer).await;
            return;
        }
        if request.method == super::bridge::HELLO {
            super::bridge::serve(
                hub,
                request.id,
                request.params,
                &mut reader,
                super::bridge::Writer::Local(writer),
                pid,
                None,
            )
            .await;
            return;
        }
        if placement.is_none() {
            placement = Some(Placement::of(hub, pid).await);
        }
        let caller = placement.as_ref().map_or(Authority::Unplaced, |p| {
            p.authority(request.launch.is_some())
        });
        let started = Instant::now();
        let stops = request.method == method::HUB_STOP;
        let task_hub = Arc::clone(hub);
        let reply =
            tokio::spawn(async move { dispatch::dispatch(&task_hub, request, caller).await })
                .await
                .unwrap_or_else(|_| Response::err(0, code::INTERNAL, "request handler failed"));
        hub.control_latency.record(started.elapsed());
        let stop = stops.then_some(|| hub.stop());
        if !answer(&mut writer, &reply, stop).await {
            return;
        }
    }
}

/// Writes `reply`, and when it accepts a stop (`stop`, given with `hub.stop`), begins that stop only
/// then, with the acceptance on the wire: the hub may end at once, and the caller still reads it. A
/// caller gone before the reply was written is not stopped for. Whether it was written.
async fn answer(
    writer: &mut (impl AsyncWrite + Unpin),
    reply: &Response,
    stop: Option<impl FnOnce()>,
) -> bool {
    if !send(writer, reply).await {
        return false;
    }
    if reply.err.is_none()
        && let Some(stop) = stop
    {
        stop();
    }
    true
}

/// A failed write ends the subscription immediately, even if the next page is still
/// waiting for a reader. A read failure must not truncate the page already being sent.
async fn send_while_reading<T>(
    read: impl Future<Output = T>,
    transmit: impl Future<Output = bool>,
) -> Option<T> {
    tokio::pin!(read, transmit);
    tokio::select! {
        biased;
        page = &mut read => transmit.await.then_some(page),
        sent = &mut transmit => if sent { Some(read.await) } else { None },
    }
}

/// Streams committed events from the store by cursor until the caller closes the connection.
/// Subscribe before reading the first cursor so a racing commit cannot be missed.
async fn follow(
    hub: &Arc<Hub>,
    id: u64,
    params: serde_json::Value,
    reader: &mut BufReader<impl AsyncRead + Unpin>,
    writer: &mut (impl AsyncWrite + Unpin),
) {
    let params: EventsParams = match serde_json::from_value(params) {
        Ok(p) => p,
        Err(e) => {
            let _ = send(writer, &Response::err(id, code::BAD_REQUEST, e.to_string())).await;
            return;
        }
    };
    let mut live = hub.jobs.stream().subscribe();
    let mut stop = hub.shutdown.clone();
    let mut buffers = ReplayBuffers::default();
    let (mut last, mut page) = if let Some(after) = params.after {
        let (head, first) = tokio::sync::oneshot::channel();
        let load = hub.store.read_follower(FollowRead::Wake, move |r| {
            r.follow_batch(after, FollowPage::Start(head))
        });
        let deliver = async {
            let Ok(event) = first.await else {
                return true; // Empty page or failed read.
            };
            if *stop.borrow() {
                return false;
            }
            emit(writer, &mut buffers, id, [event], true).await
        };
        let Some(page) = send_while_reading(load, deliver).await else {
            return;
        };
        (after, page)
    } else {
        // One reader turn, two snapshots: a commit racing the tail lookup can be
        // visible to the first page. Only cursor errors are sent as error frames.
        let start = hub
            .store
            .read_follower(FollowRead::Wake, |r| {
                let last = r.last_event_id()?;
                Ok((last, r.follow_batch(last, FollowPage::Steady(Vec::new()))))
            })
            .await;
        match start {
            Ok((last, page)) => (last, page.map_err(Into::into)),
            Err(e) => {
                let _ = send(
                    writer,
                    &Response::err(id, e.class().as_str(), e.to_string()),
                )
                .await;
                return;
            }
        }
    };
    let mut closed = [0u8; 1];
    let read = |after, mode, size| {
        hub.store
            .read_follower(mode, move |r| r.follow_batch(after, size))
    };
    let mut head_sent = params.after.is_some();
    while let Ok(batch) = page {
        if *stop.borrow() {
            return;
        }
        last = batch.through.unwrap_or(last);
        let initial = std::mem::take(&mut head_sent);
        if batch.full {
            // Only a finished write can supply storage for the next read. The
            // current page stays independent, with at most one lookahead.
            let spare = std::mem::take(&mut buffers.bodies);
            let load = if initial {
                read(last, FollowRead::Wake, FollowPage::FirstLookahead(spare))
            } else {
                read(last, FollowRead::Lookahead, FollowPage::Steady(spare))
            };
            let sending = emit(writer, &mut buffers, id, batch.events, !initial);
            let Some(next) = send_while_reading(load, sending).await else {
                return;
            };
            page = next;
            continue;
        }
        buffers.bodies.clear();
        if !emit(writer, &mut buffers, id, batch.events, !initial).await {
            return;
        }
        // A live follower may now wait indefinitely. Don't pin its last burst.
        buffers = ReplayBuffers::default();
        tokio::select! {
            wake = live.changed() => if wake.is_err() { return; },
            // Any input or end of input from the follower ends the stream.
            _ = tokio::io::AsyncReadExt::read(reader, &mut closed) => return,
            _ = stop.changed() => return,
        }
        page = read(last, FollowRead::Wake, FollowPage::Steady(Vec::new())).await;
    }
}

#[derive(Default)]
struct ReplayBuffers {
    lines: Vec<u8>,
    bodies: Vec<String>,
}

// Match Response::item's sorted JSON keys without allocating a Value tree and
// copying every string. EventRecord's own field order is used by job commands.
#[derive(serde::Serialize)]
#[serde(remote = "EventRecord")]
struct FollowEvent {
    at_ms: i64,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "follow_body"
    )]
    body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body_path: Option<String>,
    dry: bool,
    id: i64,
    job: String,
    kind: String,
    severity: String,
    subject: String,
    text: String,
    urgent: bool,
}

#[derive(serde::Serialize)]
struct FollowFrame {
    v: u32,
    id: u64,
    #[serde(with = "FollowEvent")]
    item: EventRecord,
}

// Only the body uses the formatter's byte hook, and only with bytes from a UTF-8
// string. Keep the usual string path for small fields and short notifications.
fn follow_body<'a, S: serde::Serializer>(
    body: impl Into<Option<&'a String>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match body.into() {
        Some(text) if text.len() >= 128 => serializer.serialize_bytes(text.as_bytes()),
        other => other.serialize(serializer),
    }
}

struct FollowJson;

impl Formatter for FollowJson {
    fn write_byte_array<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        mut bytes: &[u8],
    ) -> std::io::Result<()> {
        self.begin_string(writer)?;
        while let Some((&byte, tail)) = bytes.split_first() {
            if let Some(escape) = json_escape(byte) {
                self.write_char_escape(writer, escape)?;
                bytes = tail;
            } else {
                let (plain, next) = bytes.split_at(1 + proto::plain_json_bytes(tail));
                writer.write_all(plain)?;
                bytes = next;
            }
        }
        self.end_string(writer)
    }
}

fn json_escape(byte: u8) -> Option<CharEscape> {
    Some(match byte {
        b'"' => CharEscape::Quote,
        b'\\' => CharEscape::ReverseSolidus,
        8 => CharEscape::Backspace,
        b'\t' => CharEscape::Tab,
        b'\n' => CharEscape::LineFeed,
        12 => CharEscape::FormFeed,
        b'\r' => CharEscape::CarriageReturn,
        0..=31 => CharEscape::AsciiControl(byte),
        _ => return None,
    })
}

/// Flush the head unless it was sent during the read, then group small frames.
async fn emit(
    writer: &mut (impl AsyncWrite + Unpin),
    buffers: &mut ReplayBuffers,
    id: u64,
    events: impl IntoIterator<Item = EventRecord>,
    flush_first: bool,
) -> bool {
    let lines = &mut buffers.lines;
    lines.clear();
    for (i, event) in events.into_iter().enumerate() {
        // Leave room for the envelope and metadata after a large string. Otherwise
        // the first trailing field can double the capacity of the whole buffer.
        if let Some(body) = &event.body {
            lines.reserve((body.len() + 256).next_power_of_two());
        }
        let mut json = serde_json::Serializer::with_formatter(&mut *lines, FollowJson);
        let frame = FollowFrame {
            v: proto::VERSION,
            id,
            item: event,
        };
        if frame.serialize(&mut json).is_err() {
            return false;
        }
        if let Some(body) = frame.item.body
            && body.len() >= FOLLOW_WRITE_BYTES
            && body.capacity() as u64 <= crate::jobs::event::BODY_INLINE_MAX
        {
            buffers.bodies.push(body);
        }
        lines.push(b'\n');
        if (flush_first && i == 0) || lines.len() >= FOLLOW_WRITE_BYTES {
            if !send_lines(writer, lines, Some(&mut buffers.bodies)).await {
                return false;
            }
            lines.clear();
        }
    }
    let sent = lines.is_empty() || send_lines(writer, lines, Some(&mut buffers.bodies)).await;
    // An unusually large escaped frame must not set the allocation for
    // the rest of a long replay.
    if lines.capacity() as u64 > crate::jobs::event::BODY_INLINE_MAX {
        *lines = Vec::new();
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fs::tests::scratch;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// The child of [`stale_socket_replaced_live_one_refused`]: binds the socket and exits, leaving
    /// the file behind as a crashed hub would.
    #[test]
    #[cfg(unix)]
    #[ignore = "run by stale_socket_replaced_live_one_refused as a child process"]
    fn stale_socket_child() {
        let Ok(path) = std::env::var("CATALY_STALE_SOCKET") else {
            return;
        };
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        crate::sys::fs::set_owner_only(Path::new(&path)).unwrap();
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn stale_socket_replaced_live_one_refused() {
        let dir = scratch("sock");
        let live = dir.join("live.sock");
        let first = bind(&live).unwrap();
        assert!(matches!(bind(&live), Err(BindError::Live)));
        drop(first);
        // The stale file comes from a process that has exited. A listener closed in this process
        // is not reliably gone: another test thread that forks at that moment holds a copy of
        // every descriptor until its child calls exec, and the socket still accepts meanwhile.
        let path = dir.join("hub.sock");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hub::socket::tests::stale_socket_child",
                "--ignored",
                "--test-threads=1",
            ])
            .env("CATALY_STALE_SOCKET", &path)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(path.exists(), "the file remains after its process is gone");
        let second = bind(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(second);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn short_socket_names_can_share_a_directory_with_one_digit_files() {
        let dir = scratch("short");
        for digit in "0123456789abcdef".chars() {
            std::fs::write(dir.join(digit.to_string()), b"occupied").unwrap();
        }
        let path = dir.join("s");
        let _listener = bind(&path).unwrap();
        std::os::unix::net::UnixStream::connect(&path).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_short_stage_cannot_publish_an_unconnectable_address() {
        let dir = scratch("long");
        let path = dir.join("x".repeat(108));
        let result = bind(&path);
        assert!(matches!(result, Err(BindError::Io(e)) if e.kind() == ErrorKind::InvalidInput));
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn repair_drains_connections_queued_before_unlink() {
        use std::io::Read as _;
        use std::os::unix::net::UnixStream;

        let dir = scratch("queued");
        let path = dir.join("hub.sock");
        let listener = bind(&path).unwrap();
        let mut clients = [
            UnixStream::connect(&path).unwrap(),
            UnixStream::connect(&path).unwrap(),
        ];
        std::fs::remove_file(&path).unwrap();
        tokio::time::advance(Duration::from_secs(3)).await;

        for client in &mut clients {
            let mut accepted = tokio::time::timeout(Duration::from_secs(1), listener.accept())
                .await
                .unwrap()
                .unwrap();
            accepted.write_all(b"x").await.unwrap();
            let mut byte = [0];
            client.set_nonblocking(true).unwrap();
            client.read_exact(&mut byte).unwrap();
            assert_eq!(byte, *b"x");
        }
        assert!(listener.0.lock().await.repair_missing().unwrap().is_none());
        UnixStream::connect(&path).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn repair_leaves_replacements_and_unsafe_directories_alone() {
        use std::os::unix::fs::symlink;

        let dir = scratch("repair");
        let path = dir.join("hub.sock");
        let listener = bind(&path).unwrap();
        let mut current = listener.0.lock().await;
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        assert!(current.repair_missing().unwrap().is_none());
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        std::fs::remove_file(&path).unwrap();
        let target = dir.join("missing");
        symlink(&target, &path).unwrap();
        assert!(current.repair_missing().unwrap().is_none());
        assert_eq!(std::fs::read_link(&path).unwrap(), target);
        std::fs::remove_file(&path).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(current.repair_missing().unwrap().is_none());
        assert!(!path.exists());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let other = std::os::unix::net::UnixListener::bind(&path).unwrap();
        other.set_nonblocking(true).unwrap();
        let identity = socket_identity(&path).unwrap();
        assert!(current.repair_missing().unwrap().is_none());
        drop(current);
        drop(listener);
        assert_eq!(socket_identity(&path).unwrap(), identity);
        assert_eq!(other.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }

    #[tokio::test(start_paused = true)]
    async fn transient_accept_errors_back_off_locally_then_serve() {
        let mut errors = [
            io::Error::from(ErrorKind::Interrupted),
            ErrorKind::ConnectionAborted.into(),
            ErrorKind::ConnectionReset.into(),
            ErrorKind::BrokenPipe.into(),
            #[cfg(unix)]
            rustix::io::Errno::MFILE.into(),
            #[cfg(unix)]
            rustix::io::Errno::NFILE.into(),
        ]
        .into_iter();
        let started = tokio::time::Instant::now();
        let value = accept_with_retry(|| std::future::ready(errors.next().map_or(Ok(42), Err)))
            .await
            .unwrap();
        assert_eq!(value, 42);
        assert!(started.elapsed() > Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn fatal_and_persistent_accept_errors_reach_supervision() {
        let started = tokio::time::Instant::now();
        let fatal = accept_with_retry(|| {
            std::future::ready(Err::<(), _>(ErrorKind::PermissionDenied.into()))
        });
        assert_eq!(fatal.await.unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert_eq!(started.elapsed(), Duration::ZERO);
        let persistent =
            accept_with_retry(|| std::future::ready(Err::<(), _>(ErrorKind::Interrupted.into())));
        let result = tokio::time::timeout(Duration::from_secs(10), persistent)
            .await
            .unwrap();
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
        assert!(started.elapsed() >= Duration::from_secs(1));
    }

    #[test]
    fn revoked_session_processes_never_fall_back_to_owner() {
        let revoked = Placement(Some(Authority::Unplaced));
        assert!(matches!(revoked.authority(false), Authority::Unplaced));
        assert!(matches!(revoked.authority(true), Authority::Unplaced));
    }

    #[tokio::test]
    async fn lines_are_bounded() {
        let mut ok = BufReader::new(&b"{\"a\":1}\nrest"[..]);
        assert!(matches!(read_line(&mut ok).await, Line::Text(t) if t == "{\"a\":1}"));
        let long = vec![b'x'; MAX_LINE + 10];
        let mut big = BufReader::new(&long[..]);
        assert!(matches!(read_line(&mut big).await, Line::TooLong));
        let mut empty = BufReader::new(&b""[..]);
        assert!(matches!(read_line(&mut empty).await, Line::Closed));
    }

    fn follow_event(id: i64) -> EventRecord {
        EventRecord {
            id,
            at_ms: 123,
            job: "job".into(),
            subject: "subject".into(),
            kind: "output".into(),
            severity: "info".into(),
            text: "한글\n\"quoted\"".into(),
            body: None,
            body_path: None,
            urgent: true,
            dry: false,
            fields: Some(r#"{"private":true}"#.into()),
        }
    }

    #[tokio::test]
    async fn follow_bodies_match_json_at_every_escape_and_word_boundary() {
        let ascii: String = (0..=127).map(char::from).collect();
        let mut events = Vec::new();
        for offset in 0..8 {
            let prefix = "가나다".repeat(20) + &"x".repeat(offset);
            for body in [
                format!("{prefix}{ascii}끝"),
                format!("{prefix}{}\\\"\n", "a".repeat(8192)),
                format!("{prefix}{}", "\0\t\n\r\"\\".repeat(64)),
                format!("{prefix}{}", "한글".repeat(5)),
            ] {
                events.push(EventRecord {
                    body: Some(body),
                    ..follow_event(9)
                });
            }
        }
        let expected: String = events
            .iter()
            .map(|event| Response::item(5, serde_json::to_value(event).unwrap()).to_line())
            .collect();
        let mut wire = Vec::new();
        let mut buffers = ReplayBuffers::default();
        let rest = events.split_off(1);
        assert!(emit(&mut wire, &mut buffers, 5, events, true).await);
        assert!(emit(&mut wire, &mut buffers, 5, rest, false).await);
        assert!(emit(&mut wire, &mut buffers, 5, [], false).await);
        assert_eq!(wire, expected.as_bytes());
    }

    #[tokio::test(start_paused = true)]
    async fn partial_writes_preserve_follow_lines_and_give_each_its_own_deadline() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};

        let id = u64::MAX;
        let events = vec![
            follow_event(40),
            follow_event(41),
            EventRecord {
                body: Some("body\n".into()),
                body_path: Some("a\\b".into()),
                ..follow_event(42)
            },
        ];
        let expected: String = events
            .iter()
            .map(|event| Response::item(id, serde_json::to_value(event).unwrap()).to_line())
            .collect();
        let (mut writer, reader) = tokio::io::duplex(32);
        let mut reader = BufReader::new(reader);
        let mut received = String::new();
        // After the initial event, two lines share a write. Each clears in time, but
        // not both together. The pipe is too small for even one full line.
        let send =
            async move { emit(&mut writer, &mut ReplayBuffers::default(), id, events, true).await };
        let drain = async {
            reader.read_line(&mut received).await.unwrap();
            tokio::time::sleep(WRITE_TIMEOUT * 2 / 3).await;
            reader.read_line(&mut received).await.unwrap();
            tokio::time::sleep(WRITE_TIMEOUT * 2 / 3).await;
            reader.read_to_string(&mut received).await.unwrap();
        };
        let (completed, ()) = tokio::join!(send, drain);
        assert!(completed);
        assert_eq!(received, expected);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_follow_write_releases_bodies_and_resumes_at_the_unsent_byte() {
        use tokio::io::AsyncReadExt;

        let event = EventRecord {
            body: Some("한\n".repeat(4096)),
            ..follow_event(8)
        };
        let expected = Response::item(7, serde_json::to_value(&event).unwrap()).to_line();
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        let mut buffers = ReplayBuffers::default();
        let mut received = Vec::new();
        let send = async {
            let sent = emit(&mut writer, &mut buffers, 7, [event], true).await;
            drop(writer);
            sent
        };
        let drain = async {
            tokio::time::sleep(WRITE_TIMEOUT / 2).await;
            reader.read_to_end(&mut received).await.unwrap();
        };
        let (completed, ()) = tokio::join!(send, drain);
        assert!(completed);
        assert_eq!(received, expected.as_bytes());
        assert_eq!(buffers.bodies, Vec::<String>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_follower_does_not_wait_for_a_queued_read_after_timeout() {
        let readers = Semaphore::new(0);
        let (mut writer, _reader) = tokio::io::duplex(1);
        let mut buffers = ReplayBuffers::default();
        let send = emit(&mut writer, &mut buffers, 7, [follow_event(1)], true);
        let start = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            WRITE_TIMEOUT + Duration::from_secs(1),
            send_while_reading(readers.acquire(), send),
        )
        .await;
        assert!(result.unwrap().is_none());
        assert!(start.elapsed() >= WRITE_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn partial_progress_does_not_extend_a_stalled_follow_line() {
        use tokio::io::AsyncReadExt;

        let (mut writer, mut reader) = tokio::io::duplex(1);
        let start = tokio::time::Instant::now();
        let events = vec![
            EventRecord {
                body: Some("x".repeat(60 * 1024)),
                ..follow_event(1)
            },
            follow_event(2),
        ];
        let send =
            async move { emit(&mut writer, &mut ReplayBuffers::default(), 7, events, true).await };
        let stall = async {
            tokio::time::sleep(WRITE_TIMEOUT / 2).await;
            reader.read_u8().await.unwrap();
        };
        let limit = WRITE_TIMEOUT + Duration::from_secs(1);
        let (result, ()) = tokio::join!(tokio::time::timeout(limit, send), stall);
        assert!(!result.unwrap());
        assert!(start.elapsed() >= WRITE_TIMEOUT);
    }

    /// The hub may end the moment an accepted stop begins (0.2.2 ended before writing the
    /// acceptance, and `cataly update` reported the stop as held): by then the caller can already
    /// read the whole acceptance. A refusal begins nothing.
    #[tokio::test]
    #[cfg(unix)]
    async fn an_accepted_stop_begins_only_once_its_answer_is_written() {
        use std::io::Read as _;
        use tokio::net::UnixStream;
        let (caller, hub_end) = std::os::unix::net::UnixStream::pair().unwrap();
        caller.set_nonblocking(true).unwrap();
        hub_end.set_nonblocking(true).unwrap();
        let (_read, mut writer) = UnixStream::from_std(hub_end).unwrap().into_split();
        let accepted = Response::ok(7, serde_json::Value::Null);
        let mut readable = Vec::new();
        let stop = || {
            let mut buf = [0u8; 256];
            let n = (&caller).read(&mut buf).unwrap();
            readable.extend_from_slice(&buf[..n]);
        };
        assert!(answer(&mut writer, &accepted, Some(stop)).await);
        assert_eq!(readable, accepted.to_line().as_bytes());
        let refused = Response::err(8, code::BUSY, "busy: the lead is working");
        let mut began = false;
        assert!(answer(&mut writer, &refused, Some(|| began = true)).await);
        assert!(!began);
    }

    #[tokio::test]
    #[cfg(windows)]
    async fn first_pipe_instance_owns_the_endpoint_and_identifies_its_peer() {
        let dir = scratch("control-pipe");
        let path = dir.join("hub.sock");
        let listener = bind(&path).unwrap();
        assert!(matches!(bind(&path), Err(BindError::Live)));
        let (mut caller, mut server) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(crate::sys::pipe::connect(&path), listener.accept())
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            crate::sys::peer::check_peer(&server).unwrap().pid,
            i32::try_from(std::process::id()).ok()
        );
        let reply = Response::ok(7, serde_json::Value::Null);
        let mut accepted = false;
        assert!(answer(&mut server, &reply, Some(|| accepted = true)).await);
        assert!(accepted);
        let mut read = BufReader::new(&mut caller);
        assert!(
            matches!(read_line(&mut read).await, Line::Text(t) if t == reply.to_line().trim_end())
        );
    }
}
