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
use crate::sys::fs::{FsError, read_bounded};

/// Files one message carries at most (Discord's limit).
pub(crate) const COUNT_MAX: usize = 10;
/// All files of one message together: Discord takes 25 MiB per request, the text included.
const TOTAL_MAX: u64 = 24 * 1024 * 1024;
const NAME_MAX: usize = 60;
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
    let mut name: String = real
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
    if name.len() > NAME_MAX {
        name = name.split_off(name.len() - NAME_MAX);
    }
    name
}

/// Make room for a number before the extension, which always fits for an allowed kind.
/// An old or unrecognised name whose extension would consume the number keeps it at the front
/// instead, so every number gives a distinct candidate.
fn numbered_name(base: &str, number: usize) -> String {
    let number = number.to_string();
    let room = NAME_MAX - number.len() - 1;
    let start = base.len().saturating_sub(room);
    if let Some(dot) = base.rfind('.')
        && base.len() - dot <= room
    {
        format!("{}-{number}{}", &base[start..dot], &base[dot..])
    } else {
        format!("{number}-{}", &base[start..])
    }
}

/// Assign unique posted names in message order, reserving all original posted names first
/// so a suffix cannot displace another file's name. Name even files that may fail to load.
fn post_names(paths: &[String]) -> Vec<String> {
    let bases: Vec<String> = paths.iter().map(|p| post_name(Path::new(p))).collect();
    let mut names = Vec::with_capacity(paths.len());
    for base in &bases {
        if !names.contains(base) {
            names.push(base.clone());
            continue;
        }
        let mut number = 2;
        // Each retry has its own name; only the finitely many reserved or assigned names can
        // collide with it.
        loop {
            let name = numbered_name(base, number);
            if !bases.contains(&name) && !names.contains(&name) {
                names.push(name);
                break;
            }
            number += 1;
        }
    }
    names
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
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt as _;

        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits().cast_signed());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;

        crate::sys::fs::windows_no_reparse(real).map_err(|e| e.to_string())?;
        // FILE_FLAG_OPEN_REPARSE_POINT: validate the leaf itself even if it was swapped
        // after the path check.
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(real).map_err(|e| e.to_string())?;
    let opened = file.metadata().map_err(|e| e.to_string())?;
    let regular = opened.is_file();
    #[cfg(windows)]
    let regular = {
        use std::os::windows::fs::MetadataExt as _;

        // FILE_ATTRIBUTE_REPARSE_POINT is also used for Windows links other than symlinks.
        regular
            && opened.file_attributes() & 0x400 == 0
            && winapi_util::file::typ(&file)
                .map_err(|e| e.to_string())?
                .is_disk()
    };
    if !regular {
        return Err("not a regular file".into());
    }
    let bytes = read_bounded(real, file, opened.len(), max).map_err(|e| match e {
        FsError::TooLarge { .. } => "the files are larger than 24 MiB together".into(),
        _ => e.to_string(),
    })?;
    let after = std::fs::symlink_metadata(real).map_err(|e| e.to_string())?;
    if !after.is_file()
        || opened.len() != before.len()
        || opened.modified().ok() != before.modified().ok()
        || after.len() != before.len()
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
    for (path, name) in paths.iter().map(Path::new).zip(post_names(paths)) {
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
    let names = post_names(paths);
    format!("-# {}", names.join(", "))
}

/// The files a report's stored evidence attaches; none when it names none.
pub(crate) fn of_evidence(evidence: &str) -> Vec<String> {
    serde_json::from_str::<Value>(evidence)
        .ok()
        .and_then(|mut v| serde_json::from_value(v.get_mut("attach")?.take()).ok())
        .unwrap_or_default()
}

/// A stable selection from one held report. The private notice can mask its display path without
/// making the name the lead passes to `answer` unusable (notably under the owner's home).
const REPORT_FILE: &str = "report-file:";

pub(crate) fn report_file(key: &str, number: i64, index: usize) -> String {
    format!("{REPORT_FILE}{key}#{number}/{}", index + 1)
}

fn selection(name: &str) -> Option<(&str, i64, usize)> {
    let (report, slot) = name.strip_prefix(REPORT_FILE)?.rsplit_once('/')?;
    let (key, number) = report.rsplit_once('#')?;
    let number = number.parse::<i64>().ok().filter(|n| *n > 0)?;
    let slot = slot
        .parse::<usize>()
        .ok()?
        .checked_sub(1)
        .filter(|n| *n < COUNT_MAX)?;
    Some((key, number, slot))
}

/// Resolve only the references Cataly's report notice names. A reference stands for a path, not
/// permission to send or a saved copy of the bytes: the caller requires the owner's word and the
/// same current roots and file checks as for a named path.
pub(crate) async fn check_answer(
    store: &crate::store::Store,
    named: &[String],
    base: Option<&Path>,
    roots: &[PathBuf],
) -> Result<Vec<String>, String> {
    if named.len() > COUNT_MAX || !named.iter().any(|n| n.starts_with(REPORT_FILE)) {
        return check(named, base, roots);
    }
    let mut paths = Vec::with_capacity(named.len());
    for name in named {
        let Some((key, number, slot)) = selection(name) else {
            paths.push(name.clone());
            continue;
        };
        let invalid = "attach: unknown report file; use the reference from the report notice";
        let key = key.to_string();
        let row = store
            .read(move |r| r.report_in_state(&key, number, super::oversight::HELD_FOR_CATALY))
            .await
            .map_err(|e| e.to_string())?
            .ok_or(invalid)?;
        let path = of_evidence(&row.1).into_iter().nth(slot).ok_or(invalid)?;
        // The report stored the file's real path. One that now leads elsewhere (a folder on it
        // replaced by a link) is not the file the lead was shown.
        if std::fs::canonicalize(&path).ok().as_deref() != Some(Path::new(&path)) {
            return Err("attach: the report file is no longer at the path its report named".into());
        }
        if Path::new(&path)
            .file_name()
            .is_some_and(|name| crate::sys::secrets::find_rule(name.as_encoded_bytes()).is_some())
        {
            return Err("attach: the file name holds a secret-shaped string".into());
        }
        paths.push(path);
    }
    check(&paths, base, roots).map_err(|why| crate::sys::secrets::mask(&why).into_owned())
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
    use crate::sys::fs::tests::scratch;

    #[test]
    fn checks_paths_kinds_sizes_and_secrets() {
        let root = scratch("attach-allowed");
        let other = scratch("attach-outside");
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
        #[cfg(unix)]
        std::os::unix::fs::symlink(other.join("o.png"), root.join("link.png")).unwrap();
        let roots = [root.to_path_buf()];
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
        #[cfg(unix)]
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
    }

    #[test]
    fn colliding_post_names_are_unique_and_keep_their_names_when_files_go_missing() {
        let root = crate::sys::fs::tests::scratch("attach-names");
        let tail = "x".repeat(56);
        let given = [
            "a b.png".to_string(),
            "a한b.png".into(),
            "a_b-2.png".into(),
            "a_b.png".into(),
            format!("first-{tail}.png"),
            format!("second-{tail}.png"),
            "notes.txt".into(),
        ];
        for name in &given {
            std::fs::write(root.join(name), name.as_bytes()).unwrap();
        }
        let paths = check(&given, Some(&root), &[root.to_path_buf()]).unwrap();
        let expected = [
            "a_b.png".to_string(),
            "a_b-3.png".into(),
            "a_b-2.png".into(),
            "a_b-4.png".into(),
            format!("{tail}.png"),
            format!("{}-2.png", "x".repeat(54)),
            "notes.txt".into(),
        ];
        let expected_caption = format!("-# {}", expected.join(", "));
        assert_eq!(caption(&paths), expected_caption);
        let (files, note) = load(&paths, Language::English);
        assert_eq!(note, "");
        assert_eq!(files.len(), expected.len());
        for ((file, name), input) in files.iter().zip(&expected).zip(&given) {
            assert_eq!(&file.name, name);
            assert_eq!(file.bytes.as_slice(), input.as_bytes());
        }

        // Neither a missing original name nor a missing reserved suffix frees that name up.
        for i in [0, 2, 3] {
            std::fs::remove_file(root.join(&given[i])).unwrap();
        }
        assert_eq!(caption(&paths), expected_caption);
        let (files, note) = load(&paths, Language::English);
        assert_eq!(
            files.into_iter().map(|file| file.name).collect::<Vec<_>>(),
            vec![
                expected[1].clone(),
                expected[4].clone(),
                expected[5].clone(),
                expected[6].clone(),
            ]
        );
        for i in [0, 2, 3] {
            assert!(note.contains(&format!("{} (", expected[i])), "{note}");
        }
    }

    #[test]
    fn colliding_post_names_with_long_unsupported_extensions_keep_distinct_numbers() {
        let long = "x".repeat(65);
        let near_limit = "y".repeat(58);
        let paths = [
            format!("/one/a.{long}"),
            format!("/two/b.{long}"),
            format!("/one/z.{near_limit}"),
            format!("/two/z.{near_limit}"),
            format!("/one/2-{}", "x".repeat(58)),
        ];
        assert_eq!(
            caption(&paths),
            format!(
                "-# {}, 3-{}, z.{near_limit}, 2-{near_limit}, 2-{}",
                "x".repeat(60),
                "x".repeat(58),
                "x".repeat(58)
            )
        );
    }

    #[test]
    fn a_file_that_fails_when_posted_is_left_out_and_named() {
        let root = scratch("attach-reread");
        std::fs::write(root.join("a.txt"), b"first").unwrap();
        std::fs::write(root.join("b.webp"), b"second").unwrap();
        let named = check(
            &["a.txt".to_string(), "b.webp".to_string()],
            Some(&root),
            &[root.to_path_buf()],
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
    }
}
