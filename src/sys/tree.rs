//! Removing a directory tree whose folders may be read-only. Integration tests include this file
//! (`tests/support`), so their sandboxes go the way the program folder and unit scratch dirs do.

use std::fs;
#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Removes a tree whose folders may be read-only (an installed version folder is 0555, which
/// `remove_dir_all` alone cannot empty). An absent path is already removed.
pub(crate) fn make_writable_and_remove(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    fn unlock(path: &Path) {
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.is_dir()
        {
            let _ = fs::set_permissions(path, Permissions::from_mode(0o700));
            if let Ok(dir) = fs::read_dir(path) {
                for e in dir.filter_map(Result::ok) {
                    unlock(&e.path());
                }
            }
        }
    }
    #[cfg(unix)]
    unlock(path);
    // On Windows, std opens children relative to their directory handles without traversing
    // reparse points, and its NTFS disposition ignores read-only attributes. Avoid a path-based
    // permissions walk that could touch a junction's target instead.
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Removes a test's directory once the test is done with it and every process it started has
/// stopped. A failed test's directory stays when `CATALY_TEST_KEEP=1`, and its path is printed. A
/// directory that cannot be removed fails a test that passed, so none is left behind unnoticed.
#[cfg(test)]
pub(crate) fn release(dir: &Path) {
    let failed = std::thread::panicking();
    if failed && std::env::var_os("CATALY_TEST_KEEP").is_some_and(|v| v == "1") {
        eprintln!("CATALY_TEST_KEEP=1: kept {}", dir.display());
        return;
    }
    if let Err(e) = make_writable_and_remove(dir) {
        if failed {
            eprintln!("test directory left behind: {e}");
        } else {
            panic!("test directory left behind: {e}");
        }
    }
}
