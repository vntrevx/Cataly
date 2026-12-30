//! Newline-delimited ACP over agy's pipes. Only setup and configuration calls wait for
//! replies. A prompt's completion belongs on the same ordered stream as its updates.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::proto::{Line, read_line};

const FRAME_LIMIT: usize = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(15);
const PROMPT: &str = "prompt";
const CLOSED: &str = "agy ACP connection closed";

/// Do not expose the agent's arbitrary message or data in a host error.
pub(super) fn error(error: &Value) -> String {
    match error.get("code").and_then(Value::as_i64) {
        Some(-32_000) => "agy authentication required; run `agy login`".into(),
        Some(code) => format!("agy ACP request failed (code {code})"),
        None => "invalid agy ACP error".into(),
    }
}

#[derive(Default)]
struct Pending {
    next_id: u64,
    queries: HashMap<u64, oneshot::Sender<Value>>,
    prompt: bool,
    closed: bool,
}

pub(super) struct Client {
    stdin: Mutex<Option<ChildStdin>>,
    pending: Arc<Mutex<Pending>>,
    reader: JoinHandle<()>,
    timeout: Duration,
}

impl Client {
    pub(super) fn new(stdin: ChildStdin, stdout: ChildStdout) -> (Self, mpsc::Receiver<Value>) {
        let (events, rx) = mpsc::channel(64);
        let pending = Arc::new(Mutex::new(Pending::default()));
        let calls = Arc::clone(&pending);
        let reader = crate::sys::spawn(async move {
            let mut stdout = BufReader::new(stdout);
            while let Line::Text(line) = read_line(&mut stdout, FRAME_LIMIT).await {
                let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                    break;
                };
                let id = frame.get("id");
                if frame.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
                    || id.is_some_and(|v| !v.is_string() && !v.is_i64() && !v.is_u64())
                {
                    break;
                }
                // The agent has its own request ID space: even a matching ID on a
                // permission request must never satisfy one of our queries.
                if let Some(method) = frame.get("method") {
                    if !method.is_string()
                        || frame.get("result").is_some()
                        || frame.get("error").is_some()
                    {
                        break;
                    }
                } else {
                    let err = frame.get("error");
                    if frame.get("result").is_some() == err.is_some()
                        || err.is_some_and(|e| e.get("code").and_then(Value::as_i64).is_none())
                    {
                        break;
                    }
                    if let Some(id) = id.and_then(Value::as_u64) {
                        if let Some(tx) = calls.lock().await.queries.remove(&id) {
                            let _ = tx.send(frame);
                        }
                        continue;
                    }
                    if id.and_then(Value::as_str) != Some(PROMPT)
                        || !std::mem::take(&mut calls.lock().await.prompt)
                    {
                        break;
                    }
                }
                if events.send(frame).await.is_err() {
                    break;
                }
            }
            let mut calls = calls.lock().await;
            calls.closed = true;
            calls.queries.clear();
        });
        let client = Self {
            stdin: Mutex::new(Some(stdin)),
            pending,
            reader,
            // During binding the host owns the deadline and classifies a timeout
            // for the normal session recovery path.
            timeout: crate::host::startup::STARTUP_BUDGET,
        };
        (client, rx)
    }

    pub(super) fn bound(&mut self) {
        self.timeout = TIMEOUT;
    }

    pub(super) async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut pending = self.pending.lock().await;
            if pending.closed {
                return Err(CLOSED.into());
            }
            pending.next_id += 1;
            let id = pending.next_id;
            pending.queries.retain(|_, tx| !tx.is_closed());
            pending.queries.insert(id, tx);
            id
        };
        let reply = timeout(self.timeout, async {
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
                .await?;
            rx.await.map_err(|_| CLOSED.to_owned())
        })
        .await
        .unwrap_or_else(|_| Err("agy ACP request timed out".into()));
        if reply.is_err() {
            self.pending.lock().await.queries.remove(&id);
        }
        let mut frame = reply?;
        if let Some(err) = frame.get("error") {
            return Err(error(err));
        }
        frame
            .get_mut("result")
            .map(Value::take)
            .ok_or_else(|| "invalid agy ACP response".into())
    }

    pub(super) async fn prompt(&self, params: Value) -> Result<(), String> {
        self.send(json!({
            "jsonrpc": "2.0", "id": PROMPT, "method": "session/prompt", "params": params
        }))
        .await
    }

    pub(super) async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    pub(super) async fn answer(&self, id: Value, result: Value) -> Result<(), String> {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .await
    }

    pub(super) async fn unsupported(&self, id: &Value) -> Result<(), String> {
        self.send(json!({
            "jsonrpc": "2.0", "id": id,
            "error": {"code": -32601, "message": "Method not found"}
        }))
        .await
    }

    async fn send(&self, frame: Value) -> Result<(), String> {
        let mut line = serde_json::to_vec(&frame).map_err(|_| "cannot encode agy ACP frame")?;
        if line.len() > FRAME_LIMIT {
            return Err("agy ACP frame too large".into());
        }
        line.push(b'\n');
        timeout(self.timeout, async {
            let mut slot = self.stdin.lock().await;
            let mut pending = self.pending.lock().await;
            if pending.closed {
                return Err(CLOSED.into());
            }
            let prompt = frame.get("method").is_some()
                && frame.get("id").and_then(Value::as_str) == Some(PROMPT);
            if prompt && pending.prompt {
                return Err("agy already has a prompt in progress".into());
            }
            // A cancelled or failed partial write must not prefix the next frame.
            let mut stdin = slot.take().ok_or(CLOSED)?;
            pending.prompt |= prompt;
            drop(pending);
            stdin.write_all(&line).await.map_err(|_| CLOSED)?;
            stdin.flush().await.map_err(|_| CLOSED)?;
            *slot = Some(stdin);
            Ok(())
        })
        .await
        .map_err(|_| "agy ACP write timed out")?
    }

    pub(super) async fn shutdown(&self) {
        self.stdin.lock().await.take();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
    }
}
