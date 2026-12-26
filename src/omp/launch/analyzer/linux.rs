//! Limit only the default server, never the OMP process that hosts it.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::sys::fs::{FsError, write_executable};
use crate::sys::host;

const MAX_KIB: u64 = 4 * 1024 * 1024;

fn budget_kib(total: u64, cgroup: Option<u64>) -> u64 {
    (total.min(cgroup.unwrap_or(total)) / 4 / 1024).min(MAX_KIB)
}

pub(super) fn command(dir: &Path, path: Option<&OsStr>) -> Result<Option<PathBuf>, FsError> {
    if crate::omp::resolve_with_path("rust-analyzer", path).is_none() {
        return Ok(None);
    }
    let mut file = std::path::absolute(dir).map_err(|source| FsError::Io {
        path: dir.to_owned(),
        source,
    })?;
    file.push("rust-analyzer");
    let kib = host::memory_now().map_or(MAX_KIB, |m| budget_kib(m.total, m.cgroup_limit));
    write_executable(&file, launcher(kib).as_bytes())?;
    Ok(Some(file))
}

// Keep PATH lookup (including rustup) local to the workspace. Refuse to exec ourselves if
// the private plugin directory ends up on PATH. Only the numeric budget enters shell code.
fn launcher(kib: u64) -> String {
    format!(
        r#"#!/bin/sh
set -e
[ "$0" -ef "$(command -v rust-analyzer)" ] && exit 126
limit=$(ulimit -d)
if [ "$limit" = unlimited ] || [ "$limit" -gt {kib} ]; then
    limit={kib}
fi
ulimit -d "$limit"
exec rust-analyzer "$@"
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fs::tests::scratch;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;

    #[test]
    fn budget_is_a_quarter_of_the_smaller_ceiling_in_kib() {
        const GIB: u64 = 1 << 30;
        assert_eq!(budget_kib(64 * GIB, None), 4 << 20);
        assert_eq!(budget_kib(8 * GIB, Some(12 * GIB)), 2 << 20);
        assert_eq!(budget_kib(32 * GIB, Some(GIB / 2)), 128 << 10);
        assert_eq!(budget_kib(GIB, Some(8191)), 1);
    }

    #[test]
    fn only_publish_for_an_installed_server() {
        let bin = scratch("analyzer-bin");
        let dir = scratch("analyzer-plugin");
        let path = Some(bin.as_os_str());
        assert_eq!(command(&dir, path).unwrap(), None);
        symlink("/bin/sh", bin.join("rust-analyzer")).unwrap();
        let file = command(&dir, path).unwrap().unwrap();
        assert!(file.is_absolute());
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn child_caps_data_without_raising_inherited_limits() {
        let bin = scratch("analyzer-probe");
        symlink("/bin/sh", bin.join("rust-analyzer")).unwrap();
        let script = launcher(32_768);
        for (soft, hard, expected) in [
            (65_536, 65_536, 32_768),
            (16_384, 65_536, 16_384),
            (8192, 8192, 8192),
        ] {
            let child = format!("ulimit -Sd {soft} && ulimit -Hd {hard} || exit 1\n{script}");
            let output = Command::new("/bin/sh")
                .env("PATH", bin.as_os_str())
                .args(["-c", &child, "launcher", "-c", "ulimit -Sd; ulimit -Hd"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                output.stdout,
                format!("{expected}\n{expected}\n").as_bytes()
            );
        }
    }
}
