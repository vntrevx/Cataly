//! Windows uses a stable command facade and one atomically published version pointer. An
//! executing PE image is never replaced, and a standard user needs no symlink privilege.

use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde::{Deserialize, Serialize};

use super::windows_path;
use super::{
    BINARY, Behind, EXTENSION, Layout, RUNTIME_SYNCED, Record, Staged, copy_hashed, ensure_dir,
    fresh_staging, running_exe, verify_files,
};
use crate::sys::fs::{
    canonical_private_directory, check_private_dir, create_atomic, create_private,
    create_private_dir, open_checked_private, pin_workspace_dir, read_private, write_atomic,
};
use crate::sys::lock::{self, LockOutcome};
use crate::sys::paths::Paths;
use crate::sys::release::{self, BINARY_MAX, EXTENSION_MAX, TARGET};
use crate::sys::tree::make_writable_and_remove;

#[path = "windows_desktop.rs"]
mod desktop;
#[path = "windows_purge.rs"]
mod purge;
#[path = "windows_retire.rs"]
mod retire;

pub(crate) use desktop::register_setup;

const ENTRIES: &str = "entrypoints.json";
const NATIVE_ROOT: &str = "cataly-install";
const NATIVE_MAGIC: &[u8] = b"Cataly Windows program folder v1\n";
const RETIRING: &str = "uninstalling";
const ENTRY_MAX: u64 = 64 * 1024;
const PROGRAM_ENTRIES: [&str; 13] = [
    "bin",
    "versions",
    "records",
    "staging",
    "current",
    "lock",
    "service",
    "silenced",
    ENTRIES,
    NATIVE_ROOT,
    RETIRING,
    windows_path::RECEIPT,
    desktop::RECEIPT,
];

#[derive(Deserialize, Serialize)]
struct Entries {
    // A facade is never upgraded in place. Each invocation goes to the active release instead.
    launcher_version: String,
    launcher_sha256: String,
    extension: PathBuf,
}

pub(crate) fn layout(prefix: Option<&Path>) -> Result<Layout, String> {
    let root = match prefix {
        Some(path) if path.is_absolute() && path.parent().is_some() => path.to_path_buf(),
        Some(path) => {
            return Err(format!(
                "{} is not an absolute program folder",
                path.display()
            ));
        }
        None => std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or("LOCALAPPDATA is not set to an absolute path")?
            .join("Cataly"),
    };
    let extension = crate::omp::extension::link()?;
    Ok(Layout {
        command: root.join("bin").join(BINARY),
        root,
        extension,
        package: None,
    })
}

/// The installed binary's own root, even when it is not the current version.
pub(super) fn running_root() -> Option<PathBuf> {
    let exe = running_exe().ok()?;
    let exe = fs::canonicalize(&exe).unwrap_or(exe);
    let version = exe.parent()?;
    let versions = version.parent()?;
    let root = versions.parent()?;
    if exe.file_name()? != BINARY
        || versions.file_name()? != "versions"
        || release::Version::parse(version.file_name()?.to_str()?).is_none()
        || (exe.exists() && !root.join(ENTRIES).exists())
    {
        return None;
    }
    Some(root.to_path_buf())
}

fn entries(layout: &Layout) -> Result<Option<Entries>, String> {
    let path = layout.root.join(ENTRIES);
    read_private(&path, ENTRY_MAX)
        .map_err(|e| e.to_string())?
        .map(|bytes| {
            let receipt: Entries =
                serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
            if !receipt.extension.is_absolute()
                || receipt.extension.file_name() != Some(OsStr::new(EXTENSION))
                || release::Version::parse(&receipt.launcher_version).is_none()
            {
                return Err(format!("{} is not an entrypoint receipt", path.display()));
            }
            Ok(receipt)
        })
        .transpose()
}

fn pointer_conflict(layout: &Layout, why: impl std::fmt::Display) -> String {
    format!(
        "{why}; {} must be a private version file. Run Cataly Setup. If still blocked, inspect and move only `current` outside the program folder, then rerun Setup. Keep CatalyData.",
        layout.current().display()
    )
}

pub(super) fn current(layout: &Layout) -> Result<Option<String>, String> {
    read_private(&layout.current(), 1024)
        .map_err(|e| pointer_conflict(layout, e))?
        .map(|bytes| {
            let version = String::from_utf8(bytes).map_err(|e| e.to_string())?;
            if release::Version::parse(&version).is_none() {
                return Err(format!(
                    "{} does not name a release",
                    layout.current().display()
                ));
            }
            Ok(version)
        })
        .transpose()
}

pub(super) fn ensure_active_layout(layout: &Layout) -> Result<(), String> {
    ensure_not_retiring(layout)?;
    current(layout).map(drop)
}

fn ensure_not_retiring(layout: &Layout) -> Result<(), String> {
    if read_private(&layout.root.join(RETIRING), 256)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Err(format!(
            "uninstall has been scheduled for {}; finish it with `cataly uninstall`",
            layout.root.display()
        ));
    }
    Ok(())
}

/// The only extra entry a fresh install may encounter is a checked empty `current` directory.
/// Write the receipt before staging so an interrupted install is still identifiable.
fn native_root(layout: &Layout, empty_current: bool) -> Result<bool, String> {
    let path = layout.root.join(NATIVE_ROOT);
    match read_private(&path, 256).map_err(|e| e.to_string())? {
        Some(bytes) if bytes == NATIVE_MAGIC => return Ok(true),
        Some(_) => {
            return Err(format!(
                "{} is not a Windows program receipt",
                path.display()
            ));
        }
        None => {}
    }
    let dir = match fs::read_dir(&layout.root) {
        Ok(dir) => dir,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("{}: {e}", layout.root.display())),
    };
    for entry in dir {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if name != "lock"
            && !(empty_current && name == "current")
            && !name
                .to_str()
                .is_some_and(|name| atomic_temp(NATIVE_ROOT, name))
        {
            return Err(format!(
                "{} is not an empty Cataly program folder; choose another --prefix",
                layout.root.display()
            ));
        }
    }
    Ok(false)
}

fn atomic_temp(target: &str, name: &str) -> bool {
    let stem = name
        .strip_prefix(&format!(".{target}."))
        .and_then(|name| name.strip_suffix(".tmp"));
    stem.and_then(|stem| stem.split_once('.'))
        .is_some_and(|(pid, counter)| {
            !pid.is_empty()
                && !counter.is_empty()
                && pid
                    .bytes()
                    .chain(counter.bytes())
                    .all(|n| n.is_ascii_digit())
        })
}

/// Pin the actual directory while listing it. A link, junction, shared directory or file
/// cannot qualify. A nonempty copy must also match a release before it can be moved.
fn release_folder(path: &Path) -> Result<(fs::File, bool), String> {
    let path = canonical_private_directory(path).map_err(|e| e.to_string())?;
    let pin = pin_workspace_dir(&path, false).map_err(|e| e.to_string())?;
    let mut empty = true;
    for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        if name != BINARY && name != EXTENSION {
            return Err("the folder contains unrelated files".into());
        }
        empty = false;
    }
    Ok((pin, empty))
}

fn install_root(layout: &Layout) -> Result<bool, String> {
    ensure_not_retiring(layout)?;
    if let Err(problem) = current(layout) {
        let (_pin, empty) =
            release_folder(&layout.current()).map_err(|reason| format!("{problem} ({reason})"))?;
        return native_root(layout, empty).map_err(|reason| pointer_conflict(layout, reason));
    }
    native_root(layout, false)
}

fn claim_native_root(layout: &Layout) -> Result<(), String> {
    if !install_root(layout)? {
        create_atomic(&layout.root.join(NATIVE_ROOT), NATIVE_MAGIC).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn image_in_use(error: &std::io::Error) -> bool {
    // Windows can deny deletion of an open or mapped image in any of these ways.
    matches!(error.raw_os_error(), Some(5 | 32 | 1224))
}

/// Each operation owns a fresh staging directory. Collect old ones independently so
/// a reader of a previous candidate cannot block the next install (IR req. 24).
pub(crate) fn clear_staging(layout: &Layout) -> Result<(), String> {
    use std::os::windows::fs::FileTypeExt as _;

    claim_native_root(layout)?;
    let staging = layout.staging();
    ensure_dir(&staging, 0o700)?;
    let dir = canonical_private_directory(&staging).map_err(|e| e.to_string())?;
    let _pin = pin_workspace_dir(&dir, true).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        let removed = if kind.is_symlink_dir() {
            fs::remove_dir(&path)
        } else if kind.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        if let Err(e) = removed
            && e.kind() != ErrorKind::NotFound
            && !(kind.is_dir() && image_in_use(&e))
        {
            return Err(format!("{}: {e}", path.display()));
        }
    }
    Ok(())
}

fn check_file(path: &Path) -> Result<(), String> {
    open_checked_private(path)
        .map_err(|e| e.to_string())?
        .map(drop)
        .ok_or_else(|| format!("{} is missing", path.display()))
}

pub(super) fn hash_if_present(path: &Path, cap: u64) -> Result<Option<String>, String> {
    open_checked_private(path)
        .map_err(|e| e.to_string())?
        .map(|file| hash_file(path, file, cap))
        .transpose()
}

fn hash_file(path: &Path, file: impl Read, cap: u64) -> Result<String, String> {
    let mut reader = file.take(cap + 1);
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hash.update(buf.get(..n).unwrap_or_default());
    }
    if reader.limit() == 0 {
        return Err(format!("{} exceeds {cap} bytes", path.display()));
    }
    Ok(crate::sys::hex(hash.finish().as_ref()))
}

fn foreign(path: &Path) -> String {
    format!(
        "{} exists and is not Cataly's entrypoint; move it away first",
        path.display()
    )
}

fn absent(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(foreign(path)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn owns_extension(layout: &Layout, hash: &str) -> bool {
    layout
        .read_records()
        .iter()
        .any(|r| r.extension_sha256 == hash)
}

/// Only the signed installer can repair an obstructed pointer. Hub, service and rollback
/// callers still require the ordinary pointer checks.
pub(crate) fn check_install_links(layout: &Layout) -> Result<(), String> {
    install_root(layout)?;
    check_entrypoints(layout)
}

pub(crate) fn check_links(layout: &Layout) -> Result<(), String> {
    ensure_active_layout(layout)?;
    native_root(layout, false)?;
    check_entrypoints(layout)
}

fn check_entrypoints(layout: &Layout) -> Result<(), String> {
    match entries(layout)? {
        None => {
            absent(&layout.command)?;
            absent(&layout.extension)
        }
        Some(e) => {
            if hash_if_present(&layout.command, BINARY_MAX)?
                .is_some_and(|hash| hash != e.launcher_sha256)
            {
                return Err(foreign(&layout.command));
            }
            if hash_if_present(&e.extension, EXTENSION_MAX)?
                .is_some_and(|hash| !owns_extension(layout, &hash))
            {
                return Err(foreign(&e.extension));
            }
            Ok(())
        }
    }
}

/// A reader can still hold the probed image without delete sharing. Keep the checked
/// source open while streaming to a fresh, unprobed leaf owned by staging cleanup.
fn publication_copy(dir: &Path, name: &str, want: &str, cap: u64) -> Result<PathBuf, String> {
    let source = dir.join(name);
    let _source = open_checked_private(&source)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{} is missing", source.display()))?;
    let copy = dir.join(format!(".{name}.{}.tmp", crate::sys::unique_stem()));
    if copy_hashed(&source, &copy, cap)? != want {
        return Err(format!("{} does not match its record", source.display()));
    }
    Ok(copy)
}

/// A signed candidate can restore only the two private leaves owned by this exact receipt.
/// Validate both before publishing either. Never move the folder or replace a healthy image:
/// an installed invocation can be running from it even when the extension is damaged.
fn repair_version(layout: &Layout, old: &Record, staged: &Staged) -> Result<(), String> {
    let candidate = &staged.record;
    if old.version != candidate.version
        || old.target != TARGET
        || old.commit != candidate.commit
        || old.binary_sha256 != candidate.binary_sha256
        || old.extension_sha256 != candidate.extension_sha256
    {
        return Err(format!(
            "version {} does not match the signed release; nothing changed",
            old.version
        ));
    }
    check_private_dir(&layout.records()).map_err(|e| e.to_string())?;
    ensure_dir(&layout.versions(), 0o700)?;
    let versions = canonical_private_directory(&layout.versions()).map_err(|e| e.to_string())?;
    let _parent = pin_workspace_dir(&versions, true).map_err(|e| e.to_string())?;
    let dir = versions.join(&old.version);
    ensure_dir(&dir, 0o700)?;
    let _pin = pin_workspace_dir(&dir, true).map_err(|e| e.to_string())?;

    let mut repairs = Vec::new();
    for (name, want, cap) in old.files().into_iter().rev() {
        let dest = dir.join(name);
        let existing = open_checked_private(&dest).map_err(|e| e.to_string())?;
        let replace = existing.is_some();
        if let Some(file) = existing
            && file.metadata().map_err(|e| e.to_string())?.len() <= cap
            && hash_file(&dest, file, cap)? == want
        {
            continue;
        }
        let copy = publication_copy(&staged.dir, name, want, cap)?;
        repairs.push((copy, dest, replace));
    }
    if repairs.is_empty() {
        return Ok(());
    }
    // Publish the executable last. A failed or interrupted repair never removes a working
    // file or points at staging; each completed rename installs the original signed bytes.
    for (copy, dest, replace) in repairs {
        if replace {
            atomicwrites::replace_atomic(&copy, &dest)
        } else {
            atomicwrites::move_atomic(&copy, &dest)
        }
        .map_err(|e| format!("{}: {e}", dest.display()))?;
    }
    verify_files(layout, old)
}

/// A retry may find the digest published just before a crash, but must never
/// overwrite another file in its place.
pub(super) fn ensure_core_digest(layout: &Layout, record: &Record) -> Result<(), String> {
    let marker = layout.record_file(&record.version).with_extension("core");
    let digest = record.binary_sha256.as_bytes();
    match read_private(&marker, 64).map_err(|e| e.to_string())? {
        Some(bytes) if bytes == digest => Ok(()),
        Some(_) => Err(format!("{} does not match its record", marker.display())),
        None => create_atomic(&marker, digest).map_err(|e| e.to_string()),
    }
}

/// Prepare an inactive version under the install lock. The just-probed image can still
/// be open without delete sharing, so neither it nor its staging folder needs to move.
fn prepare_version(layout: &Layout, staged: &Staged) -> Result<(), String> {
    let version = &staged.record.version;
    let receipt = layout.record_file(version);
    if current(layout)?.as_deref() == Some(version.as_str())
        || open_checked_private(&receipt)
            .map_err(|e| e.to_string())?
            .is_some()
    {
        return Err(format!("version {version} has no trusted record"));
    }
    ensure_dir(&layout.versions(), 0o700)?;
    let versions = canonical_private_directory(&layout.versions()).map_err(|e| e.to_string())?;
    let _parent = pin_workspace_dir(&versions, true)
        .map_err(|e| format!("pinning {}: {e}", versions.display()))?;
    let dest = versions.join(version);
    if let Err(e) = fs::symlink_metadata(&dest) {
        if e.kind() != ErrorKind::NotFound {
            return Err(format!("inspecting {}: {e}", dest.display()));
        }
        create_private_dir(&dest).map_err(|e| format!("creating version folder: {e}"))?;
    }
    // A crash before the receipt leaves only an empty private directory. Never claim
    // a populated one unless it is a complete, verified release from an older installer.
    let (_pin, empty) = release_folder(&dest)?;
    if !empty {
        verify_files(layout, &staged.record)?;
    }

    // After a rollback the 0.3.0 updater must recognize the same image even if it is
    // still running. Publish its digest first, so an interrupted copy is repairable too.
    if super::upgrading_core_030(layout) {
        ensure_core_digest(layout, &staged.record)?;
    }
    layout.write_record(&staged.record)?;
    if !empty {
        return Ok(());
    }
    for (name, want, cap) in staged.record.files().into_iter().rev() {
        let source = staged.dir.join(name);
        let got = copy_hashed(&source, &dest.join(name), cap)
            .map_err(|e| format!("copying {name} for version {version}: {e}"))?;
        if got != want {
            return Err(format!("{} does not match its record", source.display()));
        }
    }
    Ok(())
}

/// Reuse a receipt without changing its role or provenance.
pub(crate) fn place(layout: &Layout, staged: Staged) -> Result<Record, String> {
    let result = match layout.record(&staged.record.version) {
        Some(old) => repair_version(layout, &old, &staged).map(|()| old),
        None => prepare_version(layout, &staged).map(|()| staged.record),
    };
    let _ = make_writable_and_remove(&staged.dir);
    result
}

/// Under the install lock, after signature and payload checks. Never let a lost pointer turn
/// an update into a first install, bypassing version, OMP and store compatibility checks.
pub(crate) fn repair_current(layout: &Layout, staged: &Staged) -> Result<Option<PathBuf>, String> {
    let candidate = &staged.record;
    let folder = match current(layout) {
        Ok(Some(_)) => return Ok(None),
        // A crash after the backup rename can leave a missing pointer in an installed
        // tree. Require the same receipts and downgrade checks as a blocked pointer.
        Ok(None) if entries(layout)?.is_none() => return Ok(None),
        Ok(None) => None,
        Err(problem) => Some(release_folder(&layout.current()).map_err(|_| problem)?),
    };
    let records = layout.read_records();
    let mut selected = records.iter().filter(|r| r.role == "current");
    let old = match (
        selected.next(),
        selected.next(),
        entries(layout)?,
        records.as_slice(),
    ) {
        (Some(active), None, Some(_), _) => Some(active),
        (None, None, None, _) => None,
        // A crash after publishing the facade but before settling the first install leaves
        // one kept record. Reinstalling that exact signed release can finish activation.
        (None, None, Some(_), [r]) if r.role == "kept" && r.version == candidate.version => Some(r),
        _ => return Err(pointer_conflict(layout, "no unambiguous active release")),
    };
    let path = layout.current();
    if matches!(folder, Some((_, false))) {
        let binary = hash_if_present(&path.join(BINARY), BINARY_MAX)
            .map_err(|e| pointer_conflict(layout, e))?;
        let bridge = hash_if_present(&path.join(EXTENSION), EXTENSION_MAX)
            .map_err(|e| pointer_conflict(layout, e))?;
        if !records.iter().chain([candidate]).any(|r| {
            r.target == TARGET
                && binary.as_ref() == Some(&r.binary_sha256)
                && bridge.as_ref() == Some(&r.extension_sha256)
        }) {
            return Err(pointer_conflict(
                layout,
                "the folder is not a known Cataly release",
            ));
        }
    }
    if let Some(old) = old {
        if old.target != TARGET
            || release::Version::parse(&candidate.version) < release::Version::parse(&old.version)
        {
            return Err(pointer_conflict(
                layout,
                "the release does not match this installation",
            ));
        }
        if old.version == candidate.version {
            repair_version(layout, old, staged)?;
        } else {
            verify_files(layout, old)?;
        }
    }
    let Some((pin, _)) = folder else {
        let active = old.ok_or_else(|| pointer_conflict(layout, "missing active release"))?;
        create_atomic(&path, active.version.as_bytes()).map_err(|e| pointer_conflict(layout, e))?;
        return Ok(None);
    };
    // Keep the original outside the tree that a later uninstall retires. Neither rename can
    // replace another entry, and publishing a missing pointer must not overwrite a new file.
    let backup = layout.root.with_file_name(format!(
        "Cataly-current-backup-{}",
        crate::sys::unique_stem()
    ));
    drop(pin);
    atomicwrites::move_atomic(&path, &backup).map_err(|e| pointer_conflict(layout, e))?;
    #[cfg(debug_assertions)]
    crate::sys::fault::point("install-windows-current-backed-up");
    if let Some(old) = old
        && let Err(error) = create_atomic(&path, old.version.as_bytes())
    {
        atomicwrites::move_atomic(&backup, &path).map_err(|e| {
            format!(
                "{error}; original folder saved at {}: {e}",
                backup.display()
            )
        })?;
        return Err(error.to_string());
    }
    Ok(Some(backup))
}

/// Confirm the bridge parent can host an owner-only sibling before asking a live hub to stop.
pub(crate) fn preflight_extension(layout: &Layout) -> Result<(), String> {
    check_links(layout)?;
    let extension = entries(layout)?.map_or_else(|| layout.extension.clone(), |e| e.extension);
    let dir = crate::omp::extension::prepare_windows_parent(&extension)?;
    let probe = dir.join(format!(".cataly-{}.probe", crate::sys::unique_stem()));
    drop(create_private(&probe).map_err(|e| e.to_string())?);
    fs::remove_file(&probe).map_err(|e| format!("{}: {e}", probe.display()))
}

fn ensure_launcher(layout: &Layout, e: &Entries, current: &Record) -> Result<bool, String> {
    if let Some(hash) = hash_if_present(&layout.command, BINARY_MAX)? {
        return if hash == e.launcher_sha256 {
            Ok(false)
        } else {
            Err(foreign(&layout.command))
        };
    }
    let bin = layout
        .command
        .parent()
        .ok_or("the command has no program folder")?;
    ensure_dir(bin, 0o700)?;
    let source = layout.binary_of(&e.launcher_version);
    // If the original payload was pruned and the facade was later deleted, its replacement
    // comes from the verified active version. Remember the new hash before publishing it.
    let (source, want) = if source.is_file() {
        (source, &e.launcher_sha256)
    } else {
        let e = Entries {
            launcher_version: current.version.clone(),
            launcher_sha256: current.binary_sha256.clone(),
            extension: e.extension.clone(),
        };
        write_entries(layout, &e)?;
        (layout.binary_of(&current.version), &current.binary_sha256)
    };
    let folder = fresh_staging(layout, "launcher")?;
    let temp = folder.join(BINARY);
    let result = copy_hashed(&source, &temp, BINARY_MAX).and_then(|got| {
        if &got != want {
            return Err(format!("{} does not match its record", source.display()));
        }
        atomicwrites::move_atomic(&temp, &layout.command)
            .map_err(|e| format!("{}: {e}", layout.command.display()))
    });
    let _ = make_writable_and_remove(&folder);
    result.map(|()| true)
}

fn write_entries(layout: &Layout, e: &Entries) -> Result<(), String> {
    let bytes = serde_json::to_vec(e).map_err(|e| e.to_string())?;
    write_atomic(&layout.root.join(ENTRIES), &bytes).map_err(|e| e.to_string())
}

fn deploy_extension(layout: &Layout, e: &Entries, record: &Record) -> Result<bool, String> {
    let existing = hash_if_present(&e.extension, EXTENSION_MAX)?;
    if existing.as_deref() == Some(record.extension_sha256.as_str()) {
        return Ok(false);
    }
    if existing
        .as_ref()
        .is_some_and(|hash| !owns_extension(layout, hash))
    {
        return Err(foreign(&e.extension));
    }
    let source = layout.version_dir(&record.version).join(EXTENSION);
    let bytes = read_private(&source, EXTENSION_MAX)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{} is missing", source.display()))?;
    if crate::sys::hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref())
        != record.extension_sha256
    {
        return Err(format!("{} does not match its record", source.display()));
    }
    crate::omp::extension::prepare_windows_parent(&e.extension)?;
    if existing.is_some() {
        write_atomic(&e.extension, &bytes)
    } else {
        create_atomic(&e.extension, &bytes)
    }
    .map_err(|e| e.to_string())?;
    Ok(true)
}

/// The facade and its receipt are ready before `current` is published. After publication a hub
/// start or `status --install` can finish copying the extension from that verified version.
pub(crate) fn switch(layout: &Layout, version: &str) -> Result<(), String> {
    check_links(layout)?;
    let previous = current(layout)?;
    let record = record(layout, version)?;
    verify_files(layout, &record)?;
    let e = if let Some(e) = entries(layout)? {
        e
    } else {
        let e = Entries {
            launcher_version: version.into(),
            launcher_sha256: record.binary_sha256.clone(),
            extension: std::path::absolute(&layout.extension).map_err(|e| e.to_string())?,
        };
        write_entries(layout, &e)?;
        e
    };
    ensure_launcher(layout, &e, &record)?;
    write_atomic(&layout.current(), version.as_bytes()).map_err(|e| e.to_string())?;
    #[cfg(debug_assertions)]
    crate::sys::fault::point("install-windows-current");
    if let Err(error) = deploy_extension(layout, &e, &record) {
        // A reported failure is not a crash. Keep the old verified selection so the caller can
        // bring back the old hub; a crash instead leaves the new selection for normal recovery.
        let restored = match previous {
            Some(previous) => {
                write_atomic(&layout.current(), previous.as_bytes()).map_err(|e| e.to_string())
            }
            None => fs::remove_file(layout.current()).map_err(|e| e.to_string()),
        };
        restored.map_err(|restore| format!("{error}; could not restore activation: {restore}"))?;
        return Err(error);
    }
    Ok(())
}

pub(crate) fn create_links(layout: &Layout) -> Result<(), String> {
    sync_runtime(layout).map(drop)
}

pub(crate) fn sync_runtime(layout: &Layout) -> Result<bool, String> {
    if layout.package.is_some() {
        return Ok(false);
    }
    ensure_active_layout(layout)?;
    let version = current(layout)?.ok_or("no version is active")?;
    let record = record(layout, &version)?;
    let e = entries(layout)?.ok_or("the installation has no entrypoint receipt")?;
    let launcher = ensure_launcher(layout, &e, &record)?;
    deploy_extension(layout, &e, &record).map(|extension| launcher || extension)
}

/// Try the binary first: a still-running image cannot be deleted. Leave its extension and
/// record intact so a future switch can retry removal without creating a partial version.
pub(super) fn remove_kept(dir: &Path) -> Result<bool, String> {
    let binary = dir.join(BINARY);
    match fs::remove_file(&binary) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) if image_in_use(&e) => return Ok(false),
        Err(e) => return Err(format!("{}: {e}", binary.display())),
    }
    make_writable_and_remove(dir).map(|()| true)
}

fn record(layout: &Layout, version: &str) -> Result<Record, String> {
    let record = layout
        .record(version)
        .ok_or_else(|| format!("version {version} has no record"))?;
    if record.target != TARGET {
        return Err(format!("version {version} is not an install for {TARGET}"));
    }
    Ok(record)
}

pub(crate) fn restart_exe() -> Result<PathBuf, String> {
    let Some(root) = running_root() else {
        return running_exe();
    };
    let layout = layout(Some(&root))?;
    ensure_active_layout(&layout)?;
    let active = current(&layout)?.ok_or("no version is active")?;
    verify_files(&layout, &record(&layout, &active)?)?;
    Ok(layout.binary_of(&active))
}

/// Recheck after the hub takes its start/stop lock. An uninstall may have acquired the same
/// lock after this image first prepared its runtime and before it tried to bind the endpoint.
pub(crate) fn ensure_windows_runtime_active() -> Result<(), String> {
    let Some(root) = running_root() else {
        return Ok(());
    };
    let layout = layout(Some(&root))?;
    ensure_active_layout(&layout)?;
    current(&layout)?
        .map(drop)
        .ok_or("no version is active".into())
}

pub(crate) fn runtime_behind() -> Result<Option<Behind>, String> {
    let Some(root) = running_root() else {
        return Ok(None);
    };
    let layout = layout(Some(&root))?;
    ensure_active_layout(&layout)?;
    let version = current(&layout)?.ok_or("no version is active")?;
    let e = entries(&layout)?.ok_or("the installation has no entrypoint receipt")?;
    let active = record(&layout, &version)?;
    if hash_if_present(&e.extension, EXTENSION_MAX)?.as_deref()
        != Some(active.extension_sha256.as_str())
    {
        let LockOutcome::Acquired(_lock) =
            lock::acquire(&layout.lock()).map_err(|e| e.to_string())?
        else {
            return Err("an install or update is switching the extension".into());
        };
        sync_runtime(&layout)?;
    }
    // The pointer is authoritative; a misplaced image must not cause a recursive handover.
    let version = current(&layout)?.ok_or("no version is active")?;
    if release::VERSION == version {
        return Ok(None);
    }
    if std::env::var_os(RUNTIME_SYNCED).as_deref() == Some(OsStr::new(&version)) {
        return Err(format!(
            "the installed hub was brought to {version} but still reports {}",
            release::VERSION
        ));
    }
    verify_files(&layout, &record(&layout, &version)?)?;
    Ok(Some(Behind {
        run: layout.binary_of(&version),
        version,
    }))
}

/// Runs before CLI parsing, only in the canonical `<root>/bin/cataly.exe` installed facade.
pub(crate) fn dispatch_windows_entrypoint() -> Option<ExitCode> {
    let exe = fs::canonicalize(running_exe().ok()?).ok()?;
    let bin = exe.parent()?;
    let root = bin.parent()?;
    if exe.file_name()? != BINARY || bin.file_name()? != "bin" || !root.join(ENTRIES).exists() {
        return None;
    }
    let run = || {
        let layout = layout(Some(root))?;
        check_private_dir(root).map_err(|e| e.to_string())?;
        entries(&layout)?.ok_or("the installation has no entrypoint receipt")?;
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        // A failed cleanup can be retried via the facade until the image is removed.
        if args.first().is_none_or(|arg| arg != "uninstall") {
            ensure_active_layout(&layout)?;
        }
        if matches!(args.as_slice(), [arg] if arg == crate::sys::service::STARTUP_ARG) {
            crate::sys::service::start_registered(&layout)?;
            return Ok(ExitCode::SUCCESS);
        }
        let version = current(&layout)?.ok_or("no version is active; rerun install.ps1")?;
        let binary = layout.binary_of(&version);
        check_file(&binary)?;
        let status = Command::new(binary)
            .args(args)
            .status()
            .map_err(|e| e.to_string())?;
        Ok(ExitCode::from(
            status
                .code()
                .and_then(|code| u8::try_from(code).ok())
                .unwrap_or(1),
        ))
    };
    Some(run().unwrap_or_else(|e: String| {
        eprintln!("cataly: {e}");
        ExitCode::FAILURE
    }))
}

fn removal_entries(layout: &Layout, approve: &mut dyn FnMut(&[&str])) -> Result<Entries, String> {
    if !native_root(layout, false)? {
        return Err("no native installation was found".into());
    }
    current(layout)?;
    let e = entries(layout)?.ok_or("no native installation was found")?;
    let records = layout.read_records();
    // A user-supplied prefix never authorizes recursive deletion of a folder holding
    // unrelated files. The receipt owns only these program entries and our atomic temporaries.
    for entry in fs::read_dir(&layout.root).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or("the program folder has an unrelated entry")?;
        match name {
            "bin" => desktop::check_bin(layout, approve)?,
            "versions" | "records" | "staging" => {
                check_program_dir(&entry.path(), name, &records, approve)?;
            }
            RETIRING => {
                retirement_token(&entry.path())?;
            }
            _ if PROGRAM_ENTRIES.contains(&name)
                || PROGRAM_ENTRIES
                    .iter()
                    .any(|prefix| atomic_temp(prefix, name)) =>
            {
                check_file(&entry.path())?;
            }
            _ => return Err(unrelated(&entry.path())),
        }
        approve(&[name]);
    }
    if hash_if_present(&layout.command, BINARY_MAX)?.is_some_and(|hash| hash != e.launcher_sha256) {
        return Err(foreign(&layout.command));
    }
    Ok(e)
}

fn unrelated(path: &Path) -> String {
    format!(
        "{} is not part of this installation; move it away before uninstalling",
        path.display()
    )
}

fn check_program_dir(
    dir: &Path,
    kind: &str,
    records: &[Record],
    approve: &mut dyn FnMut(&[&str]),
) -> Result<(), String> {
    check_private_dir(dir).map_err(|e| e.to_string())?;
    let known = |name: &str| {
        records
            .iter()
            .find(|r| r.version == name && r.target == TARGET)
    };
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| unrelated(&entry.path()))?;
        match kind {
            "versions" => {
                let path = entry.path();
                let record = known(name).ok_or_else(|| unrelated(&path))?;
                let (_pin, _) = release_folder(&path)?;
                for (leaf, want, cap) in record.files() {
                    let file = path.join(leaf);
                    if let Some(hash) = hash_if_present(&file, cap)? {
                        if hash != want {
                            return Err(unrelated(&file));
                        }
                        approve(&[kind, name, leaf]);
                    }
                }
            }
            "records" if name.strip_suffix(".json").and_then(known).is_some() => {}
            "records" => {
                let path = entry.path();
                let record = name
                    .strip_suffix(".core")
                    .and_then(known)
                    .ok_or_else(|| unrelated(&path))?;
                let digest = read_private(&path, 64).map_err(|e| e.to_string())?;
                if !digest.is_some_and(|d| {
                    super::owns_core_digest(&path.with_extension("json"), record, &d)
                }) {
                    return Err(unrelated(&path));
                }
            }
            // An interrupted stage can include incomplete files with no receipt. Don't
            // recursively erase an unknown tree; signed install can clear stale staging.
            _ => return Err(unrelated(&entry.path())),
        }
        approve(&[kind, name]);
    }
    Ok(())
}

fn retirement_token(marker: &Path) -> Result<Option<String>, String> {
    let Some(bytes) = read_private(marker, 256).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let token = String::from_utf8(bytes).map_err(|e| e.to_string())?;
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        return Err(format!("{} is not an uninstall receipt", marker.display()));
    }
    Ok(Some(token))
}

// Approval visits children first. Store the stack backwards so the helper can commit
// each deletion with just a truncation, including across a timeout and a fresh Setup.
fn removal_plan(layout: &Layout) -> Result<(Entries, String, bool), String> {
    let mut stack = Vec::new();
    let entries = removal_entries(layout, &mut |parts| {
        // PATH removal consumes its own receipt. A later file there isn't ours.
        if parts != [RETIRING] && parts != [windows_path::RECEIPT] {
            stack.push(parts.join("\\"));
        }
    })?;
    let token = retirement_token(&layout.root.join(RETIRING))?;
    let pending = retire::pending(&layout.root)?;
    if let Some((plan, moved)) = &pending
        && (*moved || token.as_deref() != plan.split('|').next())
    {
        return Err(format!(
            "Finish the previous removal before uninstalling {}",
            layout.root.display()
        ));
    }
    let token = match token {
        Some(token) => token,
        None => retire::new_token(&layout.root, &crate::sys::unique_stem())?,
    };
    stack.push(token);
    stack.reverse();
    let plan = stack.join("|");
    if plan.len() as u64 > retire::PLAN_MAX {
        return Err("Too many program entries for Windows removal".into());
    }
    absent(&retire::destination(&layout.root, &plan)?)?;
    Ok((entries, plan, pending.is_some()))
}

/// Under the install lock, before stopping a hub or disabling sign-in startup.
pub(crate) fn preflight_remove(layout: &Layout, purge: Option<&Paths>) -> Result<(), String> {
    removal_plan(layout)?;
    if let Some(paths) = purge {
        purge::check(layout, paths)?;
    }
    desktop::unregister(layout, false)
}

/// Windows cannot remove an executable while it is mapped into an installed invocation (or
/// its facade). Commit a durable tombstone under the install lock, then let a Windows inbox
/// process retire the folder as soon as those images exit. It is safe to retry; a new install
/// cannot proceed while the tombstone exists, and deletion targets a unique retired folder.
pub(crate) fn remove_all(
    layout: &Layout,
    purge: Option<&Paths>,
    release_startup_locks: impl FnOnce(),
) -> Result<(), String> {
    let (e, plan, replace) = removal_plan(layout)?;
    let notify = std::env::var_os("CATALY_SETUP_REMOVAL").as_deref() == Some(OsStr::new("1"));
    let mut cleanup = retire::command(&layout.root, &plan, false, notify)?;
    windows_path::remove_user_path(layout)?;
    if hash_if_present(&e.extension, EXTENSION_MAX)
        .ok()
        .flatten()
        .is_some_and(|hash| owns_extension(layout, &hash))
    {
        fs::remove_file(&e.extension)
            .map_err(|error| format!("{}: {error}", e.extension.display()))?;
    }
    let marker = layout.root.join(RETIRING);
    let token = plan.split('|').next().unwrap_or_default();
    write_atomic(&marker, token.as_bytes()).map_err(|e| e.to_string())?;
    let ticket = layout.root.with_added_extension(RETIRING);
    let publish = if replace { write_atomic } else { create_atomic };
    publish(&ticket, plan.as_bytes()).map_err(|e| e.to_string())?;
    if let Some(paths) = purge {
        // Keep the state and startup locks through deletion. Once the tombstone
        // excludes all new starts, unlink only the two guards and empty parents.
        purge::remove(layout, paths)?;
        release_startup_locks();
        purge::finish(layout, paths)?;
    }
    desktop::unregister(layout, true)?;
    cleanup
        .spawn()
        .map(drop)
        .map_err(|e| format!("could not start Windows cleanup: {e}; retry `cataly uninstall`"))
}

#[cfg(test)]
mod tests {
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::{
        BINARY, EXTENSION, Layout, Record, TARGET, check_program_dir, claim_native_root, current,
        fs, retire, switch, sync_runtime, write_atomic,
    };
    use crate::sys::fs::ensure_private_dir;
    use crate::sys::fs::tests::scratch;
    use crate::sys::install::{Staged, clear_staging, fresh_staging, settle_records};
    use crate::sys::release::{self, sha256};

    #[test]
    fn cleanup_rejects_late_arrivals_and_a_replaced_tombstone_before_moving_anything() {
        let dir = scratch("late-uninstall");
        let root = dir.join("Cataly");
        let plan = r"1-2|bin|bin\cataly.exe";
        let retired = retire::destination(&root, plan).unwrap();
        let ticket = root.with_added_extension("uninstalling");
        write_atomic(&ticket, plan.as_bytes()).unwrap();
        let marker = root.join("uninstalling");
        let exe = root.join("bin/cataly.exe");
        let note = root.join("bin/notes.txt");
        ensure_private_dir(exe.parent().unwrap()).unwrap();
        write_atomic(&exe, b"program").unwrap();
        write_atomic(&marker, b"1-2").unwrap();
        write_atomic(&note, b"keep").unwrap();
        let cleanup = || {
            retire::command(&root, plan, false, false)
                .unwrap()
                .status()
                .unwrap()
        };
        assert!(!cleanup().success());
        assert_eq!(fs::read(&note).unwrap(), b"keep");
        assert!(exe.exists() && !retired.exists());
        fs::remove_file(note).unwrap();
        write_atomic(&marker, b"3-4").unwrap();
        assert!(!cleanup().success());
        assert!(exe.exists() && !retired.exists());
        write_atomic(&marker, b"1-2").unwrap();
        assert!(cleanup().success());
        assert!(!root.exists() && !retired.exists() && !ticket.exists());
    }

    const PLAN: &str = r"1-2|current|bin|bin\cataly.exe";

    fn moved_program(root: &Path) -> PathBuf {
        let retired = retire::destination(root, PLAN).unwrap();
        ensure_private_dir(&root.join("bin")).unwrap();
        write_atomic(&root.join("bin/cataly.exe"), b"old program").unwrap();
        write_atomic(&root.join("current"), b"1.0.0").unwrap();
        write_atomic(&root.join("uninstalling"), b"1-2").unwrap();
        write_atomic(&root.with_added_extension("uninstalling"), PLAN.as_bytes()).unwrap();
        fs::rename(root, &retired).unwrap();
        retired
    }

    #[test]
    fn cleanup_retries_a_locked_file_after_deleting_a_sibling_directory() {
        let dir = scratch("retired-locked");
        let root = dir.join("Cataly");
        let retired = moved_program(&root);
        let lock = reader_without_delete_sharing(&retired.join("current"));
        let mut helper = retire::command(&root, PLAN, true, false)
            .unwrap()
            .spawn()
            .unwrap();
        let bin = retired.join("bin");
        let deadline = Instant::now() + Duration::from_secs(5);
        while bin.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let partial = !bin.exists() && retired.join("current").exists();
        drop(lock);
        let status = helper.wait().unwrap();
        assert!(partial && status.success());
        assert!(!retired.exists() && !root.with_added_extension("uninstalling").exists());
    }

    #[test]
    fn cleanup_timeout_preserves_only_remaining_names_and_never_retires_a_reinstall() {
        let dir = scratch("retired-timeout");
        let root = dir.join("Cataly");
        let retired = moved_program(&root);
        let lock = reader_without_delete_sharing(&retired.join("current"));
        let timeout = retire::command(&root, PLAN, true, false)
            .unwrap()
            .arg("1")
            .status()
            .unwrap();
        assert!(!timeout.success());
        assert!(!retired.join("bin").exists());
        assert_eq!(fs::read(retired.join("current")).unwrap(), b"1.0.0");
        drop(lock);

        // A fresh Setup reads the reduced ticket, not the initial approval. Even a
        // later arrival with the exact name of the removed executable is unrelated.
        ensure_private_dir(&root).unwrap();
        write_atomic(&root.join("current"), b"new program").unwrap();
        let late = retired.join("bin/cataly.exe");
        ensure_private_dir(&retired.join("bin")).unwrap();
        write_atomic(&late, b"keep").unwrap();
        let retry = || {
            let (plan, moved) = retire::pending(&root).unwrap().unwrap();
            assert!(moved);
            retire::command(&root, &plan, moved, false)
                .unwrap()
                .status()
                .unwrap()
        };
        assert!(!retry().success());
        assert_eq!(fs::read(&late).unwrap(), b"keep");
        fs::remove_file(late).unwrap();
        fs::remove_dir(retired.join("bin")).unwrap();
        assert!(retry().success());
        assert_eq!(fs::read(root.join("current")).unwrap(), b"new program");
        assert!(!retired.exists() && retire::pending(&root).unwrap().is_none());
    }

    #[test]
    fn cleanup_refuses_a_replaced_retired_marker_or_junction() {
        let dir = scratch("retired-replaced");
        let root = dir.join("Cataly");
        let retired = moved_program(&root);
        let marker = retired.join("uninstalling");
        write_atomic(&marker, b"3-4").unwrap();
        assert!(retire::pending(&root).is_err());
        let retry = || {
            retire::command(&root, PLAN, true, false)
                .unwrap()
                .status()
                .unwrap()
        };
        assert!(!retry().success());
        assert_eq!(fs::read(retired.join("current")).unwrap(), b"1.0.0");
        write_atomic(&marker, b"1-2").unwrap();
        let outside = dir.join("outside");
        fs::rename(retired.join("bin"), &outside).unwrap();
        let system = PathBuf::from(winsafe::GetSystemDirectory().unwrap());
        let junction = std::process::Command::new(system.join("cmd.exe"))
            .args(["/D", "/C", "mklink", "/J", "bin"])
            .arg(&outside)
            .current_dir(&retired)
            .output()
            .unwrap();
        assert!(junction.status.success(), "{junction:?}");
        assert!(!retry().success());
        assert_eq!(fs::read(outside.join(BINARY)).unwrap(), b"old program");
        fs::remove_dir(retired.join("bin")).unwrap();
    }

    fn moved_with_only_marker(root: &Path) -> (String, PathBuf) {
        ensure_private_dir(root).unwrap();
        let token = retire::new_token(root, &crate::sys::unique_stem()).unwrap();
        let retired = retire::destination(root, &token).unwrap();
        write_atomic(&root.join("uninstalling"), token.as_bytes()).unwrap();
        write_atomic(&root.with_added_extension("uninstalling"), token.as_bytes()).unwrap();
        fs::rename(root, &retired).unwrap();
        (token, retired)
    }

    #[test]
    fn cleanup_resumes_after_deleting_the_last_marker_before_the_directory() {
        // A second interruption can leave just a prefix of the restored marker.
        for (label, written) in [
            ("retired-last-marker", None),
            ("retired-empty-marker", Some(0)),
            ("retired-partial-marker", Some(1)),
        ] {
            let dir = scratch(label);
            let root = dir.join("Cataly");
            let (token, retired) = moved_with_only_marker(&root);
            let marker = retired.join("uninstalling");
            if let Some(written) = written {
                write_atomic(&marker, &token.as_bytes()[..written]).unwrap();
            } else {
                fs::remove_file(&marker).unwrap();
            }
            ensure_private_dir(&root).unwrap();
            write_atomic(&root.join("current"), b"replacement").unwrap();

            let (plan, moved) = retire::pending(&root).unwrap().unwrap();
            assert!(moved);
            assert_eq!(plan, token);
            assert_eq!(fs::read(&marker).unwrap(), token.as_bytes());
            let status = retire::command(&root, &plan, true, false)
                .unwrap()
                .status()
                .unwrap();
            assert!(status.success());
            assert!(!retired.exists() && !root.with_added_extension("uninstalling").exists());
            assert_eq!(fs::read(root.join("current")).unwrap(), b"replacement");
        }
    }

    #[test]
    fn cleanup_refuses_a_wrong_final_marker_or_a_partial_marker_with_other_entries() {
        let dir = scratch("retired-marker-conflict");
        let root = dir.join("Cataly");
        let (token, retired) = moved_with_only_marker(&root);
        let marker = retired.join("uninstalling");
        let ticket = root.with_added_extension("uninstalling");
        let refused = |bytes: &[u8]| {
            write_atomic(&marker, bytes).unwrap();
            assert!(retire::pending(&root).is_err());
            assert_eq!(fs::read(&marker).unwrap(), bytes);
            assert_eq!(fs::read(&ticket).unwrap(), token.as_bytes());
        };
        refused(if token.starts_with('1') { b"2" } else { b"1" });

        let late = retired.join("notes.txt");
        write_atomic(&late, b"keep").unwrap();
        refused(&token.as_bytes()[..token.len() - 1]);
        assert_eq!(fs::read(late).unwrap(), b"keep");
    }

    #[test]
    fn cleanup_requires_the_original_empty_directory_and_exhausted_ticket_without_a_marker() {
        let dir = scratch("retired-unmarked");
        let root = dir.join("Cataly");
        let (token, retired) = moved_with_only_marker(&root);
        let ticket = root.with_added_extension("uninstalling");
        let marker = retired.join("uninstalling");
        let refused = |plan: &str, helper: &mut std::process::Command| {
            assert!(retire::pending(&root).is_err());
            assert!(!helper.status().unwrap().success());
            assert!(retired.is_dir() && !marker.exists());
            assert_eq!(fs::read(&ticket).unwrap(), plan.as_bytes());
        };

        let unfinished = format!("{token}|current");
        write_atomic(&ticket, unfinished.as_bytes()).unwrap();
        let mut helper = retire::command(&root, &unfinished, true, false).unwrap();
        fs::remove_file(&marker).unwrap();
        refused(&unfinished, helper.arg("1"));

        // Even a helper prepared before the change must recheck the directory.
        write_atomic(&ticket, token.as_bytes()).unwrap();
        let mut retry = retire::command(&root, &token, true, false).unwrap();
        retry.arg("1");
        let late = retired.join("notes.txt");
        write_atomic(&late, b"keep").unwrap();
        refused(&token, &mut retry);
        assert_eq!(fs::read(&late).unwrap(), b"keep");
        fs::remove_file(late).unwrap();

        fs::rename(&retired, dir.join("original")).unwrap();
        ensure_private_dir(&retired).unwrap();
        refused(&token, &mut retry);
    }

    #[test]
    fn cleanup_finishes_an_exhausted_ticket_before_or_after_a_reinstall() {
        let dir = scratch("retired-finished");
        let root = dir.join("program");
        let token = "1700000000000-0-123-42";
        let retired = retire::destination(&root, token).unwrap();
        let ticket = root.with_added_extension("uninstalling");
        write_atomic(&ticket, token.as_bytes()).unwrap();
        assert!(retire::pending(&root).unwrap().is_none());
        assert!(!root.exists() && !retired.exists() && !ticket.exists());

        let layout = layout_with(&dir, &["2.0.0"]);
        switch(&layout, "2.0.0").unwrap();
        write_atomic(&ticket, token.as_bytes()).unwrap();
        super::preflight_remove(&layout, None).unwrap();
        assert!(!ticket.exists() && !retired.exists());
        assert_eq!(fs::read(layout.runtime()).unwrap(), IMAGE);
        assert_eq!(current(&layout).unwrap().as_deref(), Some("2.0.0"));
    }

    #[test]
    fn cleanup_preserves_an_active_ticket_and_a_concurrent_replacement_removal() {
        let dir = scratch("retired-concurrent");
        let root = dir.join("Cataly");
        ensure_private_dir(&root).unwrap();
        let token = retire::new_token(&root, &crate::sys::unique_stem()).unwrap();
        let ticket = root.with_added_extension("uninstalling");
        let retired = retire::destination(&root, &token).unwrap();
        write_atomic(&ticket, token.as_bytes()).unwrap();
        write_atomic(&root.join("uninstalling"), token.as_bytes()).unwrap();
        let (active, moved) = retire::pending(&root).unwrap().unwrap();
        assert!(!moved);
        assert_eq!(active, token);
        fs::rename(&root, &retired).unwrap();
        let (plan, moved) = retire::pending(&root).unwrap().unwrap();
        assert!(moved);
        fs::remove_file(retired.join("uninstalling")).unwrap();
        fs::remove_dir(&retired).unwrap();

        // Another finisher gets there first, and a subsequent uninstall has
        // published its own plan before the delayed helper acquires the ticket.
        assert!(retire::pending(&root).unwrap().is_none());
        ensure_private_dir(&root).unwrap();
        write_atomic(&root.join("current"), b"replacement").unwrap();
        write_atomic(&root.join("uninstalling"), b"1-2").unwrap();
        write_atomic(&ticket, PLAN.as_bytes()).unwrap();
        let delayed = retire::command(&root, &plan, moved, false)
            .unwrap()
            .arg("1")
            .status()
            .unwrap();
        assert!(!delayed.success());
        assert_eq!(fs::read(&ticket).unwrap(), PLAN.as_bytes());
        assert_eq!(fs::read(root.join("current")).unwrap(), b"replacement");
        assert!(!retired.exists());
    }

    #[test]
    fn cleanup_will_not_claim_an_unrelated_sibling_receipt() {
        let dir = scratch("retirement-collision");
        let layout = layout_with(&dir, &["2.0.0"]);
        switch(&layout, "2.0.0").unwrap();
        let ticket = layout.root.with_added_extension("uninstalling");
        for receipt in [PLAN, "123", "123-1700000000000-0|current"] {
            write_atomic(&ticket, receipt.as_bytes()).unwrap();
            assert!(super::preflight_remove(&layout, None).is_err());
            assert_eq!(fs::read(&ticket).unwrap(), receipt.as_bytes());
        }
        assert!(!layout.root.join("uninstalling").exists());
        assert_eq!(fs::read(layout.runtime()).unwrap(), IMAGE);
    }

    #[test]
    fn removal_does_not_claim_an_unrecorded_folder_even_if_the_names_match() {
        let dir = scratch("windows-unknown-version");
        let versions = dir.join("versions");
        let misplaced = versions.join("1.0.0");
        ensure_private_dir(&misplaced).unwrap();
        let exe = misplaced.join(BINARY);
        write_atomic(&exe, b"another program").unwrap();
        let error = check_program_dir(&versions, "versions", &[], &mut |_| {}).unwrap_err();
        assert!(error.contains("1.0.0"), "{error}");
        assert_eq!(fs::read(&exe).unwrap(), b"another program");
    }

    #[test]
    fn removal_accepts_core_receipts_but_not_unrelated_markers() {
        let dir = scratch("windows-core-removal");
        let layout = layout_with(&dir, &["0.3.0", "2.0.0"]);
        switch(&layout, "2.0.0").unwrap();
        let receipt = layout.record_file("0.3.0");
        let marker = receipt.with_extension("core");
        let old = layout.record("0.3.0").unwrap();
        let mut legacy = serde_json::to_value(&old).unwrap();
        legacy["edition"] = "core".into();
        write_atomic(&receipt, &serde_json::to_vec(&legacy).unwrap()).unwrap();
        write_atomic(&marker, old.binary_sha256.as_bytes()).unwrap();
        super::preflight_remove(&layout, None).unwrap();

        let stale = sha256(b"another build");
        write_atomic(&marker, stale.as_bytes()).unwrap();
        assert!(super::preflight_remove(&layout, None).is_err());
        assert_eq!(fs::read(&marker).unwrap(), stale.as_bytes());

        // Switching to Full left the old digest, even after a role rewrite.
        legacy["edition"] = "full".into();
        write_atomic(&receipt, &serde_json::to_vec(&legacy).unwrap()).unwrap();
        super::preflight_remove(&layout, None).unwrap();
        layout.write_record(&old).unwrap();
        super::preflight_remove(&layout, None).unwrap();
        write_atomic(&marker, b"personal notes").unwrap();
        assert!(super::preflight_remove(&layout, None).is_err());
        assert_eq!(fs::read(&marker).unwrap(), b"personal notes");

        write_atomic(&marker, stale.as_bytes()).unwrap();
        settle_records(&layout, None).unwrap();
        crate::sys::install::retain(&layout).unwrap();
        assert!(!marker.exists() && !receipt.exists());
        assert_eq!(fs::read(layout.runtime()).unwrap(), IMAGE);
    }

    const IMAGE: &[u8] = b"binary 2.0.0";

    fn layout_with(dir: &Path, releases: &[&str]) -> Layout {
        let root = dir.join("program");
        let layout = Layout {
            command: root.join("bin").join(BINARY),
            root,
            extension: dir.join("omp/extensions").join(EXTENSION),
            package: None,
        };
        ensure_private_dir(&layout.root).unwrap();
        claim_native_root(&layout).unwrap();
        for &version in releases {
            let dir = layout.version_dir(version);
            ensure_private_dir(&dir).unwrap();
            let bin = format!("binary {version}");
            let ext = format!("extension {version}");
            write_atomic(&dir.join(BINARY), bin.as_bytes()).unwrap();
            write_atomic(&dir.join(EXTENSION), ext.as_bytes()).unwrap();
            layout
                .write_record(&Record {
                    version: version.into(),
                    commit: "test".into(),
                    target: TARGET.into(),
                    binary_sha256: sha256(bin.as_bytes()),
                    extension_sha256: sha256(ext.as_bytes()),
                    source: "test".into(),
                    installed_ms: 0,
                    role: "kept".into(),
                })
                .unwrap();
        }
        layout
    }

    fn stage(layout: &Layout, tag: &str, image: &[u8]) -> Staged {
        let dir = fresh_staging(layout, tag).unwrap();
        let bridge = b"extension 2.0.0";
        write_atomic(&dir.join(BINARY), image).unwrap();
        write_atomic(&dir.join(EXTENSION), bridge).unwrap();
        let mut report = release::report();
        report.version = "2.0.0".into();
        report.commit = "test".into();
        Staged {
            dir,
            record: Record {
                version: report.version.clone(),
                commit: report.commit.clone(),
                target: TARGET.into(),
                binary_sha256: sha256(image),
                extension_sha256: sha256(bridge),
                source: "update".into(),
                installed_ms: 1,
                role: "kept".into(),
            },
            report,
        }
    }

    fn reader_without_delete_sharing(path: &Path) -> fs::File {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(path)
            .unwrap()
    }

    #[test]
    fn fresh_install_activates_while_the_staged_executable_is_open() {
        let dir = scratch("windows-open-candidate");
        let layout = layout_with(&dir, &[]);
        let staged = stage(&layout, "install", IMAGE);
        let expected = staged.record.clone();
        let original = staged.dir.clone();
        let reader = reader_without_delete_sharing(&original.join(BINARY));

        // NTFS witness: the old MoveFileExW of the populated directory is denied.
        let moved = layout.staging().join("moved");
        let denied = atomicwrites::move_atomic(&staged.dir, &moved).unwrap_err();
        eprintln!("Moving the staged directory with its executable open: {denied}");
        assert_eq!(denied.raw_os_error(), Some(5));

        let placed = super::place(&layout, staged).unwrap();
        assert_eq!(placed, expected);
        assert_eq!(current(&layout).unwrap(), None);
        switch(&layout, &placed.version).unwrap();
        assert_eq!(current(&layout).unwrap().as_deref(), Some("2.0.0"));
        assert_eq!(layout.record("2.0.0").unwrap(), expected);
        assert_eq!(fs::read(layout.runtime()).unwrap(), IMAGE);
        assert_eq!(fs::read(&layout.extension).unwrap(), b"extension 2.0.0");

        let stale = fresh_staging(&layout, "stale").unwrap();
        write_atomic(&stale.join("partial"), b"unfinished").unwrap();
        clear_staging(&layout).unwrap();
        assert!(!stale.try_exists().unwrap());
        assert_eq!(fs::read(original.join(BINARY)).unwrap(), IMAGE);

        let retry = stage(&layout, "retry", IMAGE);
        let placed = super::place(&layout, retry).unwrap();
        assert_eq!(placed, expected);
        switch(&layout, &placed.version).unwrap();
        assert_eq!(current(&layout).unwrap().as_deref(), Some("2.0.0"));
        assert_eq!(layout.record("2.0.0").unwrap(), expected);
        assert_eq!(fs::read(layout.runtime()).unwrap(), IMAGE);
        assert_eq!(fs::read(&layout.extension).unwrap(), b"extension 2.0.0");

        drop(reader);
        clear_staging(&layout).unwrap();
        assert!(!original.try_exists().unwrap());
    }

    #[test]
    fn an_empty_private_version_folder_can_be_completed_without_a_receipt() {
        let dir = scratch("windows-empty-version");
        let layout = layout_with(&dir, &[]);
        ensure_private_dir(&layout.version_dir("2.0.0")).unwrap();

        let placed = super::place(&layout, stage(&layout, "install", IMAGE)).unwrap();
        assert_eq!(layout.record("2.0.0").unwrap(), placed);
        switch(&layout, &placed.version).unwrap();
        assert_eq!(fs::read(layout.runtime()).unwrap(), IMAGE);
        assert_eq!(fs::read(&layout.extension).unwrap(), b"extension 2.0.0");
    }

    #[test]
    fn an_unrecorded_version_with_unrelated_files_is_left_alone() {
        let dir = scratch("windows-unrelated-version");
        let layout = layout_with(&dir, &[]);
        let version = layout.version_dir("2.0.0");
        ensure_private_dir(&version).unwrap();
        let notes = version.join("notes");
        write_atomic(&notes, b"keep").unwrap();

        assert!(super::place(&layout, stage(&layout, "install", IMAGE)).is_err());
        assert_eq!(fs::read(notes).unwrap(), b"keep");
        assert!(!version.join(BINARY).try_exists().unwrap());
        assert!(!version.join(EXTENSION).try_exists().unwrap());
        assert!(!layout.record_file("2.0.0").try_exists().unwrap());
    }

    #[test]
    fn an_unrecorded_partial_version_is_not_claimed_or_completed() {
        let dir = scratch("windows-unclaimed-version");
        let layout = layout_with(&dir, &[]);
        let version = layout.version_dir("2.0.0");
        ensure_private_dir(&version).unwrap();
        write_atomic(&version.join(BINARY), IMAGE).unwrap();

        assert!(super::place(&layout, stage(&layout, "install", IMAGE)).is_err());
        assert_eq!(fs::read(version.join(BINARY)).unwrap(), IMAGE);
        assert!(!version.join(EXTENSION).try_exists().unwrap());
        assert!(!layout.record_file("2.0.0").try_exists().unwrap());
    }

    #[test]
    fn a_kept_receipt_allows_finishing_an_interrupted_copy_before_activation() {
        for (case, truncated) in [
            ("windows-missing-binary", false),
            ("windows-truncated-binary", true),
        ] {
            let dir = scratch(case);
            let layout = layout_with(&dir, &["1.0.0"]);
            switch(&layout, "1.0.0").unwrap();
            let staged = stage(&layout, "update", IMAGE);
            layout.write_record(&staged.record).unwrap();
            let version = layout.version_dir("2.0.0");
            ensure_private_dir(&version).unwrap();
            write_atomic(&version.join(EXTENSION), b"extension 2.0.0").unwrap();
            if truncated {
                write_atomic(&version.join(BINARY), b"binary").unwrap();
            }
            let unrelated = version.join("notes");
            write_atomic(&unrelated, b"keep").unwrap();

            assert!(switch(&layout, "2.0.0").is_err());
            let _reader = reader_without_delete_sharing(&staged.dir.join(BINARY));
            let placed = super::place(&layout, staged).unwrap();
            assert_eq!(placed.role, "kept");
            assert_eq!(current(&layout).unwrap().as_deref(), Some("1.0.0"));
            assert_eq!(fs::read(&layout.extension).unwrap(), b"extension 1.0.0");
            switch(&layout, &placed.version).unwrap();
            assert_eq!(fs::read(layout.runtime()).unwrap(), IMAGE);
            assert_eq!(fs::read(unrelated).unwrap(), b"keep");
        }
    }

    #[test]
    fn setup_over_core_preserves_the_030_updaters_identity_after_rollback() {
        let dir = scratch("windows-core-rollback");
        let layout = layout_with(&dir, &["0.3.0"]);
        let original = layout.record("0.3.0").unwrap();
        let marker = |version| layout.record_file(version).with_extension("core");
        write_atomic(&marker("0.3.0"), original.binary_sha256.as_bytes()).unwrap();
        switch(&layout, "0.3.0").unwrap();
        settle_records(&layout, None).unwrap();

        let next = marker("2.0.0");
        write_atomic(&next, b"personal notes").unwrap();
        assert!(super::place(&layout, stage(&layout, "blocked", IMAGE)).is_err());
        assert_eq!(fs::read(&next).unwrap(), b"personal notes");
        fs::remove_file(next).unwrap();

        let placed = super::place(&layout, stage(&layout, "setup", IMAGE)).unwrap();
        switch(&layout, &placed.version).unwrap();
        settle_records(&layout, Some("0.3.0")).unwrap();
        let _live = reader_without_delete_sharing(&layout.runtime());
        switch(&layout, "0.3.0").unwrap();
        settle_records(&layout, Some(&placed.version)).unwrap();

        // With no edition in the JSON, 0.3.0 only reuses a retained executable
        // when the companion digest matches. Replacing this open image would fail.
        let retained = layout.record(&placed.version).unwrap();
        assert_eq!(retained.role, "previous");
        assert_eq!(
            fs::read_to_string(marker(&placed.version)).unwrap(),
            retained.binary_sha256
        );
        assert_eq!(fs::read(layout.runtime()).unwrap(), b"binary 0.3.0");
        assert_eq!(fs::read(layout.binary_of(&placed.version)).unwrap(), IMAGE);
        assert!(crate::sys::install::upgrading_core_030(&layout));
        super::preflight_remove(&layout, None).unwrap();
    }

    #[test]
    fn rollback_allows_repair_but_not_replacement_of_a_retained_release() {
        let dir = scratch("windows-retained-release");
        let layout = layout_with(&dir, &["1.0.0", "2.0.0"]);
        let activate = |version| {
            let was = current(&layout).unwrap();
            switch(&layout, version).unwrap();
            settle_records(&layout, was.as_deref()).unwrap();
        };
        activate("1.0.0");
        activate("2.0.0");
        let replacement = || stage(&layout, "replacement", b"another build");
        assert!(super::place(&layout, replacement()).is_err());
        assert_eq!(fs::read(layout.runtime()).unwrap(), IMAGE);

        activate("1.0.0");
        let retained = layout.binary_of("2.0.0");
        let previous = layout.record("2.0.0").unwrap();
        assert!(super::place(&layout, replacement()).is_err());
        assert_eq!(layout.record("2.0.0").unwrap(), previous);
        assert_eq!(fs::read(&retained).unwrap(), IMAGE);

        // Repair the extension without replacing the open image or rewriting its receipt.
        let _reader = reader_without_delete_sharing(&retained);
        let bridge = layout.version_dir("2.0.0").join(EXTENSION);
        write_atomic(&bridge, b"damaged").unwrap();
        let placed = super::place(&layout, stage(&layout, "repair", IMAGE)).unwrap();
        assert_eq!(placed, previous);
        assert_eq!(layout.record("2.0.0").unwrap(), previous);
        assert_eq!(fs::read(bridge).unwrap(), b"extension 2.0.0");
        assert_eq!(current(&layout).unwrap().as_deref(), Some("1.0.0"));
        activate("2.0.0");
        assert_eq!(fs::read(layout.runtime()).unwrap(), IMAGE);
        activate("1.0.0");
        assert_eq!(fs::read(layout.runtime()).unwrap(), b"binary 1.0.0");
    }

    #[test]
    fn activation_and_rollback_keep_the_facade_and_repair_the_selected_extension() {
        let dir = scratch("windows-activation");
        let layout = layout_with(&dir, &["1.0.0", "2.0.0"]);
        switch(&layout, "1.0.0").unwrap();
        let facade = fs::read(&layout.command).unwrap();
        let bridge_in_use = reader_without_delete_sharing(&layout.extension);
        assert!(switch(&layout, "2.0.0").is_err());
        assert_eq!(current(&layout).unwrap().as_deref(), Some("1.0.0"));
        assert_eq!(fs::read(&layout.extension).unwrap(), b"extension 1.0.0");
        drop(bridge_in_use);
        switch(&layout, "2.0.0").unwrap();
        assert_eq!(current(&layout).unwrap().as_deref(), Some("2.0.0"));
        assert_eq!(fs::read(layout.runtime()).unwrap(), IMAGE);
        assert_eq!(fs::read(&layout.extension).unwrap(), b"extension 2.0.0");
        assert_eq!(fs::read(&layout.command).unwrap(), facade);

        // The durable pointer is newer than the extension when the process dies between writes.
        write_atomic(&layout.current(), b"1.0.0").unwrap();
        assert!(sync_runtime(&layout).unwrap());
        assert_eq!(fs::read(&layout.extension).unwrap(), b"extension 1.0.0");
        assert_eq!(fs::read(layout.runtime()).unwrap(), b"binary 1.0.0");
        assert_eq!(fs::read(&layout.command).unwrap(), facade);
    }
}
