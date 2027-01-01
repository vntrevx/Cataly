//! Open and verify OMP files on their own machine. Read headers and history from the same handle.

use std::fs::{self, File, Metadata};
use std::io::{Read as _, Seek as _, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::{FILE_LIMIT, Folder, Result, TranscriptError, VerificationCheck, session_file_id};

/// Header search window for a delivery check.
const HEADER_BYTES: u64 = 64 * 1024;
/// Header search window when a transcript is reopened.
const REOPEN_HEADER_BYTES: u64 = 1024 * 1024;

pub(super) fn open_tail(path: &Path, session: &str) -> Result<(File, u64)> {
    #[cfg(unix)]
    if real(path)? != path {
        return Err(TranscriptError::Verification(
            VerificationCheck::CanonicalLocation,
        ));
    }
    let dir = path
        .parent()
        .ok_or(TranscriptError::Verification(VerificationCheck::Path))?;
    let mask = check_session_dirs(dir, path)?;
    let (mut file, len) = open_session(path, mask)?;
    if header(&mut file, HEADER_BYTES)?
        .as_ref()
        .and_then(|h| h.get("id"))
        .and_then(Value::as_str)
        != Some(session)
    {
        return Err(TranscriptError::Verification(
            VerificationCheck::HeaderIdentity,
        ));
    }
    Ok((file, len))
}

/// Searches distinguish missing files from failed reads. Only marker searches can use
/// an oversized file's tail, so the caller applies its own size bound.
pub(super) fn open_search(path: &Path) -> Result<Option<(File, Metadata)>> {
    let file = match read_only(path) {
        Ok(file) => file,
        Err(TranscriptError::Io(_)) if !path.exists() => return Ok(None),
        Err(e) => return Err(e),
    };
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(TranscriptError::Io("not a regular file".into()));
    }
    Ok(Some((file, info)))
}

/// The session itself, unlike a sibling checked for redirection, must have a single link.
fn open_session(path: &Path, mask: WriteMask) -> Result<(File, u64)> {
    let file = read_only(path)?;
    let info = file.metadata()?;
    if !safe_file(&file, &info, mask, true) {
        return Err(TranscriptError::Verification(VerificationCheck::FileSafety));
    }
    Ok((file, info.len()))
}

/// Opens read-only without following a final symlink and without blocking on a FIFO.
#[cfg(unix)]
pub(super) fn read_only(path: &Path) -> Result<File> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(File::from(fd))
}

#[cfg(windows)]
pub(super) fn read_only(path: &Path) -> Result<File> {
    let file = open_windows_object(path, false)?;
    if !file.metadata()?.is_file() {
        return Err(TranscriptError::Verification(VerificationCheck::FileSafety));
    }
    Ok(file)
}

#[cfg(windows)]
fn pinned_path(path: &Path) -> Result<(PathBuf, Vec<File>)> {
    crate::sys::fs::windows_transcript_path(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied && e.raw_os_error().is_none() {
            TranscriptError::Verification(VerificationCheck::Path)
        } else {
            e.into()
        }
    })
}

#[cfg(windows)]
fn open_windows_object(path: &Path, directory: bool) -> Result<File> {
    let (path, _parents) = pinned_path(path)?;
    open_pinned_object(&path, directory, false)
}

#[cfg(windows)]
fn open_pinned_object(path: &Path, directory: bool, pin_name: bool) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use winsafe::co::{FILE_ATTRIBUTE, FILE_FLAG, FILE_SHARE};

    let mut flags = FILE_FLAG::OPEN_REPARSE_POINT;
    if directory {
        flags |= FILE_FLAG::BACKUP_SEMANTICS;
    }
    let mut options = File::options();
    options.read(true).custom_flags(flags.raw());
    if pin_name {
        // Only the short name verification needs to keep the leaf from being replaced.
        // Longer transcript reads allow OMP to rename the file with its writer open.
        options.share_mode((FILE_SHARE::READ | FILE_SHARE::WRITE).raw());
    }
    let file = options.open(path)?;
    let information = winapi_util::file::information(&file)?;
    if information.file_attributes() & u64::from(FILE_ATTRIBUTE::REPARSE_POINT.raw()) != 0
        || !winapi_util::file::typ(&file)?.is_disk()
    {
        return Err(TranscriptError::Verification(if directory {
            VerificationCheck::DirectorySafety
        } else {
            VerificationCheck::FileSafety
        }));
    }
    Ok(file)
}

#[cfg(unix)]
pub(super) type FileIdentity = (u64, u64);
#[cfg(windows)]
pub(super) type FileIdentity = (u64, u64, u64);

#[cfg(unix)]
pub(super) fn file_identity(info: &Metadata) -> FileIdentity {
    (info.dev(), info.ino())
}

#[cfg(windows)]
pub(super) fn file_identity(file: &File) -> Result<FileIdentity> {
    let id = winapi_util::file::information(file)?;
    // Retaining a creation time also invalidates the cache if the filesystem recycles an index.
    let created = id.creation_time().filter(|_| id.file_index() != 0);
    created
        .map(|created| (id.volume_serial_number(), id.file_index(), created))
        .ok_or(TranscriptError::Verification(VerificationCheck::FileSafety))
}

#[cfg(unix)]
type WriteMask = u32;
#[cfg(windows)]
#[derive(Clone, Copy)]
struct WriteMask;

#[cfg(unix)]
const MOVE_WRITE_MASK: WriteMask = 0o002;
#[cfg(windows)]
const MOVE_WRITE_MASK: WriteMask = WriteMask;

#[cfg(unix)]
fn safe_file(_file: &File, info: &Metadata, write_mask: WriteMask, single_link: bool) -> bool {
    info.is_file()
        && info.uid() == rustix::process::getuid().as_raw()
        && (!single_link || info.nlink() == 1)
        && info.mode() & write_mask == 0
}

#[cfg(windows)]
fn safe_file(file: &File, info: &Metadata, _write_mask: WriteMask, single_link: bool) -> bool {
    info.is_file()
        && (!single_link
            || winapi_util::file::information(file).is_ok_and(|i| i.number_of_links() == 1))
        && crate::sys::fs::check_transcript_handle(file).is_ok()
}

#[cfg(unix)]
pub(super) fn owned_single_link(_file: &File, info: &Metadata) -> bool {
    info.is_file() && info.nlink() == 1 && info.uid() == rustix::process::getuid().as_raw()
}

#[cfg(windows)]
pub(super) fn owned_single_link(file: &File, info: &Metadata) -> bool {
    info.is_file()
        && winapi_util::file::information(file).is_ok_and(|i| i.number_of_links() == 1)
        && crate::sys::fs::check_owner_handle(file).is_ok()
}

/// The first `session` entry, skipping only leading `title` entries in the first `limit` bytes.
fn header(file: &mut File, limit: u64) -> Result<Option<Value>> {
    let mut head = Vec::new();
    file.by_ref().take(limit).read_to_end(&mut head)?;
    let mut rest = head.as_slice();
    while !rest.is_empty() {
        let Some(end) = rest.iter().position(|b| *b == b'\n') else {
            return Ok(None);
        };
        let (line, tail) = rest.split_at(end);
        let entry: Value = serde_json::from_slice(line).map_err(|_| TranscriptError::Malformed)?;
        if !entry.is_object() {
            return Ok(None);
        }
        match entry.get("type").and_then(Value::as_str) {
            Some("session") => return Ok(Some(entry)),
            Some("title") => rest = tail.get(1..).unwrap_or_default(),
            _ => return Ok(None),
        }
    }
    Ok(None)
}

fn real(path: &Path) -> Result<PathBuf> {
    Ok(fs::canonicalize(path)?)
}

#[cfg(windows)]
fn real_windows_object(path: &Path, directory: bool) -> Result<PathBuf> {
    let (path, _parents) = pinned_path(path)?;
    let file = open_pinned_object(&path, directory, true)?;
    let meta = file.metadata()?;
    if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
        return Err(TranscriptError::Verification(VerificationCheck::Path));
    }
    real(&path)
}

#[cfg(unix)]
fn previous_file(path: &Path) -> Option<PathBuf> {
    crate::sys::fs::canonical_file(path).ok()
}

#[cfg(windows)]
fn previous_file(path: &Path) -> Option<PathBuf> {
    let (path, _parents) = pinned_path(path).ok()?;
    match fs::symlink_metadata(&path) {
        Ok(_) => real_windows_object(&path, false).ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::sys::fs::canonical_file(&path).ok()
        }
        Err(_) => None,
    }
}

/// A canonical alias or OMP moveTo's header trace identifies the same transcript, not a copy.
/// The old file may be gone; its existing parent still resolves directory aliases.
pub(crate) fn moved_from(path: &Path, session: &str, previous: &Path) -> Result<bool> {
    let canonical = previous_file(previous);
    let previous = canonical.as_deref().unwrap_or(previous);
    if path == previous {
        #[cfg(windows)]
        let _ = read_only(path)?;
        return Ok(true);
    }
    let (mut file, len) = open_session(path, MOVE_WRITE_MASK)?;
    if len > FILE_LIMIT {
        return Err(TranscriptError::TooLarge);
    }
    let Some(head) = header(&mut file, REOPEN_HEADER_BYTES)? else {
        return Ok(false);
    };
    if head.get("id").and_then(Value::as_str) != Some(session) {
        return Ok(false);
    }
    Ok(head
        .get("previousSessionFiles")
        .and_then(Value::as_array)
        .is_some_and(|files| {
            files
                .iter()
                .filter_map(Value::as_str)
                .map(Path::new)
                .any(|old| {
                    old == previous
                        || (old.is_absolute()
                            && previous_file(old).is_some_and(|old| old == previous))
                })
        }))
}

/// Checks a relocation on the file's machine and returns its canonical destination, if proven.
pub(crate) async fn verify_move(
    path: PathBuf,
    session: String,
    previous: PathBuf,
) -> Result<Option<PathBuf>> {
    if let Some((worker, file)) = crate::worker::split_remote(&path) {
        let previous = crate::worker::split_remote(&previous)
            .map_or(previous.as_path(), |(_, file)| Path::new(file));
        let link = crate::worker::link::connect(worker)
            .await
            .map_err(TranscriptError::Io)?;
        let answer = link
            .verify(serde_json::json!({"path":file, "session":session, "previous":previous}))
            .await
            .map_err(TranscriptError::Io)?;
        return Ok(answer
            .get("file")
            .and_then(Value::as_str)
            .map(PathBuf::from));
    }
    crate::sys::blocking(move || {
        #[cfg(windows)]
        let path = real_windows_object(&path, false)?;
        #[cfg(unix)]
        let path = real(&path)?;
        Ok(moved_from(&path, &session, &previous)?.then_some(path))
    })
    .await
    .map_err(|e| TranscriptError::Io(format!("move verification task: {e}")))?
}

/// `file` lies below `root` (not equal to it) without `..` or root components.
fn strictly_inside(root: &Path, file: &Path) -> bool {
    file.strip_prefix(root).is_ok_and(|rel| {
        rel.components().next().is_some()
            && rel.components().all(|c| matches!(c, Component::Normal(_)))
    })
}

/// Verify the file and its header independently of the size of its conversation history.
pub(super) fn exact_header(
    path: &Path,
    root: &Path,
    session: &str,
    folder: &Folder,
    limit: Option<u64>,
) -> Result<(File, PathBuf, u64)> {
    let name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default();
    if !path.is_absolute() || path.to_string_lossy().chars().any(char::is_control) {
        return Err(TranscriptError::Verification(VerificationCheck::Path));
    }
    if session_file_id(name) != Some(session) {
        return Err(TranscriptError::Verification(
            VerificationCheck::FileNameIdentity,
        ));
    }
    #[cfg(unix)]
    let file = real(path)?;
    #[cfg(unix)]
    let root = real(root)?;
    #[cfg(windows)]
    let file = real_windows_object(path, false)?;
    #[cfg(windows)]
    let root = real_windows_object(root, true)?;
    // Windows canonicalization can add the verbatim prefix to an ordinary absolute path.
    // There, the no-reparse walk above guards the traversal instead of a spelling comparison.
    if (cfg!(unix) && file != path) || !strictly_inside(&root, &file) {
        return Err(TranscriptError::Verification(
            VerificationCheck::CanonicalLocation,
        ));
    }
    let write_mask = check_session_dirs(&root, &file)?;
    let (mut handle, len) = open_session(&file, write_mask)?;
    if limit.is_some_and(|limit| len > limit) {
        return Err(TranscriptError::TooLarge);
    }
    let Some(head) = header(&mut handle, REOPEN_HEADER_BYTES)? else {
        return Err(TranscriptError::Verification(VerificationCheck::Header));
    };
    let header_cwd = head.get("cwd").and_then(Value::as_str).map(Path::new);
    let Some(recorded) = header_cwd.filter(|c| c.is_absolute()) else {
        return Err(TranscriptError::Verification(
            VerificationCheck::WorkingDirectory,
        ));
    };
    #[cfg(unix)]
    let recorded = real(recorded)?;
    #[cfg(windows)]
    let recorded = real_windows_object(recorded, true)?;
    let allowed = match folder {
        Folder::Exactly(cwd) => same_cwd(&recorded, cwd),
        Folder::Recorded(default) => same_cwd(&recorded, default) || owns_dir(&recorded),
    };
    if head.get("id").and_then(Value::as_str) != Some(session) {
        return Err(TranscriptError::Verification(
            VerificationCheck::HeaderIdentity,
        ));
    }
    if !allowed {
        return Err(TranscriptError::Verification(
            VerificationCheck::WorkingDirectory,
        ));
    }
    check_siblings(&file, session, write_mask)?;
    handle.seek(SeekFrom::Start(0))?;
    Ok((handle, recorded, len))
}

#[cfg(unix)]
fn same_cwd(recorded: &Path, expected: &Path) -> bool {
    recorded == expected
}

#[cfg(windows)]
fn same_cwd(recorded: &Path, expected: &Path) -> bool {
    expected.is_absolute()
        && real_windows_object(expected, true).is_ok_and(|expected| expected == recorded)
}

#[cfg(unix)]
fn owns_dir(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir() && m.uid() == rustix::process::getuid().as_raw())
}

#[cfg(windows)]
fn owns_dir(path: &Path) -> bool {
    open_windows_object(path, true).is_ok_and(|dir| {
        dir.metadata().is_ok_and(|m| m.is_dir()) && crate::sys::fs::check_owner_handle(&dir).is_ok()
    })
}

#[cfg(unix)]
fn check_session_dirs(root: &Path, file: &Path) -> Result<WriteMask> {
    let uid = rustix::process::getuid().as_raw();
    let parent = root.parent().map(fs::metadata).transpose()?;
    // OMP sometimes writes group-writable files beneath its mode-0700 agent directory.
    let write_mask =
        if parent.is_some_and(|p| p.is_dir() && p.uid() == uid && p.mode().trailing_zeros() >= 6) {
            0o002
        } else {
            0o022
        };
    for at in file
        .ancestors()
        .skip(1)
        .take_while(|at| at.starts_with(root))
    {
        let info = fs::metadata(at)?;
        if !info.is_dir() || info.uid() != uid || info.mode() & write_mask != 0 {
            return Err(TranscriptError::Verification(
                VerificationCheck::DirectorySafety,
            ));
        }
    }
    Ok(write_mask)
}

#[cfg(windows)]
fn check_session_dirs(root: &Path, file: &Path) -> Result<WriteMask> {
    for at in file
        .ancestors()
        .skip(1)
        .take_while(|at| at.starts_with(root))
    {
        let dir = open_windows_object(at, true)?;
        if !dir.metadata()?.is_dir() || crate::sys::fs::check_transcript_handle(&dir).is_err() {
            return Err(TranscriptError::Verification(
                VerificationCheck::DirectorySafety,
            ));
        }
    }
    Ok(WriteMask)
}

/// Generated sibling headers can redirect OMP's target; every such sibling must be readable.
fn check_siblings(file: &Path, session: &str, write_mask: WriteMask) -> Result<()> {
    let dir = file.parent().ok_or(TranscriptError::Verification(
        VerificationCheck::CanonicalLocation,
    ))?;
    for sibling in fs::read_dir(dir)? {
        let sibling = sibling?;
        let name = sibling.file_name();
        let Some(name) = name.to_str() else { continue };
        if Some(std::ffi::OsStr::new(name)) == file.file_name() || session_file_id(name).is_none() {
            continue;
        }
        let mut other = read_only(&sibling.path())?;
        let entry = other.metadata()?;
        if !safe_file(&other, &entry, write_mask, false) {
            return Err(TranscriptError::Verification(
                VerificationCheck::SiblingSafety,
            ));
        }
        match header(&mut other, HEADER_BYTES)? {
            Some(candidate)
                if candidate.get("continuationOf").and_then(Value::as_str) != Some(session) => {}
            _ => {
                return Err(TranscriptError::Verification(
                    VerificationCheck::Continuation,
                ));
            }
        }
    }
    Ok(())
}
