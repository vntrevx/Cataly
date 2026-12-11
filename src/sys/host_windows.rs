//! Native Windows pressure metrics. Unix run-queue load averages and anonymous resident bytes
//! have no counterpart in these APIs; a CPU busy percentage or private commit is not either.

use std::path::Path;

use winsafe::{GetDiskFreeSpaceEx, GlobalMemoryStatusEx, HPROCESS};

use super::{Disk, HostError, Load, Memory};

pub(crate) async fn memory() -> Result<Memory, HostError> {
    let status = GlobalMemoryStatusEx()
        .map_err(|e| HostError::Read(format!("GlobalMemoryStatusEx: {e}")))?;
    Ok(Memory {
        total: status.ullTotalPhys,
        available: status.ullAvailPhys,
        ..Memory::default()
    })
}

pub(crate) async fn load() -> Result<Load, HostError> {
    Err(HostError::Read(
        "Windows does not expose Unix load averages".into(),
    ))
}

/// Physical working-set bytes, not committed private bytes.
pub(crate) async fn self_rss() -> Result<u64, HostError> {
    let counters = HPROCESS::GetCurrentProcess()
        .GetProcessMemoryInfo()
        .map_err(|e| HostError::Read(format!("GetProcessMemoryInfo: {e}")))?;
    u64::try_from(counters.WorkingSetSize).map_err(|_| HostError::Parse("working set size"))
}

pub(crate) fn self_anon() -> Option<u64> {
    None
}

/// Available and total space on the volume of an existing directory or file, at caller quotas.
pub(crate) fn disk(path: &Path) -> Result<Disk, HostError> {
    let path = std::fs::canonicalize(path)
        .map_err(|e| HostError::Read(format!("{}: {e}", path.display())))?;
    let info = std::fs::metadata(&path)
        .map_err(|e| HostError::Read(format!("{}: {e}", path.display())))?;
    let dir = if info.is_dir() {
        path.as_path()
    } else {
        path.parent()
            .ok_or_else(|| HostError::Read("disk path has no parent".into()))?
    };
    let dir = dir
        .to_str()
        .ok_or_else(|| HostError::Read("disk path is not valid Unicode".into()))?;
    let mut total = 0;
    let mut available = 0;
    GetDiskFreeSpaceEx(Some(dir), Some(&mut available), Some(&mut total), None)
        .map_err(|e| HostError::Read(format!("GetDiskFreeSpaceEx({dir}): {e}")))?;
    Ok(Disk { total, available })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reports_native_physical_memory_working_set_and_disk_space() {
        let memory = memory().await.unwrap();
        assert!(memory.total > 0 && memory.available <= memory.total);
        assert!(self_rss().await.unwrap() > 0);
        assert!(load().await.is_err());
        assert_eq!(self_anon(), None);
        let dir = crate::sys::fs::tests::scratch("windows-host");
        let file = dir.join("space");
        std::fs::write(&file, "test").unwrap();
        let on_dir = disk(&dir).unwrap();
        let on_file = disk(&file).unwrap();
        assert_eq!(on_dir.total, on_file.total);
        assert!(on_file.total > 0 && on_file.available <= on_file.total);
        assert!(disk(&dir.join("missing")).is_err());
    }
}
