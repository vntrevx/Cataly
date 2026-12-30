//! Cataly's private AGY delivery and answer journal, not the agent's conversation.
//! Only the fields used by the shared transcript readers are recorded here.

use std::fs::File;
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::StartSpec;
use crate::omp::{launch::Target, transcript};
use crate::sys::fs;

const FORMAT: &str = "agy-v1";
const HEADER_LIMIT: u64 = 64 * 1024;
const ENTRY_LIMIT: u64 = 8 * 1024 * 1024;
const FILE_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Serialize)]
struct Entry<'a> {
    id: String,
    #[serde(rename = "parentId")]
    parent: Option<String>,
    #[serde(flatten)]
    record: Record<'a>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Record<'a> {
    ModelChange { model: &'a str },
    Message { message: Value },
}

fn parent(count: u64) -> Option<String> {
    (count != 0).then(|| format!("agy-{count}"))
}

fn encode(count: u64, record: Record<'_>) -> Result<Vec<u8>, String> {
    let mut line = serde_json::to_vec(&Entry {
        id: format!("agy-{}", count + 1),
        parent: parent(count),
        record,
    })
    .map_err(|e| e.to_string())?;
    line.push(b'\n');
    if line.len() as u64 > ENTRY_LIMIT {
        return Err("AGY journal entry exceeds the transcript limit".into());
    }
    Ok(line)
}

// Resume only the local chain, selector and turn boundary. Never reconstruct or replay content.
#[derive(Deserialize)]
struct Link {
    id: String,
    #[serde(rename = "parentId")]
    parent: Value,
    #[serde(rename = "type")]
    kind: String,
    model: Option<String>,
    message: Option<MessageKind>,
}

#[derive(Deserialize)]
struct MessageKind {
    role: String,
}

fn header(reader: &mut impl BufRead, session: &str) -> Result<PathBuf, String> {
    let mut line = Vec::new();
    reader
        .take(HEADER_LIMIT)
        .read_until(b'\n', &mut line)
        .map_err(|e| e.to_string())?;
    let invalid = "invalid AGY journal header";
    let head: Value = serde_json::from_slice(&line).map_err(|_| invalid)?;
    if line.last() != Some(&b'\n')
        || head.get("type").and_then(Value::as_str) != Some("session")
        || head.get("catalyJournal").and_then(Value::as_str) != Some(FORMAT)
        || head.get("id").and_then(Value::as_str) != Some(session)
    {
        return Err(invalid.into());
    }
    head.get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| invalid.into())
}

pub(super) fn is_agy(path: &Path) -> Result<bool, String> {
    let Some(dir) = path
        .parent()
        .filter(|p| p.ends_with(transcript::AGY_JOURNAL_DIR))
    else {
        return Ok(false);
    };
    fs::check_private_dir(dir).map_err(|e| e.to_string())?;
    let session = path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(transcript::session_file_id)
        .ok_or("invalid AGY journal name")?;
    let (file, _) = fs::private_reader(path)
        .map_err(|e| e.to_string())?
        .ok_or("missing AGY journal")?;
    header(&mut BufReader::new(file), session)?;
    Ok(true)
}

fn check_model(model: &str) -> Result<(), String> {
    if !model.starts_with("agy/") || !transcript::model_selector(model) {
        return Err("invalid AGY model selector".into());
    }
    Ok(())
}

fn create(root: &Path, cwd: &Path, session: &str, model: &str) -> Result<PathBuf, String> {
    check_model(model)?;
    let stamp = format!("{:.3}", jiff::Timestamp::now()).replace([':', '.'], "-");
    let name = format!("{stamp}_{session}.jsonl");
    if transcript::session_file_id(&name) != Some(session)
        || !session
            .bytes()
            .enumerate()
            .all(|(i, b)| (b == b'-') == matches!(i, 8 | 13 | 18 | 23))
    {
        return Err("AGY did not return a UUID sessionId".into());
    }
    fs::check_private_dir(root).map_err(|e| e.to_string())?;
    let dir = root.join(transcript::AGY_JOURNAL_DIR);
    fs::ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    // A second timestamp must not give an existing native session a fresh receipt chain.
    for sibling in dir.read_dir().map_err(|e| e.to_string())? {
        let sibling = sibling.map_err(|e| e.to_string())?.file_name();
        if sibling.to_str().and_then(transcript::session_file_id) == Some(session) {
            return Err("AGY returned an existing sessionId for a fresh session".into());
        }
    }
    let path = dir.canonicalize().map_err(|e| e.to_string())?.join(name);
    let cwd = cwd.to_str().ok_or("non-UTF-8 AGY working directory")?;
    let head = json!({"type":"session", "id":session, "cwd":cwd, "catalyJournal":FORMAT});
    let mut initial = format!("{head}\n").into_bytes();
    if initial.len() as u64 > HEADER_LIMIT {
        return Err("AGY journal header exceeds the transcript limit".into());
    }
    initial.extend(encode(0, Record::ModelChange { model })?);
    fs::create_atomic(&path, &initial).map_err(|e| e.to_string())?;
    Ok(path)
}

pub(super) struct Journal {
    path: PathBuf,
    file: File,
    len: u64,
    count: u64,
    selector: String,
}

impl Journal {
    pub(super) fn open(spec: &StartSpec, session_id: &str, model: &str) -> Result<Self, String> {
        let cwd = spec.cwd.canonicalize().map_err(|e| e.to_string())?;
        let path = match (&spec.target, spec.expected_id.as_deref()) {
            (Target::Fresh(root), None) => create(root, &cwd, session_id, model)?,
            (Target::Resume(path), Some(id)) if id == session_id && is_agy(path)? => path.clone(),
            _ => return Err("AGY session does not match the requested journal".into()),
        };
        let file = fs::open_append_private(&path).map_err(|e| e.to_string())?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        if len > FILE_LIMIT {
            return Err("AGY journal exceeds the transcript limit".into());
        }
        let mut reader = BufReader::new((&file).take(len));
        if header(&mut reader, session_id)? != cwd {
            return Err("AGY journal belongs to another working directory".into());
        }
        let mut selector = String::new();
        let mut line = Vec::new();
        let mut count = 0_u64;
        let mut unanswered = false;
        loop {
            line.clear();
            let n = reader
                .by_ref()
                .take(ENTRY_LIMIT)
                .read_until(b'\n', &mut line)
                .map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            let invalid = "invalid AGY journal chain";
            let entry: Link = serde_json::from_slice(&line).map_err(|_| invalid)?;
            if line.last() != Some(&b'\n')
                || entry.id != format!("agy-{}", count + 1)
                || entry.parent != json!(parent(count))
            {
                return Err(invalid.into());
            }
            match entry.kind.as_str() {
                "model_change" => {
                    selector = entry.model.ok_or(invalid)?;
                    check_model(&selector)?;
                }
                "message" if !selector.is_empty() => {
                    unanswered = entry.message.ok_or(invalid)?.role == "user";
                }
                _ => return Err(invalid.into()),
            }
            count += 1;
        }
        if count == 0 {
            return Err("AGY journal has no initial model".into());
        }
        let mut journal = Self {
            path,
            file,
            len,
            count,
            selector,
        };
        // The process may have exited after acceptance but before receiving a terminal frame.
        if unanswered {
            journal.unanswered()?;
        }
        journal.model(model)?;
        Ok(journal)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn accepted(&mut self, text: &str) -> Result<(), String> {
        self.append(Record::Message {
            message: json!({"role":"user", "content":text}),
        })
    }

    pub(super) fn unanswered(&mut self) -> Result<(), String> {
        self.append(Record::Message {
            message: json!({
                "role":"assistant", "content":"", "stopReason":transcript::AGY_NO_ANSWER
            }),
        })
    }

    pub(super) fn answer(&mut self, text: &str, model: &str, at_ms: i64) -> Result<(), String> {
        self.model(model)?;
        self.append(Record::Message {
            message: json!({
                "role":"assistant", "content":text, "timestamp":at_ms, "stopReason":"stop"
            }),
        })
    }

    pub(super) fn model(&mut self, model: &str) -> Result<(), String> {
        if self.selector != model {
            check_model(model)?;
            self.append(Record::ModelChange { model })?;
            model.clone_into(&mut self.selector);
        }
        Ok(())
    }

    fn append(&mut self, record: Record<'_>) -> Result<(), String> {
        let line = encode(self.count, record)?;
        let n = line.len() as u64;
        if self.len + n > FILE_LIMIT {
            return Err("AGY journal exceeds the transcript limit".into());
        }
        if self.file.metadata().map_err(|e| e.to_string())?.len() != self.len {
            return Err("AGY journal changed while open".into());
        }
        self.file
            .write_all(&line)
            .and_then(|()| self.file.sync_data())
            .map_err(|e| e.to_string())?;
        self.len += n;
        self.count += 1;
        Ok(())
    }
}
