//! The OMP rpc-ui transport (DESIGN 3.3, 10.1): newline-framed JSON within the advertised physical
//! frame limit, protocol v2 `rpc_chunk` reassembly within the advertised reassembly limit, and
//! request correlation by one reader task that owns stdout and a map of pending request IDs.
//! Events are forwarded to an optional bounded queue; when it is full they are dropped and counted.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::prelude::{BASE64_STANDARD, Engine as _};
use omp_rpc::{Command, ExtensionUiResponse, NegotiateProtocolCommand, ReadyEvent, RpcResponse};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// Largest physical frame accepted, newline included (OMP's own cap).
pub(crate) const PHYSICAL_LIMIT: usize = 1024 * 1024;
/// Largest reassembled v2 frame.
pub(crate) const LOGICAL_LIMIT: usize = 64 * PHYSICAL_LIMIT;
/// Bound for one response and for one write to stdin (DESIGN 9.4).
pub(crate) const RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// A transport failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RpcError {
    /// Reading or writing the pipe failed.
    Io(String),
    /// OMP sent something that breaks the protocol.
    Protocol(String),
    /// OMP closed its stdout.
    Closed,
    /// No answer in time.
    Timeout(&'static str),
    /// A command would exceed the advertised frame limit.
    TooLarge,
    /// The caller withdrew the command before its first byte.
    Withdrawn,
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "rpc pipe: {e}"),
            Self::Protocol(e) => write!(f, "rpc protocol: {e}"),
            Self::Closed => f.write_str("OMP closed its rpc output"),
            Self::Timeout(what) => write!(f, "no {what} from OMP in time"),
            Self::TooLarge => f.write_str("rpc command exceeds OMP's frame limit"),
            Self::Withdrawn => f.write_str("command withdrawn before writing"),
        }
    }
}

impl std::error::Error for RpcError {}

fn protocol(message: &str) -> RpcError {
    RpcError::Protocol(message.to_string())
}

/// Route first. Decoding the entire OMP notification union would also link unused
/// live audio, dictation, journal and tool payloads into every build.
pub(crate) fn frame_type(frame: &Value) -> &str {
    frame
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

// The task owns the concrete buffer; both transports borrow it for the same protocol futures.
type Reader<'a> = dyn AsyncBufRead + Unpin + Send + 'a;

/// Framing rules for OMP's stdout.
struct Frames {
    physical: usize,
    logical: usize,
    chunking: bool,
}

impl Frames {
    fn new() -> Self {
        Self {
            physical: PHYSICAL_LIMIT,
            logical: LOGICAL_LIMIT,
            chunking: false,
        }
    }

    /// Applies the limits the ready frame advertised; never above OMP's documented caps.
    fn set_limits(&mut self, physical: usize, logical: usize) -> Result<(), RpcError> {
        if physical == 0 || logical == 0 {
            return Err(protocol("OMP advertised invalid frame limits"));
        }
        self.physical = PHYSICAL_LIMIT.min(physical);
        self.logical = LOGICAL_LIMIT.min(logical);
        Ok(())
    }

    /// Accepts `rpc_chunk` sequences from now on (after protocol 2 was negotiated).
    fn enable_chunking(&mut self) {
        self.chunking = true;
    }

    async fn physical_frame(
        &self,
        reader: &mut Reader<'_>,
        line: &mut Vec<u8>,
    ) -> Result<Value, RpcError> {
        // Decode directly from stdout's buffer. Only a split line needs scratch space,
        // shared by chunks of this logical frame and released before the next one.
        line.clear();
        loop {
            let part = reader
                .fill_buf()
                .await
                .map_err(|e| RpcError::Io(e.to_string()))?
                .split_inclusive(|&b| b == b'\n')
                .next()
                .ok_or(RpcError::Closed)?;
            let n = part.len();
            let complete = part.ends_with(b"\n");
            let size = line.len() + n;
            if size > self.physical || (size == self.physical && !complete) {
                return Err(protocol("a frame exceeds the physical frame limit"));
            }
            let bytes = if complete && line.is_empty() {
                part
            } else {
                line.extend_from_slice(part);
                line.as_slice()
            };
            let frame = complete.then(|| serde_json::from_slice(bytes));
            reader.consume(n);
            if let Some(frame) = frame {
                return frame.map_err(|_| protocol("a frame is not JSON"));
            }
        }
    }

    async fn read(&self, reader: &mut Reader<'_>) -> Result<Value, RpcError> {
        let mut line = Vec::new();
        let mut bytes = Vec::new();
        let mut sequence = None;
        for index in 0.. {
            let mut frame = self.physical_frame(reader, &mut line).await?;
            if frame_type(&frame) != "rpc_chunk" {
                return if index == 0 {
                    Ok(frame)
                } else {
                    Err(protocol("interleaved rpc_chunk sequence"))
                };
            }
            if !self.chunking {
                return Err(protocol(
                    "rpc_chunk frames before protocol 2 was negotiated",
                ));
            }

            // Retain just the sequence identity, never the first chunk's base64 payload.
            let invalid = || protocol("rpc_chunk fields");
            let Some(Value::String(id)) = frame.get_mut("chunkId").map(Value::take) else {
                return Err(invalid());
            };
            let number = |key: &str| {
                frame
                    .get(key)
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or_else(invalid)
            };
            let count = number("count")?;
            let length = number("byteLength")?;
            let actual = number("index")?;
            let data = frame
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            if index == 0 {
                if length > self.logical
                    || id.is_empty()
                    || actual != 0
                    || count == 0
                    || count > length
                {
                    return Err(protocol("rpc_chunk sequence bounds"));
                }
                sequence = Some((id, count, length));
            } else if actual != index || sequence != Some((id, count, length)) {
                return Err(protocol("inconsistent rpc_chunk sequence"));
            }
            BASE64_STANDARD
                .decode_vec(data, &mut bytes)
                .map_err(|_| protocol("invalid base64 chunk"))?;
            if data.is_empty() || bytes.len() > length {
                return Err(protocol("rpc_chunk exceeds its declared length"));
            }
            if index + 1 == count {
                if bytes.len() != length {
                    return Err(protocol("incomplete rpc_chunk data"));
                }
                break;
            }
        }
        drop(line);
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| protocol("reassembled frame is not JSON"))?;
        if frame_type(&value) == "rpc_chunk" {
            return Err(protocol("nested rpc_chunk sequence"));
        }
        Ok(value)
    }

    async fn read_ready(
        &mut self,
        reader: &mut Reader<'_>,
        within: Duration,
        cancel: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<ReadyEvent, RpcError> {
        let first = tokio::select! {
            result = timeout(within, self.read(reader)) => result.map_err(|_| RpcError::Timeout("ready frame"))??,
            _ = cancel.wait_for(|stop| *stop) => return Err(RpcError::Closed),
        };
        if frame_type(&first) != "ready" {
            return Err(protocol("the first frame is not a ready frame"));
        }
        let ready =
            ReadyEvent::deserialize(first).map_err(|_| protocol("malformed ready frame"))?;
        let version = ready
            .protocol_version
            .ok_or_else(|| protocol("ready frame without protocolVersion"))?;
        if version != 1 {
            return Err(RpcError::Protocol(format!(
                "OMP starts with rpc protocol {version}, this hub needs 1"
            )));
        }
        let size = |n: Option<i64>, default| n.map_or(default, |n| usize::try_from(n).unwrap_or(0));
        self.set_limits(
            size(ready.max_frame_bytes, PHYSICAL_LIMIT),
            size(ready.max_reassembled_frame_bytes, LOGICAL_LIMIT),
        )?;
        Ok(ready)
    }
}

/// SDK commands of different kinds share one writer and a single ordered admission point.
pub(crate) struct Prepared {
    pub(crate) kind: &'static str,
    id: String,
    line: Result<Vec<u8>, RpcError>,
}

type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Result<RpcResponse, RpcError>>>>>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// An rpc-ui connection.
pub(crate) struct Rpc {
    writer: AsyncMutex<Option<Writer>>,
    pending: Pending,
    next_id: AtomicU64,
    physical: usize,
    reader: JoinHandle<()>,
    ready: ReadyEvent,
    negotiated: u64,
    dropped_events: Arc<AtomicU64>,
}

impl Rpc {
    #[cfg(test)]
    pub(crate) async fn hold_writer(&self) -> impl Drop {
        self.writer.lock().await
    }

    /// Reads the ready frame (within `ready_within`), which must offer protocol 1, starts the reader
    /// task and negotiates protocol 2 when offered. Events go to `events` when given.
    pub(crate) async fn connect<R, W>(
        reader: R,
        writer: W,
        ready_within: Duration,
        events: Option<mpsc::Sender<Value>>,
    ) -> Result<Self, RpcError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (_keep, cancel) = tokio::sync::watch::channel(false);
        Self::connect_supervised(reader, writer, ready_within, events, cancel).await
    }

    pub(crate) async fn connect_supervised<R, W>(
        reader: R,
        mut writer: W,
        ready_within: Duration,
        events: Option<mpsc::Sender<Value>>,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self, RpcError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let deadline = tokio::time::Instant::now() + ready_within;
        let mut reader = BufReader::new(reader);
        let mut frames = Frames::new();
        let ready = match frames
            .read_ready(&mut reader, ready_within, &mut cancel)
            .await
        {
            Ok(ready) => ready,
            Err(error) => {
                // Keep draining even malformed output while the owning caller reaps its process.
                crate::sys::spawn_detached(async move {
                    let _ = timeout(
                        Duration::from_secs(30),
                        tokio::io::copy(&mut reader, &mut tokio::io::sink()),
                    )
                    .await;
                });
                let _ = timeout(Duration::from_secs(1), writer.shutdown()).await;
                return Err(error);
            }
        };
        let physical = frames.physical;
        let pending: Pending = Arc::default();
        let dropped_events = Arc::new(AtomicU64::new(0));
        let waiters = Arc::clone(&pending);
        let dropped = Arc::clone(&dropped_events);
        let reader = crate::sys::spawn(async move {
            read_loop(&mut reader, frames, waiters, events, dropped).await;
        });
        let rpc = Self {
            writer: AsyncMutex::new(Some(Box::new(writer))),
            pending,
            next_id: AtomicU64::new(0),
            physical,
            reader,
            negotiated: 1,
            ready,
            dropped_events,
        };
        rpc.negotiate(deadline, cancel).await
    }

    async fn negotiate(
        mut self,
        deadline: tokio::time::Instant,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Self, RpcError> {
        if self
            .ready
            .supported_protocol_versions
            .as_deref()
            .is_some_and(|v| v.contains(&2))
        {
            let command = NegotiateProtocolCommand {
                protocol_version: 2,
            };
            let reply = tokio::select! {
                reply = self.call(command, deadline.saturating_duration_since(tokio::time::Instant::now())) => reply,
                _ = cancel.wait_for(|stop| *stop) => Err(RpcError::Closed),
            };
            let reply = match reply {
                Ok(reply) => reply,
                Err(error) => return Err(self.failed_handshake(error).await),
            };
            if !reply.success {
                return Err(self
                    .failed_handshake(protocol("OMP offered protocol 2 but did not confirm it"))
                    .await);
            }
            self.negotiated = 2;
        }
        Ok(self)
    }

    async fn failed_handshake(mut self, error: RpcError) -> RpcError {
        self.end_input().await;
        crate::sys::spawn_detached(async move {
            let _ = timeout(Duration::from_secs(30), &mut self.reader).await;
        });
        error
    }

    pub(crate) fn ready(&self) -> &ReadyEvent {
        &self.ready
    }

    /// The protocol in use: 1, or 2 after negotiation.
    pub(crate) fn protocol(&self) -> u64 {
        self.negotiated
    }

    /// Events dropped because the queue was full or absent.
    pub(crate) fn dropped_events(&self) -> u64 {
        self.dropped_events.load(Ordering::Relaxed)
    }

    pub(crate) fn prepare<C: Command>(&self, command: &C) -> Prepared {
        let id = format!(
            "cataly-{}",
            self.next_id.fetch_add(1, Ordering::Relaxed) + 1
        );
        let line = omp_rpc::encode_command(&id, command)
            .map_err(|e| RpcError::Protocol(e.to_string()))
            .and_then(|value| encode_line(&value, self.physical));
        Prepared {
            kind: C::NAME,
            id,
            line,
        }
    }

    /// Encode each SDK command before entering the shared, non-generic I/O future.
    pub(crate) fn call(
        &self,
        command: impl Command,
        within: Duration,
    ) -> impl Future<Output = Result<RpcResponse, RpcError>> {
        let request = self.prepare(&command);
        drop(command);
        self.reply(request, within)
    }

    async fn reply(&self, request: Prepared, within: Duration) -> Result<RpcResponse, RpcError> {
        self.call_at(request, within, |_| true).await.0
    }

    /// Like [`Rpc::call`], and also returns when the command line was completely written, which is
    /// `None` when nothing reached OMP's stdin. A reply whose echoed command differs from the one
    /// sent ends in a protocol error (HOST req. 30). `before_write` gets the request ID under the
    /// writer lock, before any event for this command can arrive.
    pub(crate) async fn call_at(
        &self,
        request: Prepared,
        within: Duration,
        before_write: impl FnOnce(&str) -> bool,
    ) -> (Result<RpcResponse, RpcError>, Option<Instant>) {
        let deadline = tokio::time::Instant::now() + within;
        let Prepared { kind, id, line } = request;
        let line = match line {
            Ok(line) => line,
            Err(e) => return (Err(e), None),
        };
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone(), tx);
        let forget = || {
            self.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
        };
        if self.reader.is_finished() {
            forget();
            return (Err(RpcError::Closed), None);
        }
        if let Err(e) = timeout(within, self.write(&line, within, || before_write(&id)))
            .await
            .unwrap_or(Err(RpcError::Timeout("write to stdin")))
        {
            forget();
            return (Err(e), None);
        }
        let written = Instant::now();
        drop(line);
        let result = match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(Ok(reply))) if reply.command != kind => Err(protocol(
                "a response echoed a different command than the one sent",
            )),
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(RpcError::Closed),
            Err(_) => {
                forget();
                Err(RpcError::Timeout("response"))
            }
        };
        (result, Some(written))
    }

    /// A dialog closes before this write. Do not acknowledge it until the pipe is flushed.
    pub(crate) async fn send(&self, frame: &ExtensionUiResponse) -> Result<(), RpcError> {
        if self.reader.is_finished() {
            return Err(RpcError::Closed);
        }
        let line = encode_line(frame, self.physical)?;
        self.write(&line, WRITE_TIMEOUT, || true).await
    }

    /// Whether OMP's output ended (the reader task stopped).
    pub(crate) fn closed(&self) -> bool {
        self.reader.is_finished()
    }

    async fn write(
        &self,
        line: &[u8],
        within: Duration,
        before_write: impl FnOnce() -> bool,
    ) -> Result<(), RpcError> {
        let mut guard = self.writer.lock().await;
        let writer = guard.as_mut().ok_or(RpcError::Closed)?;
        if !before_write() {
            return Err(RpcError::Withdrawn);
        }
        timeout(within, async {
            writer.write_all(line).await?;
            writer.flush().await
        })
        .await
        .map_err(|_| RpcError::Timeout("write to stdin"))?
        .map_err(|e| RpcError::Io(e.to_string()))
    }

    /// Closes stdin, OMP's signal to drain and exit. The reader task keeps draining stdout until OMP
    /// closes it.
    pub(crate) async fn end_input(&self) {
        let _ = self.end_input_if(|| true).await;
    }

    /// A failed guard or a busy writer leaves stdin open. Once taken, cleanup owns the process
    /// even if the pipe or remote connection cannot finish its shutdown.
    pub(crate) async fn end_input_if(&self, ready: impl FnOnce() -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let Ok(mut guard) = tokio::time::timeout_at(deadline, self.writer.lock()).await else {
            return false;
        };
        if !ready() {
            return false;
        }
        if let Some(mut writer) = guard.take() {
            let _ = tokio::time::timeout_at(deadline, writer.shutdown()).await;
        }
        true
    }
}

impl Drop for Rpc {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn read_loop(
    reader: &mut Reader<'_>,
    mut frames: Frames,
    pending: Pending,
    events: Option<mpsc::Sender<Value>>,
    dropped: Arc<AtomicU64>,
) {
    let failure = loop {
        let mut frame = match frames.read(reader).await {
            Ok(frame) => frame,
            Err(e) => break e,
        };
        // Correlate before decoding: even a malformed response must fail its own command.
        // Leave notification decoding to the event task, off the path of in-flight replies.
        if frame_type(&frame) != "response" {
            if events.as_ref().is_none_or(|tx| tx.try_send(frame).is_err()) {
                dropped.fetch_add(1, Ordering::Relaxed);
            }
            continue;
        }
        let Some(id) = frame.get("id").and_then(Value::as_str) else {
            continue;
        };
        let waiter = pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        if waiter.is_none()
            && frame.get("command").and_then(Value::as_str) != Some(NegotiateProtocolCommand::NAME)
        {
            continue;
        }
        // Move the already parsed payload around the SDK envelope decoder. Deserializing
        // Value into Value would rebuild every nested array and object in get_state.
        let data = frame
            .get_mut("data")
            .filter(|v| !v.is_null())
            .map(Value::take);
        let mut reply =
            RpcResponse::deserialize(frame).map_err(|_| protocol("malformed OMP response"));
        if let Ok(r) = &mut reply {
            if r.success && r.command == NegotiateProtocolCommand::NAME {
                // Switch framing before reading another line, even if the waiter left.
                if NegotiateProtocolCommand::decode(data).is_ok_and(|n| n.protocol_version == 2) {
                    frames.enable_chunking();
                } else {
                    reply = Err(protocol("OMP offered protocol 2 but did not confirm it"));
                }
            } else {
                r.data = data;
            }
        }
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    };
    let waiters = std::mem::take(&mut *pending.lock().unwrap_or_else(PoisonError::into_inner));
    for waiter in waiters.into_values() {
        let _ = waiter.send(Err(failure.clone()));
    }
}

/// One command line: JSON plus newline, within the physical frame limit.
fn encode_line(frame: &impl serde::Serialize, physical: usize) -> Result<Vec<u8>, RpcError> {
    let mut line = serde_json::to_vec(frame).map_err(|e| RpcError::Protocol(e.to_string()))?;
    line.push(b'\n');
    if line.len() > physical {
        return Err(RpcError::TooLarge);
    }
    Ok(line)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use omp_rpc::{AbortCommand, FollowUpCommand, GetSessionStatsCommand, GetStateCommand};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, duplex};

    fn chunks(payload: &[u8], split: usize) -> [String; 2] {
        let (head, tail) = payload.split_at(split);
        [(0, head), (1, tail)].map(|(index, part)| {
            format!(
                "{}\n",
                json!({
                    "type": "rpc_chunk", "chunkId": "proof", "index": index,
                    "count": 2, "byteLength": payload.len(), "data": crate::sys::base64::encode(part),
                })
            )
        })
    }

    #[tokio::test]
    async fn reassembles_utf8_split_inside_a_character() {
        let payload = r#"{"type":"response","text":"한글"}"#.as_bytes();
        let split = payload.iter().position(|b| !b.is_ascii()).unwrap() + 1;
        let stream = chunks(payload, split).concat();
        let mut frames = Frames::new();
        frames.enable_chunking();
        let frame = frames.read(&mut stream.as_bytes()).await.unwrap();
        assert_eq!(frame["type"], "response");
        assert_eq!(frame["text"], "한글");
    }

    #[tokio::test]
    async fn split_frame_at_the_limit_leaves_the_next_buffered_frame_intact() {
        // Split the UTF-8 character and leave the newline alone with the next frame.
        let mut input = BufReader::with_capacity(5, "\"abc한de\"\n42\n".as_bytes());
        let mut frames = Frames::new();
        frames.set_limits(11, 128).unwrap();
        assert_eq!(frames.read(&mut input).await.unwrap(), "abc한de");
        assert_eq!(frames.read(&mut input).await.unwrap(), 42);
        assert_eq!(frames.read(&mut input).await, Err(RpcError::Closed));
    }

    #[tokio::test]
    async fn rejects_an_event_between_chunks_and_chunks_before_negotiation() {
        let [first, second] = chunks(br#"{"type":"response"}"#, 4);
        let stream = format!("{first}{{\"type\":\"agent_end\"}}\n{second}");
        let mut frames = Frames::new();
        frames.enable_chunking();
        let error = frames.read(&mut stream.as_bytes()).await.unwrap_err();
        assert!(error.to_string().contains("interleaved"), "{error}");
        assert!(
            Frames::new()
                .read(&mut first.as_bytes())
                .await
                .unwrap_err()
                .to_string()
                .contains("negotiated")
        );
    }

    #[tokio::test]
    async fn enforces_physical_and_reassembly_limits() {
        let plain = b"{\"type\":\"response\"}\n";
        let mut frames = Frames::new();
        frames.set_limits(plain.len() - 1, 128).unwrap();
        let error = frames.read(&mut plain.as_slice()).await.unwrap_err();
        assert!(error.to_string().contains("physical"), "{error}");
        let stream = chunks(&plain[..plain.len() - 1], 4).concat();
        let mut frames = Frames::new();
        frames.set_limits(1024, plain.len() - 2).unwrap();
        frames.enable_chunking();
        let error = frames.read(&mut stream.as_bytes()).await.unwrap_err();
        assert!(error.to_string().contains("sequence bounds"), "{error}");
        assert!(frames.set_limits(0, 1).is_err());
    }

    /// A scripted OMP on the far end of a duplex pipe: answers every command by its type, out of
    /// order when asked, and sends an event before each answer.
    pub(crate) async fn fake_omp(
        server: tokio::io::DuplexStream,
        ready: Value,
        answer: fn(&Value) -> Value,
    ) {
        let (read, mut write) = tokio::io::split(server);
        let mut lines = BufReader::new(read).lines();
        write
            .write_all(format!("{ready}\n").as_bytes())
            .await
            .unwrap();
        let mut held: Option<Value> = None;
        while let Ok(Some(line)) = lines.next_line().await {
            let cmd: Value = serde_json::from_str(&line).unwrap();
            let mut reply = answer(&cmd);
            reply["type"] = "response".into();
            reply["id"] = cmd["id"].clone();
            reply["command"] = cmd["type"].clone();
            write
                .write_all(b"{\"type\":\"agent_start\"}\n")
                .await
                .unwrap();
            if cmd["type"] == "get_session_stats" {
                held = Some(reply);
                continue;
            }
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            if let Some(h) = held.take() {
                write.write_all(format!("{h}\n").as_bytes()).await.unwrap();
            }
        }
    }

    fn ready() -> Value {
        json!({"type": "ready", "protocolVersion": 1, "supportedProtocolVersions": [1, 2],
               "maxFrameBytes": 1_048_576, "maxReassembledFrameBytes": 67_108_864})
    }

    fn answer(cmd: &Value) -> Value {
        match cmd["type"].as_str() {
            Some("negotiate_protocol") => json!({"success": true, "data": {"protocolVersion": 2}}),
            Some("abort") => json!({"success": false, "error": "Unknown command: abort"}),
            _ => json!({"success": true, "data": {"echo": cmd["type"]}}),
        }
    }

    #[tokio::test]
    async fn malformed_responses_are_not_confirmed_refusals_or_successes() {
        for fields in [
            json!({"success": true, "data": null, "command": null}),
            json!({"success": "true", "data": {"nested": [1, "two", null]}, "command": "get_state"}),
            json!({"success": false, "error": 42, "command": "get_state"}),
        ] {
            let mut response = fields;
            response["type"] = "response".into();
            response["id"] = "request".into();
            let stream = format!("{response}\n");
            let pending: Pending = Arc::default();
            let (tx, rx) = oneshot::channel();
            pending.lock().unwrap().insert("request".into(), tx);
            read_loop(
                &mut stream.as_bytes(),
                Frames::new(),
                pending,
                None,
                Arc::new(AtomicU64::new(0)),
            )
            .await;
            assert!(matches!(rx.await.unwrap(), Err(RpcError::Protocol(_))));
        }
    }

    #[tokio::test]
    async fn negotiation_enables_chunking_without_a_waiter() {
        let response = json!({"type": "response", "id": "request", "success": true,
                              "command": "get_state", "data": {"nested": [1, 2, 3]}});
        let payload = serde_json::to_vec(&response).unwrap();
        let stream = format!(
            "{}\n{}",
            json!({"type": "response", "id": "gone", "success": true,
                   "command": "negotiate_protocol", "data": {"protocolVersion": 2}}),
            chunks(&payload, payload.len() / 2).concat()
        );
        let pending: Pending = Arc::default();
        let (tx, rx) = oneshot::channel();
        pending.lock().unwrap().insert("request".into(), tx);
        read_loop(
            &mut stream.as_bytes(),
            Frames::new(),
            pending,
            None,
            Arc::new(AtomicU64::new(0)),
        )
        .await;
        let reply = rx.await.unwrap().unwrap();
        assert!(reply.success);
        assert_eq!(reply.data.as_ref(), response.get("data"));
        assert_eq!(reply.command, "get_state");
    }

    #[tokio::test]
    async fn correlates_out_of_order_answers_and_forwards_events() {
        let (client, server) = duplex(1 << 16);
        tokio::spawn(fake_omp(server, ready(), answer));
        let (read, write) = tokio::io::split(client);
        let (tx, mut rx) = mpsc::channel(16);
        let rpc = Arc::new(
            Rpc::connect(read, write, Duration::from_secs(5), Some(tx))
                .await
                .unwrap(),
        );
        assert_eq!(rpc.protocol(), 2);
        assert_eq!(rpc.ready().max_frame_bytes, Some(1_048_576));
        let held = {
            let rpc = Arc::clone(&rpc);
            tokio::spawn(async move { rpc.call(GetSessionStatsCommand {}, RESPONSE_TIMEOUT).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let second = rpc
            .call(GetStateCommand {}, RESPONSE_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(second.data.unwrap()["echo"], "get_state");
        let first = held.await.unwrap().unwrap();
        assert_eq!(
            first.data.unwrap()["echo"],
            "get_session_stats",
            "answered after the later call"
        );
        let refused = rpc.call(AbortCommand {}, RESPONSE_TIMEOUT).await.unwrap();
        assert!(!refused.success && refused.error.unwrap().contains("Unknown"));
        assert_eq!(rx.recv().await.unwrap()["type"], "agent_start");
    }

    #[tokio::test]
    async fn withdrawing_while_waiting_for_the_writer_sends_no_command() {
        let (client, server) = duplex(1 << 16);
        tokio::spawn(fake_omp(server, ready(), answer));
        let (read, write) = tokio::io::split(client);
        let (tx, mut events) = mpsc::channel(8);
        let rpc = Rpc::connect(read, write, RESPONSE_TIMEOUT, Some(tx))
            .await
            .unwrap();
        // The fake emits agent_start for each line, including negotiation.
        events.recv().await.unwrap();
        let writer = rpc.writer.lock().await;
        let ready = std::cell::Cell::new(true);
        let (result, ()) = tokio::join!(
            biased;
            rpc.call_at(rpc.prepare(&FollowUpCommand { message: "later".into(), images: None }), RESPONSE_TIMEOUT, |_| ready.get()),
            async {
                ready.set(false);
                drop(writer);
            }
        );
        assert_eq!(result, (Err(RpcError::Withdrawn), None));
        rpc.call(GetStateCommand {}, RESPONSE_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(events.len(), 1, "only get_state reached OMP");
    }

    #[tokio::test]
    async fn closed_output_fails_pending_calls_and_v1_stays_v1() {
        let (client, server) = duplex(1 << 16);
        let (read, write) = tokio::io::split(client);
        let (server_read, mut server_write) = tokio::io::split(server);
        server_write
            .write_all(b"{\"type\":\"ready\",\"protocolVersion\":1}\n")
            .await
            .unwrap();
        let rpc = Rpc::connect(read, write, Duration::from_secs(5), None)
            .await
            .unwrap();
        assert_eq!(rpc.protocol(), 1);
        let call = rpc.call(GetStateCommand {}, RESPONSE_TIMEOUT);
        let close = async {
            let mut lines = BufReader::new(server_read).lines();
            lines.next_line().await.unwrap();
            drop(server_write);
        };
        let (result, ()) = tokio::join!(call, close);
        assert_eq!(result.unwrap_err(), RpcError::Closed);
    }

    #[tokio::test]
    async fn a_non_ready_first_frame_or_protocol_two_start_is_refused() {
        for first in [
            r#"{"type":"agent_start"}"#,
            r#"{"type":"ready","protocolVersion":2}"#,
        ] {
            let (client, server) = duplex(1 << 12);
            let (read, write) = tokio::io::split(client);
            let (_r, mut w) = tokio::io::split(server);
            w.write_all(format!("{first}\n").as_bytes()).await.unwrap();
            let result = Rpc::connect(read, write, Duration::from_secs(5), None).await;
            assert!(matches!(result, Err(RpcError::Protocol(_))), "{first}");
        }
        let (client, _server) = duplex(1 << 12);
        let (read, write) = tokio::io::split(client);
        let result = Rpc::connect(read, write, Duration::from_millis(50), None).await;
        assert!(matches!(result, Err(RpcError::Timeout(_))));
    }
}
