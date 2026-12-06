//! Files posted as Discord attachments (EVR req. 64-69): a lane's report carries them into its
//! thread, the lead's answer to an owner message into the room that answer goes to. A file is
//! checked when it is named (inside a directory the session may post from, no hidden,
//! secret-named or dependency directory on the way, an allowed kind, the size cap, no
//! secret-shaped text) and read and checked again when it is posted; what fails then is left out
//! and named under the post.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::Lanes;
use super::record::Record;
use crate::config::Language;
use crate::host::Runtime;

/// Files one message carries at most (Discord's limit).
pub(crate) const COUNT_MAX: usize = 10;
/// All files of one message together: Discord takes 25 MiB per request, the text included.
const TOTAL_MAX: u64 = 24 * 1024 * 1024;
const DEPENDENCY_DIRS: [&str; 6] = [
    "node_modules",
    "vendor",
    "bower_components",
    "site-packages",
    "venv",
    "__pycache__",
];

/// A file's bytes, ready to post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct File {
    pub(crate) name: String,
    pub(crate) mime: &'static str,
    pub(crate) bytes: Vec<u8>,
}

/// The content type of a kind that may be posted; `None` refuses the file.
fn mime(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "md" | "markdown" => "text/markdown",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => return None,
    })
}

/// The name a file posts under: its own, with anything but ASCII letters, digits, `.`, `-` and `_`
/// replaced, so it is safe in a form header and in `attachment://`; a long one keeps its last 60.
fn post_name(real: &Path) -> String {
    let name: Vec<char> = real
        .file_name()
        .map_or_default(|n| n.to_string_lossy())
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let skip = name.len().saturating_sub(60);
    name.into_iter().skip(skip).collect()
}

/// The first part below a root that refuses a file: hidden, secret-named or a dependency directory.
fn part_refused(rel: &Path) -> Option<String> {
    rel.components().find_map(|c| {
        let part = c.as_os_str().to_string_lossy().to_string();
        let low = part.to_ascii_lowercase();
        let bad = part.starts_with('.')
            || ["secret", "credential", "token", "private"]
                .iter()
                .any(|w| low.contains(w))
            || DEPENDENCY_DIRS.contains(&low.as_str());
        bad.then_some(part)
    })
}

/// The longest of `roots` holding `path`.
fn root_of<'a>(roots: &'a [PathBuf], path: &Path) -> Option<&'a PathBuf> {
    roots
        .iter()
        .filter(|r| path.starts_with(r))
        .max_by_key(|r| r.as_os_str().len())
}

/// The bytes of a regular file of an allowed kind and at most `max` bytes, read whole without
/// changing meanwhile; a text kind must hold no secret-shaped string.
fn read(real: &Path, max: u64) -> Result<(&'static str, Vec<u8>), String> {
    let mime = mime(real).ok_or("its kind is not on the allow list")?;
    let before = std::fs::symlink_metadata(real).map_err(|e| e.to_string())?;
    if !before.is_file() {
        return Err("not a regular file".into());
    }
    if before.len() > max {
        return Err("the files are larger than 24 MiB together".into());
    }
    let bytes = std::fs::read(real).map_err(|e| e.to_string())?;
    let after = std::fs::symlink_metadata(real).map_err(|e| e.to_string())?;
    if after.len() != before.len()
        || after.modified().ok() != before.modified().ok()
        || u64::try_from(bytes.len()).ok() != Some(after.len())
    {
        return Err("the file changed while it was read".into());
    }
    let text = mime.starts_with("text/") || mime.ends_with("json") || mime.ends_with("+xml");
    if text && let Some(rule) = crate::sys::secrets::find_rule(&bytes) {
        return Err(format!("it holds a secret-shaped string ({rule})"));
    }
    Ok((mime, bytes))
}

/// One named file as its canonical path: resolved against `base` when relative, inside one of
/// `roots` before and after resolving links, with no refused part below it.
fn one(
    given: &str,
    base: Option<&Path>,
    roots: &[PathBuf],
    real_roots: &[PathBuf],
) -> Result<PathBuf, String> {
    let named = Path::new(given.trim());
    let joined = if named.is_absolute() {
        named.to_path_buf()
    } else {
        base.ok_or("the path must be absolute")?.join(named)
    };
    let refused = |root: &Path, path: &Path| {
        path.strip_prefix(root)
            .ok()
            .and_then(part_refused)
            .map_or(Ok(()), |part| {
                Err(format!("the path part '{part}' may not be posted"))
            })
    };
    if let Some(root) = root_of(roots, &joined) {
        refused(root, &joined)?;
    }
    let real = std::fs::canonicalize(&joined).map_err(|e| e.to_string())?;
    let root = root_of(real_roots, &real)
        .ok_or("the file is not inside a directory this session may post from")?;
    refused(root, &real)?;
    Ok(real)
}

/// Checks the files one message attaches, all or nothing: at most 10, each inside one of `roots`,
/// together at most 24 MiB; relative paths are read against `base`. Their canonical paths.
pub(crate) fn check(
    given: &[String],
    base: Option<&Path>,
    roots: &[PathBuf],
) -> Result<Vec<String>, String> {
    if given.len() > COUNT_MAX {
        return Err(format!("attach: at most {COUNT_MAX} files"));
    }
    let real_roots: Vec<PathBuf> = roots
        .iter()
        .filter_map(|r| std::fs::canonicalize(r).ok())
        .collect();
    let mut out: Vec<String> = Vec::with_capacity(given.len());
    let mut left = TOTAL_MAX;
    for g in given {
        let real = one(g, base, roots, &real_roots)
            .and_then(|real| Ok((read(&real, left)?, real)))
            .map_err(|e| format!("attach {g}: {e}"));
        let ((_, bytes), real) = real?;
        let real = real.display().to_string();
        if out.contains(&real) {
            return Err(format!("attach {g}: named twice"));
        }
        left -= u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        out.push(real);
    }
    Ok(out)
}

/// The checked files read again for the post, and the note naming those left out (empty when
/// none is), in the owner's language: one that went away, changed its kind or took a
/// secret-shaped string since.
pub(crate) fn load(paths: &[String], language: Language) -> (Vec<File>, String) {
    let mut files = Vec::with_capacity(paths.len());
    let mut left_out = Vec::new();
    let mut left = TOTAL_MAX;
    for path in paths.iter().map(Path::new) {
        let name = post_name(path);
        match read(path, left) {
            Ok((mime, bytes)) => {
                left -= u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                files.push(File { name, mime, bytes });
            }
            Err(e) => left_out.push(format!("{name} ({e})")),
        }
    }
    let note = if left_out.is_empty() {
        String::new()
    } else {
        let head = match language {
            Language::Korean => "첨부하지 못한 파일",
            Language::English => "not attached",
        };
        format!("\n-# {head}: {}", left_out.join("; "))
    };
    (files, note)
}

/// The line an answer's files post under: their names.
pub(crate) fn caption(paths: &[String]) -> String {
    let names: Vec<String> = paths.iter().map(|p| post_name(Path::new(p))).collect();
    format!("-# {}", names.join(", "))
}

/// The files a report's stored evidence attaches; none when it names none.
pub(crate) fn of_evidence(evidence: &str) -> Vec<String> {
    serde_json::from_str::<Value>(evidence)
        .ok()
        .and_then(|mut v| serde_json::from_value(v.get_mut("attach")?.take()).ok())
        .unwrap_or_default()
}

impl<R: Runtime> Lanes<R> {
    /// The working directories and worktrees of the open lanes on this machine: where the lead may
    /// post files from beside its own working directory (EVR req. 67).
    pub(crate) async fn open_dirs(&self) -> Result<Vec<PathBuf>, String> {
        let rows = self
            .env
            .store
            .read(|r| r.lanes(true))
            .await
            .map_err(|e| e.to_string())?;
        let mut dirs = Vec::new();
        for row in rows {
            if let Ok(rec) = serde_json::from_str::<Record>(&row.record)
                && rec.worker.is_none()
            {
                dirs.push(PathBuf::from(&rec.cwd));
                dirs.extend(rec.worktrees.iter().map(PathBuf::from));
            }
        }
        Ok(dirs)
    }
}

/// A lane's files for a report (EVR req. 64-65): only into its Discord thread, only from its
/// working directory and worktrees on this machine. Their canonical paths.
pub(super) fn of_report(rec: &Record, given: &[String]) -> Result<Vec<String>, String> {
    if given.is_empty() {
        return Ok(Vec::new());
    }
    if !rec
        .thread
        .as_deref()
        .is_some_and(|t| t.starts_with("discord:"))
    {
        return Err(
            "attach: files post only into the work session's Discord thread, and this work session has none".into(),
        );
    }
    if rec.worker.is_some() {
        return Err("attach: a work session on a worker PC cannot attach its files".into());
    }
    let mut roots = vec![PathBuf::from(&rec.cwd)];
    roots.extend(rec.worktrees.iter().map(PathBuf::from));
    check(given, Some(Path::new(&rec.cwd)), &roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("cataly-attach-{}", crate::host::random_hex(6)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn checks_paths_kinds_sizes_and_secrets() {
        let root = dir();
        let other = dir();
        std::fs::create_dir_all(root.join("mock")).unwrap();
        std::fs::create_dir_all(root.join(".cache")).unwrap();
        std::fs::write(root.join("mock/a b.png"), b"\x89PNG one").unwrap();
        std::fs::write(root.join("mock/notes.txt"), b"plain words").unwrap();
        std::fs::write(root.join(".cache/c.png"), b"x").unwrap();
        std::fs::write(root.join("run.sh"), b"x").unwrap();
        std::fs::write(
            root.join("leak.txt"),
            format!("token ghp_{}", "a".repeat(36)),
        )
        .unwrap();
        std::fs::write(other.join("o.png"), b"x").unwrap();
        std::os::unix::fs::symlink(other.join("o.png"), root.join("link.png")).unwrap();
        let roots = [root.clone()];
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        let ok = check(&s(&["mock/a b.png", "mock/notes.txt"]), Some(&root), &roots).unwrap();
        let real = std::fs::canonicalize(&root).unwrap();
        assert_eq!(
            ok,
            vec![
                real.join("mock/a b.png").display().to_string(),
                real.join("mock/notes.txt").display().to_string()
            ]
        );
        assert_eq!(caption(&ok), "-# a_b.png, notes.txt");

        let refused = |v: &[&str], want: &str| {
            let e = check(&s(v), Some(&root), &roots).unwrap_err();
            assert!(e.contains(want), "{v:?}: {e}");
        };
        refused(&[".cache/c.png"], "path part '.cache'");
        refused(&["run.sh"], "not on the allow list");
        refused(&["leak.txt"], "secret-shaped string (GitHub token)");
        refused(&["link.png"], "not inside a directory");
        refused(&["../x.png"], "path part '..'");
        refused(&["mock/a b.png", "mock/a b.png"], "named twice");
        std::fs::create_dir_all(root.join("shot.png")).unwrap();
        refused(&["shot.png"], "not a regular file");
        let o = other.join("o.png").display().to_string();
        refused(&[o.as_str()], "not inside a directory");
        let eleven: Vec<&str> = std::iter::repeat_n("mock/a b.png", 11).collect();
        refused(&eleven, "at most 10 files");
        assert!(
            check(&s(&["mock/notes.txt"]), None, &roots)
                .unwrap_err()
                .contains("absolute")
        );
        let half = |n: &str| {
            std::fs::File::create(root.join(n))
                .unwrap()
                .set_len(13 * 1024 * 1024)
                .unwrap();
        };
        half("h1.png");
        half("h2.png");
        refused(&["h1.png", "h2.png"], "larger than 24 MiB together");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn a_file_that_fails_when_posted_is_left_out_and_named() {
        let root = dir();
        std::fs::write(root.join("a.txt"), b"first").unwrap();
        std::fs::write(root.join("b.webp"), b"second").unwrap();
        let named = check(
            &["a.txt".to_string(), "b.webp".to_string()],
            Some(&root),
            std::slice::from_ref(&root),
        )
        .unwrap();
        std::fs::write(root.join("a.txt"), format!("now ghp_{}", "a".repeat(36))).unwrap();
        let (files, note) = load(&named, Language::English);
        assert_eq!(
            files,
            vec![File {
                name: "b.webp".into(),
                mime: "image/webp",
                bytes: b"second".to_vec()
            }]
        );
        assert_eq!(
            note,
            "\n-# not attached: a.txt (it holds a secret-shaped string (GitHub token))"
        );
        let (_, korean) = load(&named, Language::Korean);
        assert_eq!(
            korean,
            "\n-# 첨부하지 못한 파일: a.txt (it holds a secret-shaped string (GitHub token))"
        );
        let evidence = serde_json::json!({ "files": [], "attach": named }).to_string();
        assert_eq!(of_evidence(&evidence), named);
        assert_eq!(of_evidence("{\"files\":[]}"), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&root);
    }
}
