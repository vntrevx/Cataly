//! Private stdio MCP child of AGY. Only the hub's authenticated role tool crosses this boundary.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::client::{Client, ClientError};
use crate::hub::bridge;

pub(super) const ENV: &str = "CATALY_AGY_MCP";
pub(crate) const SERVER_NAME: &str = "cataly";

/// One ACP `mcpServers` entry. Neither the launch token nor the reconnect key goes on argv.
pub(crate) fn server(
    socket: &Path,
    token: &str,
    handle: &str,
    model: &str,
) -> Result<Value, String> {
    // AGY spawns the child, so /proc/self/exe would run AGY. The hub PID
    // keeps the running image addressable even if an update replaces its file.
    #[cfg(target_os = "linux")]
    let exe = PathBuf::from(format!("/proc/{}/exe", std::process::id()));
    #[cfg(not(target_os = "linux"))]
    let exe = std::env::current_exe().map_err(|e| format!("locating Cataly: {e}"))?;
    let command = exe.to_str().ok_or("Cataly's path is not UTF-8")?;
    let socket = socket.to_str().ok_or("Cataly's socket path is not UTF-8")?;
    let config = json!({"socket": socket, "token": token, "handle": handle, "model": model});
    Ok(json!({
        "name": SERVER_NAME, "command": command, "args": [],
        "env": [{"name": ENV, "value": config.to_string()}]
    }))
}

#[derive(Deserialize)]
struct Launch {
    socket: PathBuf,
    token: String,
    handle: String,
    model: String,
}

impl Launch {
    fn hello(&self, key: Option<&str>) -> Result<(Client, Value), ClientError> {
        let mut client = Client::connect(&self.socket)?;
        let params = json!({
            "agent": "agy", "ext": bridge::PROTOCOL, "renamed_tools": true,
            "handle": self.handle, "model": self.model, "key": key,
            "token": key.is_none().then_some(&self.token),
        });
        let welcome = client.call(bridge::HELLO, params, Duration::from_secs(5))?;
        Ok((client, welcome))
    }
}

#[derive(Deserialize)]
struct Welcome {
    key: String,
    role: String,
    tools: [Value; 1],
}

fn content(text: &str, error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": error})
}

impl Welcome {
    fn list(&self) -> Value {
        let [tool] = &self.tools;
        // Both role tools multiplex reads and writes; neither is safe to auto-approve.
        json!({"tools": [{
            "name": tool["name"], "description": tool["description"],
            "inputSchema": tool["parameters"], "annotations": {"readOnlyHint": false}
        }]})
    }

    fn call(&self, launch: &Launch, call: &str, input: &Value, received: i64) -> Value {
        let [tool] = &self.tools;
        let Ok((mut client, welcome)) = launch.hello(Some(&self.key)) else {
            return content("Cataly bridge unavailable; the call was not sent", true);
        };
        if welcome.get("role").and_then(Value::as_str) != Some(self.role.as_str()) {
            return content("Cataly role changed; the call was not sent", true);
        }
        let op = input["op"].as_str().unwrap_or_default();
        let ms = tool["op_timeout_ms"]
            .get(op)
            .and_then(Value::as_u64)
            .or_else(|| tool["timeout_ms"].as_u64())
            .unwrap_or(5_000);
        let params =
            json!({"tool": tool["name"], "call": call, "input": input, "received": received});
        if let Ok(reply) = client.call("bridge.tool", params, Duration::from_millis(ms))
            && let Some(text) = reply.get("text").and_then(Value::as_str)
            && let Some(error) = reply.get("error").and_then(Value::as_bool)
        {
            return content(text, error);
        }
        let check = tool["result_op"].as_str().map_or_else(
            || "Check the result before repeating it.".to_owned(),
            |op| format!("Check with op={op}, call={call} before repeating it."),
        );
        content(&format!("Cataly call may still be running. {check}"), true)
    }
}

struct Server {
    launch: Launch,
    welcome: Option<Welcome>,
    // MCP request IDs are unique only within this stdio session, unlike hub tool call IDs.
    nonce: String,
}

impl Server {
    fn request(
        &mut self,
        id: &Value,
        method: &str,
        params: &Value,
        received: i64,
    ) -> Result<Value, (i32, &'static str)> {
        if method == "ping" {
            return Ok(json!({}));
        }
        if method == "initialize" && self.welcome.is_none() {
            let version = match params["protocolVersion"].as_str() {
                Some(v @ ("2024-11-05" | "2025-03-26" | "2025-06-18")) => v,
                Some(_) => "2025-11-25",
                None => return Err((-32602, "Missing protocolVersion")),
            };
            let (_, answer) = self
                .launch
                .hello(None)
                .map_err(|_| (-32603, "Cataly unavailable"))?;
            self.welcome = Some(
                serde_json::from_value(answer)
                    .map_err(|_| (-32603, "Cataly refused the bridge"))?,
            );
            return Ok(json!({
                "protocolVersion": version, "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")}
            }));
        }
        let welcome = self.welcome.as_ref().ok_or((-32600, "Initialize first"))?;
        match method {
            "tools/list" => Ok(welcome.list()),
            "tools/call" => {
                let [tool] = &welcome.tools;
                let input = &params["arguments"];
                if params["name"] != tool["name"] || !input.is_object() {
                    return Err((-32602, "Invalid tool name or arguments"));
                }
                let call = format!("agy-{}-{id}", self.nonce);
                Ok(welcome.call(&self.launch, &call, input, received))
            }
            _ => Err((-32601, "Method not found")),
        }
    }
}

#[derive(Deserialize)]
struct Request {
    jsonrpc: String,
    method: String,
    id: Option<Value>,
    #[serde(default)]
    params: Value,
}

pub(super) fn run(config: &OsStr) -> io::Result<()> {
    let launch = config
        .to_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| io::Error::other("invalid private MCP configuration"))?;
    let server = Server {
        launch,
        welcome: None,
        nonce: crate::host::random_hex(16),
    };
    // Keep reading cancellation notifications while a previous tool waits on
    // the hub. Only the worker dispatches calls, in their original order.
    let pending = Mutex::new(HashSet::new());
    let (tx, rx) = mpsc::sync_channel(8);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| dispatch(server, rx, &pending));
        let result = read(&tx, &pending);
        drop(tx);
        result?;
        worker
            .join()
            .map_err(|_| io::Error::other("MCP worker stopped"))?
    })
}

fn read(tx: &mpsc::SyncSender<(i64, Request)>, pending: &Mutex<HashSet<Value>>) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    let limit = crate::proto::MAX_LINE as u64 + 1;
    loop {
        line.clear();
        let size = input.by_ref().take(limit).read_until(b'\n', &mut line)?;
        if size == 0 {
            pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            return Ok(());
        }
        if !line.ends_with(b"\n") {
            return Err(io::Error::other("invalid or oversized MCP frame"));
        }
        let received = crate::sys::now_ms();
        let request = match serde_json::from_slice::<Request>(&line) {
            Ok(request) if request.jsonrpc == "2.0" => request,
            Err(e) if !e.is_data() => {
                respond(&Value::Null, Err((-32700, "Parse error")))?;
                continue;
            }
            _ => {
                respond(&Value::Null, Err((-32600, "Invalid request")))?;
                continue;
            }
        };
        let mut queued = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(id) = &request.id else {
            if request.method == "notifications/cancelled"
                && let Some(cancelled) = request.params.get("requestId")
            {
                queued.remove(cancelled);
            }
            continue;
        };
        if !(id.is_string() || id.is_i64() || id.is_u64()) || !queued.insert(id.clone()) {
            respond(&Value::Null, Err((-32600, "Invalid request ID")))?;
            continue;
        }
        if let Err(e) = tx.try_send((received, request)) {
            let rejected = match e {
                mpsc::TrySendError::Full((_, request)) => request,
                mpsc::TrySendError::Disconnected(_) => {
                    return Err(io::Error::other("MCP worker stopped"));
                }
            };
            let id = rejected.id.unwrap_or_default();
            queued.remove(&id);
            respond(&id, Err((-32000, "Cataly MCP busy; call not sent")))?;
        }
    }
}

fn dispatch(
    mut server: Server,
    rx: mpsc::Receiver<(i64, Request)>,
    pending: &Mutex<HashSet<Value>>,
) -> io::Result<()> {
    for (received, request) in rx {
        let Some(id) = &request.id else { continue };
        if !pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id)
        {
            continue;
        }
        respond(
            id,
            server.request(id, &request.method, &request.params, received),
        )?;
    }
    Ok(())
}

fn respond(id: &Value, result: Result<Value, (i32, &'static str)>) -> io::Result<()> {
    let response = match result {
        Ok(value) => json!({"jsonrpc": "2.0", "id": id, "result": value}),
        Err((code, message)) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    };
    let mut output = io::stdout().lock();
    writeln!(output, "{response}")?;
    output.flush()
}
