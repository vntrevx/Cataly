//! Discovery can reuse a pinned download. Removal additionally requires our private receipt
//! for this exact file, not just another copy of the same public release.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};

use crate::cli::windows_download;
use crate::sys::fs as private;

pub(super) const FOLDER: &str = "omp-19.6.0";
const RECEIPT: &str = "cataly-omp";

pub(super) fn available(exe: &Path) -> bool {
    let absent =
        |path: &Path| fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound);
    exe.parent().is_some_and(|dir| {
        absent(dir)
            || (private::check_private_dir(dir).is_ok()
                && absent(exe)
                && absent(&exe.with_file_name(RECEIPT)))
    })
}

// Only this release and its `<millis>-<sequence>` repairs. Never interpret a receipt as a path.
fn repair(name: &str) -> bool {
    let Some((time, seq)) = name
        .strip_prefix(FOLDER)
        .and_then(|tail| tail.strip_prefix('-'))
        .and_then(|tail| tail.split_once('-'))
    else {
        return false;
    };
    [time, seq]
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
}

pub(super) fn copies(tools: &Path) -> io::Result<Vec<PathBuf>> {
    let primary = tools.join(FOLDER);
    let _pins = match private::windows_transcript_path(&primary) {
        Ok(pins) => pins,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    private::check_private_dir(tools).map_err(io::Error::other)?;
    let mut copies = Vec::new();
    for (index, entry) in fs::read_dir(tools)?.enumerate() {
        if index >= 1024 {
            return Err(io::Error::other("Too many entries in CatalyTools."));
        }
        let entry = entry?;
        let name = entry.file_name();
        if name != FOLDER && !name.to_str().is_some_and(repair) {
            continue;
        }
        let exe = entry.path().join("omp.exe");
        if private::windows_no_reparse(&exe).is_ok() {
            if name == FOLDER {
                copies.insert(0, exe);
            } else {
                copies.push(exe);
            }
        }
    }
    Ok(copies)
}

fn receipt(exe: &Path, file: &File, digest: &str) -> io::Result<String> {
    let directory = exe
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("Invalid OMP directory."))?;
    let info = winapi_util::file::information(file)?;
    Ok(format!(
        "Cataly OMP v1\n{directory}\n{digest}\n{}:{}\n",
        info.volume_serial_number(),
        info.file_index()
    ))
}

fn pin(path: &Path) -> io::Result<File> {
    let file = private::open_workspace_file(path)?;
    private::check_private_handle(&file)?;
    Ok(file)
}

pub(super) fn record(exe: &Path, digest: &str) -> Result<(), String> {
    // Windows may spell a profile component using its 8.3 name. Expand only the
    // checked private directory; never canonicalize through a link at the leaf.
    let dir = exe.parent().ok_or("Invalid OMP directory.")?;
    let dir = private::canonical_private_directory(dir).map_err(|err| err.to_string())?;
    let file = pin(&dir.join("omp.exe")).map_err(|err| err.to_string())?;
    let text = receipt(exe, &file, digest).map_err(|err| err.to_string())?;
    private::create_atomic(&dir.join(RECEIPT), text.as_bytes())
        .map_err(|err| format!("Cannot record Cataly’s OMP download: {err}"))
}

fn original(exe: &Path, marker: &Path, digest: &str, size: u64) -> Option<(File, File)> {
    // Keep both single-link files pinned against writes and replacement during verification.
    let record = pin(marker).ok()?;
    let file = pin(exe).ok()?;
    let expected = receipt(exe, &file, digest).ok()?;
    let mut actual = String::new();
    (&record).take(256).read_to_string(&mut actual).ok()?;
    (actual == expected && windows_download::matches_pin(exe, digest, size))
        .then_some((file, record))
}

fn remove_empty(path: &Path) -> io::Result<()> {
    match fs::remove_dir(path) {
        Err(err) if err.kind() == ErrorKind::DirectoryNotEmpty => Ok(()),
        result => result,
    }
}

pub(super) fn remove(tools: &Path, digest: &str, size: u64) -> io::Result<()> {
    let Ok(tools) = private::canonical_private_directory(tools) else {
        return Ok(());
    };
    let (_path, _parents) = private::windows_transcript_path(&tools)?;
    let root = private::pin_workspace_dir(&tools, false)?;
    let mut removed = false;
    for exe in copies(&tools)? {
        let Some(dir) = exe.parent() else { continue };
        let Ok(pin) = private::pin_workspace_dir(dir, false) else {
            continue;
        };
        let marker = dir.join(RECEIPT);
        let Some((file, record)) = original(&exe, &marker, digest, size) else {
            continue;
        };
        // Release each no-delete handle only at its own unlink. If the image is in use,
        // leave the receipt for a retry. No directory is ever removed recursively.
        drop(file);
        fs::remove_file(&exe)?;
        drop(record);
        fs::remove_file(marker)?;
        drop(pin);
        remove_empty(dir)?;
        removed = true;
    }
    drop(root);
    if removed {
        remove_empty(&tools)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{fs::tests::scratch, release::sha256};

    const BODY: &[u8] = b"pinned";

    fn install(tools: &Path, name: &str) -> PathBuf {
        let dir = tools.join(name);
        private::ensure_private_dir(&dir).unwrap();
        let exe = dir.join("omp.exe");
        private::create_atomic(&exe, BODY).unwrap();
        record(&exe, &sha256(BODY)).unwrap();
        exe
    }

    #[test]
    fn primary_and_repairs_are_rediscovered_and_only_empty_folders_are_retired() {
        let root = scratch("omp-repairs");
        let tools = root.join("CatalyTools");
        let repair = install(&tools, "omp-19.6.0-123-0");
        let primary = install(&tools, FOLDER);
        assert_eq!(copies(&tools).unwrap(), [primary, repair]);
        remove(&tools, &sha256(BODY), BODY.len() as u64).unwrap();
        assert!(!tools.exists());
    }

    #[test]
    fn purge_leaves_shared_unrecorded_changed_replaced_and_other_files_alone() {
        let root = scratch("omp-ownership");
        let tools = root.join("CatalyTools");
        let shared = install(&root, "omp");
        let unrelated = install(&tools, "omp-19.6.0-backup");
        let unclaimed = install(&tools, FOLDER);
        fs::remove_file(unclaimed.with_file_name(RECEIPT)).unwrap();
        let changed = install(&tools, "omp-19.6.0-1-0");
        fs::write(&changed, b"edited").unwrap();
        let replaced = install(&tools, "omp-19.6.0-1-1");
        private::write_atomic(&replaced, BODY).unwrap();
        let linked = install(&tools, "omp-19.6.0-1-2");
        fs::hard_link(&linked, root.join("alias")).unwrap();
        let owned = install(&tools, "omp-19.6.0-1-3");
        let other = owned.with_file_name("notes");
        fs::write(&other, b"keep").unwrap();
        remove(&tools, &sha256(BODY), BODY.len() as u64).unwrap();
        for exe in [shared, unrelated, unclaimed, replaced, linked] {
            assert_eq!(fs::read(exe).unwrap(), BODY);
        }
        assert_eq!(fs::read(changed).unwrap(), b"edited");
        assert_eq!(fs::read(other).unwrap(), b"keep");
        assert!(!owned.exists());
        assert!(!owned.with_file_name(RECEIPT).exists());
    }

    #[test]
    fn copied_or_nonprivate_receipts_cannot_claim_a_download() {
        let root = scratch("omp-receipts");
        let tools = root.join("CatalyTools");
        let first = install(&tools, FOLDER);
        let second = install(&tools, "omp-19.6.0-1-0");
        let marker = first.with_file_name(RECEIPT);
        fs::copy(&marker, second.with_file_name(RECEIPT)).unwrap();
        private::tests::grant_world_read(&marker);
        remove(&tools, &sha256(BODY), BODY.len() as u64).unwrap();
        assert_eq!(fs::read(first).unwrap(), BODY);
        assert_eq!(fs::read(second).unwrap(), BODY);
    }

    #[test]
    fn a_redirected_tools_folder_does_not_confer_ownership() {
        let root = scratch("omp-redirect");
        let exe = install(&root.join("external"), FOLDER);
        let status = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J", "CatalyTools", "external"])
            .current_dir(&*root)
            .status()
            .unwrap();
        assert!(status.success());
        remove(&root.join("CatalyTools"), &sha256(BODY), BODY.len() as u64).unwrap();
        assert_eq!(fs::read(exe).unwrap(), BODY);
    }
}
