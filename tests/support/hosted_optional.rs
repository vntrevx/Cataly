//! Offline fixtures for conditional stock surfaces; no owner profile or external MCP service.
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::hosted_harness::{Hosted, WAIT};
use crate::hosted_surface::{Purpose, Surface};
use crate::policy::{self, Role};

fn node() -> PathBuf {
    let executable = format!("node{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|dir| dir.join(&executable))
        .find(|path| path.is_file())
        .expect("Node is installed on the contract runner")
}

// Record process startup before receiving any RPC, even if the client never opens a document.
const LSP: &str = r"
import { writeFileSync } from 'node:fs';
writeFileSync(new URL('lsp-started', import.meta.url), 'started');
let pending = Buffer.alloc(0);
for await (const chunk of process.stdin) {
  pending = Buffer.concat([pending, chunk]);
  for (;;) {
    const split = pending.indexOf('\r\n\r\n');
    if (split < 0) break;
    const length = Number(/Content-Length: (\d+)/i.exec(pending.toString('ascii', 0, split))[1]);
    const end = split + 4 + length;
    if (pending.length < end) break;
    const { id, method, params } = JSON.parse(pending.toString('utf8', split + 4, end));
    pending = pending.subarray(end);
    if (method === 'exit') process.exit(0);
    if (id === undefined) continue;
    let result = null;
    if (method === 'initialize') {
      writeFileSync(new URL('initialize.json', import.meta.url), JSON.stringify(params));
      result = { capabilities: { hoverProvider: true, textDocumentSync: 1 } };
    }
    if (method === 'textDocument/hover' && /\/sample\.(catalyprobe|rs)$/.test(params.textDocument.uri)) {
      result = { contents: 'offline-hover-witness' };
    }
    const body = JSON.stringify({ jsonrpc: '2.0', id, result });
    process.stdout.write(`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
  }
}
";

pub(crate) fn lsp_fixture(host: &Hosted) -> PathBuf {
    let work = host.hub.root.join("work");
    let script = work.join("probe.mjs");
    std::fs::write(&script, LSP).unwrap();
    std::fs::write(
        host.hub.root.join("agent/lsp.json"),
        json!({"servers": {"cataly-probe": {
            "command": node(), "args": [script], "rootMarkers": ["probe.mjs"],
            "fileTypes": [".catalyprobe"], "languageId": "catalyprobe",
        }}})
        .to_string(),
    )
    .unwrap();
    work.join("lsp-started")
}

pub(crate) fn rust_lsp_fixture(host: &Hosted, options: Option<&Value>) -> PathBuf {
    let work = host.hub.root.join("work");
    let script = work.join("probe.mjs");
    std::fs::write(&script, LSP).unwrap();
    std::fs::write(work.join("rust-analyzer.toml"), "").unwrap();
    std::fs::write(work.join("sample.rs"), "fn sample() {}\n").unwrap();
    let mut server = json!({"command": node(), "args": [script]});
    if let Some(options) = options {
        server["initOptions"] = options.clone();
    }
    std::fs::write(
        work.join(".omp/lsp.json"),
        json!({"servers": {"rust-analyzer": server}}).to_string(),
    )
    .unwrap();
    work.join("initialize.json")
}

// A real stdio MCP server, using only Node's standard library. Discovery waits on a file event,
// not a sleep, so the test can prove registration happened after the hosted session was live.
const MCP: &str = r"
import { createInterface } from 'node:readline';
import { existsSync, watch, writeFileSync } from 'node:fs';
const gate = 'browser-ready';
writeFileSync('browser-started', 'started');
async function ready() {
  if (existsSync(gate)) return;
  await new Promise(resolve => {
    const finish = () => { if (existsSync(gate)) { watcher.close(); resolve(); } };
    const watcher = watch('.', finish);
    finish();
  });
}
const lines = createInterface({ input: process.stdin });
for await (const line of lines) {
  const request = JSON.parse(line);
  if (request.id === undefined) continue;
  let result;
  switch (request.method) {
    case 'initialize':
      result = { protocolVersion: '2024-11-05', capabilities: { tools: {} }, serverInfo: { name: 'offline-browser', version: '1' } };
      break;
    case 'tools/list':
      writeFileSync('browser-listing', 'tools/list');
      await ready();
      result = { tools: [{ name: 'inspect', description: 'Offline browser capability fixture.', inputSchema: { type: 'object', properties: {} } }] };
      break;
    case 'tools/call':
      result = { content: [{ type: 'text', text: 'offline fixture' }] };
      break;
    case 'ping':
      result = {};
      break;
    default:
      process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: request.id, error: { code: -32601, message: 'Method not found' } }) + '\n');
      continue;
  }
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: request.id, result }) + '\n');
}
";

pub(crate) fn browser_fixture(host: &Hosted, ready: bool) -> PathBuf {
    let root = &host.hub.root;
    // Both reference and hosted sessions use this folder. Keep Windows paths out of argv.
    let work = root.join("work");
    let gate = work.join("browser-ready");
    std::fs::write(work.join("browser.mjs"), MCP).unwrap();
    if ready {
        std::fs::write(&gate, "ready").unwrap();
    }
    std::fs::write(
        root.join("agent/mcp.json"),
        json!({"mcpServers": {"browser": {
            "type": "stdio", "command": node(), "cwd": work, "args": ["browser.mjs"],
            "instructions": false, "timeout": 15000,
        }}})
        .to_string(),
    )
    .unwrap();
    gate
}

pub(crate) fn main_surface(host: &Hosted, from: usize) -> Surface {
    host.hub.until(WAIT, || {
        host.model
            .bodies()
            .iter()
            .skip(from)
            .map(Surface::parse)
            .find(|surface| {
                surface.purpose == Purpose::Coding
                    && surface.agent.as_ref().is_some_and(|a| a.kind == "main")
            })
    })
}

pub(crate) fn child_surface(host: &Hosted, name: &str) -> Surface {
    host.hub.until(WAIT, || {
        host.approve("nested-witness");
        host.model
            .bodies()
            .iter()
            .map(Surface::parse)
            .find(|surface| {
                surface.purpose == Purpose::Coding
                    && surface.agent.as_ref().is_some_and(|a| {
                        a.kind == "sub" && (a.name.contains(name) || a.id.contains(name))
                    })
            })
    })
}

pub(crate) fn print_profile(host: &Hosted, role: Role, extra: &[&str]) -> Surface {
    let mut overlay = serde_json::Map::new();
    policy::apply(&mut overlay, role, policy::Eval::Deny);
    let path = host.hub.root.join("optional-overlay.json");
    std::fs::write(&path, Value::Object(overlay).to_string()).unwrap();
    let selection = policy::selection(role);
    let mut args = vec![
        "--print",
        "--no-session",
        "--no-skills",
        "--no-rules",
        "--no-context-files",
        "--model=fake/primary",
        "--config",
        path.to_str().unwrap(),
    ];
    if let Some(selection) = selection.as_deref() {
        args.extend(["--tools", selection, "--approval-mode", "always-ask"]);
    }
    args.extend(extra);
    args.push("Record this conditional tool surface.");
    host.stock(&args);
    main_surface(host, 0)
}
