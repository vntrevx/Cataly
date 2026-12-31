//! The bridge's place in OMP (DESIGN 10.6, 11.2, 12.2 C19): the extension source is compiled into
//! this binary; a release ships it as its own asset (`cataly extension` writes it), the installer
//! puts it next to the binary in the version folder, and OMP's global extension folder links it
//! through the program folder's `current` link. OMP discovers the bridge there, independently of
//! the managed Superkit package passed explicitly to hosted launches. Health fails, and session
//! starts are refused, when the link is missing or does not hold this binary's bridge.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// The bridge source as written in the repository.
const SOURCE: &str = include_str!("../../extension/cataly.ts");
const WORKER_MEMORY: &str = include_str!("../../extension/worker-memory.ts");
const WORKER_MEMORY_FILE: &str = "cataly-worker-memory-v1.ts";
/// The link's file name in OMP's extension folder.
pub(crate) const LINK_NAME: &str = "cataly.ts";

fn unpack(data: &[u8], capacity: usize) -> String {
    let mut source = String::with_capacity(capacity);
    let mut decoder = flate2::bufread::DeflateDecoder::new(data);
    assert!(decoder.read_to_string(&mut source).is_ok());
    source
}

/// The extension file this binary installs: the source with the product version filled in.
pub(crate) fn file() -> &'static str {
    static FILE: LazyLock<String> = LazyLock::new(|| {
        unpack(
            include_bytes!(concat!(env!("OUT_DIR"), "/cataly.ts.deflate")),
            SOURCE.len() + env!("CARGO_PKG_VERSION").len(),
        )
    });
    &FILE
}

/// Kept out of OMP's auto-discovery path and outside the standalone bridge. The bridge loads
/// this file only after the authenticated hub enrolls the live session.
pub(crate) fn worker_memory_module(root: &Path) -> PathBuf {
    root.join(WORKER_MEMORY_FILE)
}

pub(crate) fn prepare_worker_memory_module(
    root: &Path,
) -> Result<PathBuf, crate::sys::fs::FsError> {
    static MODULE: LazyLock<String> = LazyLock::new(|| {
        unpack(
            include_bytes!(concat!(env!("OUT_DIR"), "/worker-memory.ts.deflate")),
            WORKER_MEMORY.len(),
        )
    });
    let path = worker_memory_module(root);
    if crate::sys::fs::read_private(&path, 64 * 1024)?.as_deref() != Some(MODULE.as_bytes()) {
        crate::sys::fs::write_atomic(&path, MODULE.as_bytes())?;
    }
    Ok(path)
}

/// OMP's agent directory, resolved as OMP resolves it: `PI_CODING_AGENT_DIR` when set, else
/// `agent` in its profile folder, which is `PI_CONFIG_DIR` below the home directory when set and
/// `~/.omp` otherwise. An empty variable counts as unset.
fn agent_dir() -> Option<PathBuf> {
    agent_dir_with(|key| std::env::var_os(key).filter(|value| !value.is_empty()))
}

fn agent_dir_with(lookup: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(dir) = lookup("PI_CODING_AGENT_DIR") {
        return Some(PathBuf::from(dir));
    }
    #[cfg(unix)]
    let home = PathBuf::from(lookup("HOME")?);
    #[cfg(windows)]
    let home = PathBuf::from(lookup("USERPROFILE").or_else(|| lookup("HOME"))?);
    let profile = lookup("PI_CONFIG_DIR").map_or_else(|| PathBuf::from(".omp"), PathBuf::from);
    // OMP takes the profile folder below the home directory even when it starts with a slash.
    let below_home = profile.strip_prefix("/").unwrap_or(&profile);
    Some(home.join(below_home).join("agent"))
}

/// Where the extension link lives.
pub(crate) fn link() -> Result<PathBuf, String> {
    let agent = agent_dir().ok_or("neither PI_CODING_AGENT_DIR nor the home directory is set")?;
    Ok(agent.join("extensions").join(LINK_NAME))
}

/// Creates a missing Windows extension directory with the token user's ownership, even when
/// Windows would default new objects to the elevated Administrators group. Existing OMP folders
/// keep their ACL; the native file publisher still checks their ownership and rejects redirects.
#[cfg(windows)]
pub(crate) fn prepare_windows_parent(link: &Path) -> Result<&Path, String> {
    use std::io::ErrorKind;

    let dir = link.parent().ok_or("the extension has no folder")?;
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() && !meta.is_symlink() => {}
        Ok(_) => return Err(format!("{} is not an extension directory", dir.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            crate::sys::fs::ensure_private_dir(dir).map_err(|e| e.to_string())?;
        }
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    Ok(dir)
}

/// `Ok` when the link exists and its target holds exactly this binary's bridge.
pub(crate) fn check() -> Result<(), String> {
    check_at(&link()?)
}

/// Why `found`, read at `link`, is not this binary's bridge. An update or rollback leaves another
/// release's bridge under a hub that has not restarted since, so a differing `VERSION` line is
/// quoted beside this binary's version. Any file can carry that line: it does not identify `found`.
fn mismatch(link: &Path, found: &[u8]) -> String {
    let own = env!("CARGO_PKG_VERSION");
    let text = String::from_utf8_lossy(found);
    let other = text
        .lines()
        .find_map(|line| line.strip_prefix("const VERSION = \"")?.split_once('"'))
        .map(|(version, _)| version)
        .filter(|version| {
            *version != own && crate::sys::release::Version::parse(version).is_some()
        });
    let link = link.display();
    match other {
        Some(other) => format!(
            "the bridge at {link} is not this version's (the file declares VERSION {other}, this \
             binary is {own}); if Cataly was just updated or rolled back, restart the hub; \
             otherwise see `cataly status --install`"
        ),
        None => {
            format!("the bridge at {link} is not this version's; see `cataly status --install`")
        }
    }
}

/// A running Windows hub can outlive a removed bridge. Only the installed runtime may
/// restore its missing copy, using the same lock and release receipt as hub startup.
/// Health checks stay read-only; an existing foreign or modified file is never replaced.
pub(crate) fn check_for_start() -> Result<(), String> {
    let link = link()?;
    #[cfg(windows)]
    if std::fs::symlink_metadata(&link).is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
        && crate::sys::install::runtime_behind()?.is_some()
    {
        return Err("Cataly was updated. Restart the hub before starting chat.".into());
    }
    check_at(&link)
}

#[cfg(unix)]
fn check_at(link: &Path) -> Result<(), String> {
    let hint = "see `cataly status --install`";
    let meta = std::fs::symlink_metadata(link)
        .map_err(|_| format!("the bridge link {} is missing; {hint}", link.display()))?;
    if !meta.file_type().is_symlink() {
        return Err(format!("{} is not the bridge link; {hint}", link.display()));
    }
    let expected = file().as_bytes();
    let mut text = Vec::with_capacity(expected.len() + 1);
    // One byte beyond the expected end also detects trailing data without reading a large file.
    std::fs::File::open(link)
        .and_then(|file| file.take(expected.len() as u64 + 1).read_to_end(&mut text))
        .map_err(|e| format!("the bridge link {} is broken ({e}); {hint}", link.display()))?;
    if text != expected {
        return Err(mismatch(link, &text));
    }
    Ok(())
}

#[cfg(windows)]
fn check_at(link: &Path) -> Result<(), String> {
    use crate::sys::fs::{FsError, read_private};
    use crate::sys::release::EXTENSION_MAX;

    // Another version's bridge can be longer; it is read whole to name that version.
    match read_private(link, EXTENSION_MAX) {
        Ok(Some(found)) if found == file().as_bytes() => Ok(()),
        Ok(Some(found)) => Err(mismatch(link, &found)),
        Err(FsError::TooLarge { .. }) => Err(mismatch(link, &[])),
        Ok(None) => Err(format!(
            "the bridge at {} is missing; see `cataly status --install`",
            link.display()
        )),
        Err(e) => Err(format!(
            "the bridge at {} is not readable ({e}); see `cataly status --install`",
            link.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fs::tests::scratch;

    #[cfg(windows)]
    #[test]
    fn preparing_the_extension_creates_a_private_parent_without_changing_existing_acl() {
        use crate::sys::fs::{FsError, check_private_dir, tests::grant_world_read};

        let root = scratch("windows-extension-parent");
        let extension = root.join("agent").join("extensions").join(LINK_NAME);
        let dir = prepare_windows_parent(&extension).unwrap();
        check_private_dir(dir).unwrap();
        grant_world_read(dir);
        assert_eq!(prepare_windows_parent(&extension).unwrap(), dir);
        assert!(matches!(
            check_private_dir(dir),
            Err(FsError::NotPrivate { .. })
        ));
    }

    fn code_lines(source: &str) -> usize {
        source
            .lines()
            .map(str::trim_start)
            .filter(|line| {
                !line.is_empty()
                    && !["//", "/*", "*", "*/"]
                        .iter()
                        .any(|prefix| line.starts_with(prefix))
            })
            .count()
    }

    #[test]
    fn bridge_size_counts_code_but_not_blank_or_comment_lines() {
        let source = "\n \t\n // citation\n /* explanation\n * detail\n */\n\
                      const first = 1; // counted\nconst second = \"/* code */\";\n";
        assert_eq!(code_lines(source), 2);
    }

    #[test]
    fn the_agent_directory_follows_omps_own_rules() {
        let at = |set: &[(&str, &str)]| {
            agent_dir_with(|key| {
                set.iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| value.into())
            })
        };
        let home = ("HOME", "/h");
        assert_eq!(at(&[home]), Some("/h/.omp/agent".into()));
        assert_eq!(
            at(&[home, ("PI_CONFIG_DIR", ".omp19")]),
            Some("/h/.omp19/agent".into())
        );
        assert_eq!(
            at(&[home, ("PI_CONFIG_DIR", "/abs/profile")]),
            Some("/h/abs/profile/agent".into())
        );
        assert_eq!(
            at(&[
                home,
                ("PI_CONFIG_DIR", ".omp19"),
                ("PI_CODING_AGENT_DIR", "/a")
            ]),
            Some("/a".into())
        );
        assert_eq!(at(&[("PI_CONFIG_DIR", ".omp19")]), None);
    }

    #[test]
    #[cfg(unix)]
    fn check_sees_missing_foreign_and_stale_links() {
        let dir = scratch("bridge-link");
        let link = dir.join("agent/extensions/cataly.ts");
        let target = dir.join("cataly.ts");
        assert!(check_at(&link).unwrap_err().contains("missing"));
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(check_at(&link).unwrap_err().contains("broken"));
        std::fs::write(&target, file()).unwrap();
        check_at(&link).unwrap();
        std::fs::write(&target, SOURCE).unwrap();
        assert!(check_at(&link).unwrap_err().contains("not this version"));

        let expected = file().as_bytes();
        let mut changed = expected.to_vec();
        changed[0] = b'X';
        std::fs::write(&target, &changed).unwrap();
        assert!(check_at(&link).unwrap_err().contains("not this version"));
        std::fs::write(&target, &expected[..expected.len() - 1]).unwrap();
        assert!(check_at(&link).unwrap_err().contains("not this version"));
        let mut trailing = expected.to_vec();
        trailing.push(b'\n');
        std::fs::write(&target, &trailing).unwrap();
        assert!(check_at(&link).unwrap_err().contains("not this version"));
        trailing.resize(expected.len() * 4, b' ');
        std::fs::write(&target, &trailing).unwrap();
        assert!(check_at(&link).unwrap_err().contains("not this version"));
        std::fs::write(&target, expected).unwrap();
        check_at(&link).unwrap();

        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, expected).unwrap();
        assert!(check_at(&link).unwrap_err().contains("not the bridge link"));
    }

    #[test]
    fn another_declared_version_is_quoted_with_a_conditional_restart() {
        let link = Path::new("cataly.ts");
        let own = env!("CARGO_PKG_VERSION");
        let declared = format!("file declares VERSION 0.0.1, this binary is {own}");
        let release = SOURCE.replacen("0.0.0-source", "0.0.1", 1);
        let foreign = "foreign\nconst VERSION = \"0.0.1\";\n";
        for found in [release.as_str(), foreign] {
            let said = mismatch(link, found.as_bytes());
            for part in [
                declared.as_str(),
                "if Cataly was just updated or rolled back, restart the hub",
                "otherwise see `cataly status --install`",
            ] {
                assert!(said.contains(part), "{said}");
            }
        }
        for same_or_unknown in [file().as_bytes(), b"const VERSION = \"x\";", b"foreign"] {
            let said = mismatch(link, same_or_unknown);
            assert!(said.contains("not this version's; see"), "{said}");
        }
    }

    #[test]
    fn a_stale_worker_module_is_replaced_by_the_exact_shipped_file() {
        let root = scratch("worker-extension");
        crate::sys::fs::write_atomic(&worker_memory_module(&root), b"old").unwrap();
        let installed = prepare_worker_memory_module(&root).unwrap();
        assert_eq!(std::fs::read(installed).unwrap(), WORKER_MEMORY.as_bytes());
    }

    #[test]
    fn shipped_bridge_keeps_its_source_budget_and_release_version() {
        assert!(code_lines(SOURCE) <= 600);
        let version = format!("const VERSION = \"{}\";", env!("CARGO_PKG_VERSION"));
        assert!(file().contains(&version));
        assert_eq!(
            file(),
            SOURCE.replacen("const VERSION = \"0.0.0-source\";", &version, 1)
        );
    }

    #[test]
    #[cfg(windows)]
    fn check_requires_a_private_native_file_from_this_version() {
        let dir = scratch("bridge-file");
        let link = dir.join("cataly.ts");
        assert!(check_at(&link).unwrap_err().contains("missing"));
        crate::sys::fs::write_atomic(&link, SOURCE.as_bytes()).unwrap();
        assert!(check_at(&link).unwrap_err().contains("not this version"));
        crate::sys::fs::write_atomic(&link, file().as_bytes()).unwrap();
        check_at(&link).unwrap();
    }
}
