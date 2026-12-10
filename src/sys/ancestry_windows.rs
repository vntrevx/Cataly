//! Windows process evidence. A parent PID in Toolhelp is the numerical PID at child creation;
//! a live process currently using that PID is not necessarily the parent.

use std::collections::HashMap;
use std::time::Duration;

use winsafe::{HPROCESS, HPROCESSLIST, co, guard::CloseHandleGuard};

use super::{Chain, ChainEnd, MAX_DEPTH};

const BIRTH_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PROCESSES: usize = 65_536;

type Process = CloseHandleGuard<HPROCESS>;

fn open(pid: u32) -> Result<Option<Process>, String> {
    if pid == 0 {
        return Err("zero is not a process identity".into());
    }
    match HPROCESS::OpenProcess(
        co::PROCESS::QUERY_LIMITED_INFORMATION | co::PROCESS::SYNCHRONIZE,
        false,
        pid,
    ) {
        Ok(process) => Ok(Some(process)),
        Err(co::ERROR::INVALID_PARAMETER) => Ok(None),
        Err(e) => Err(format!("OpenProcess({pid}): {e}")),
    }
}

fn live(process: &Process) -> Result<bool, String> {
    match process.WaitForSingleObject(Some(0)) {
        Ok(co::WAIT::TIMEOUT) => Ok(true),
        Ok(co::WAIT::OBJECT_0) => Ok(false),
        result => Err(format!("unexpected process wait result: {result:?}")),
    }
}

fn created(process: &Process) -> Result<u64, String> {
    let (time, _, _, _) = process
        .GetProcessTimes()
        .map_err(|e| format!("GetProcessTimes: {e}"))?;
    let time = u64::from(time);
    if time == 0 {
        return Err("zero process creation time".into());
    }
    Ok(time)
}

fn instance(creation: u64) -> String {
    format!("windows:{creation:016x}")
}

/// The live PID's native creation time (Windows FILETIME, in 100 ns units).
/// `None` proves it was absent or signalled at observation; any other failure leaves it unknown.
pub(crate) async fn birth(pid: u32) -> Result<Option<String>, String> {
    let inspect = move || {
        let Some(process) = open(pid)? else {
            return Ok(None);
        };
        let creation = created(&process)?;
        Ok(live(&process)?.then(|| instance(creation)))
    };
    tokio::time::timeout(BIRTH_TIMEOUT, tokio::task::spawn_blocking(inspect))
        .await
        .map_err(|_| "process identity query timed out".to_string())?
        .map_err(|e| format!("process identity task: {e}"))?
}

fn parent_pids() -> Option<HashMap<u32, u32>> {
    let mut snapshot =
        HPROCESSLIST::CreateToolhelp32Snapshot(co::TH32CS::SNAPPROCESS, None).ok()?;
    let mut parents = HashMap::new();
    for (n, entry) in snapshot.iter_processes().enumerate() {
        if n == MAX_PROCESSES {
            return None;
        }
        let entry = entry.ok()?;
        parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
    }
    Some(parents)
}

pub(super) fn snapshot(pid: u32) -> Chain {
    // Hold the handle while reading the process table, then check that the process remained
    // alive across the snapshot. An exited peer is not replaced by another process of that PID.
    let Some(peer) = open(pid).ok().flatten() else {
        return Chain::default();
    };
    let parents = parent_pids();
    let Ok(mut child_birth) = created(&peer) else {
        return Chain::default();
    };
    if !live(&peer).unwrap_or_default() {
        return Chain::default();
    }
    let mut chain = Chain {
        pids: vec![pid],
        births: HashMap::from([(pid, instance(child_birth))]),
        ..Chain::default()
    };
    let Some(parents) = parents else {
        return chain;
    };
    let mut at = pid;
    // Keep every observed process object alive until observations are done.
    let mut handles = vec![peer];
    while chain.pids.len() < MAX_DEPTH {
        let Some(&parent) = parents.get(&at) else {
            break;
        };
        if parent == 0 {
            chain.complete = true;
            chain.end = ChainEnd::Root;
            break;
        }
        if chain.pids.contains(&parent) {
            break;
        }
        let process = match open(parent) {
            Ok(Some(process)) => process,
            Ok(None) => {
                chain.end = ChainEnd::DeadParent;
                break;
            }
            Err(_) => break,
        };
        let Ok(parent_birth) = created(&process) else {
            break;
        };
        if parent_birth > child_birth {
            chain.end = ChainEnd::ReusedParent;
            break;
        }
        match live(&process) {
            Ok(true) => {}
            Ok(false) => {
                chain.end = ChainEnd::DeadParent;
                break;
            }
            Err(_) => break,
        }
        // A timestamp tie cannot distinguish a reused PID. A live parent relationship must come
        // from the same snapshot as the peer, not a later process or a second snapshot.
        if parent_birth == child_birth || !parents.contains_key(&parent) {
            break;
        }
        chain.pids.push(parent);
        chain.births.insert(parent, instance(parent_birth));
        handles.push(process);
        child_birth = parent_birth;
        at = parent;
    }
    chain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn own_child_has_native_identity_and_verified_parent() {
        // Parent and child need distinguishable creation times even on a coarse system clock.
        tokio::time::sleep(Duration::from_millis(32)).await;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "sys::ancestry::windows::tests::ancestry_child"])
            .env("CATALY_TEST_ANCESTRY_CHILD", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let found = super::super::chain(pid).await;
        let first_birth = birth(pid).await.unwrap().unwrap();
        let second_birth = birth(pid).await.unwrap().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(found.pids.starts_with(&[pid, std::process::id()]));
        assert_eq!(found.birth(pid), Some(first_birth.as_str()));
        assert_eq!(
            found.birth(std::process::id()),
            birth(std::process::id()).await.unwrap().as_deref()
        );
        assert!(first_birth.starts_with("windows:"));
        assert_eq!(first_birth, second_birth);
        assert_ne!(birth(pid).await.unwrap(), Some(first_birth));
    }

    #[test]
    fn ancestry_child() {
        use std::io::Read as _;

        if std::env::var_os("CATALY_TEST_ANCESTRY_CHILD").is_some() {
            // The parent test keeps this private pipe open until it has read the evidence.
            let _ = std::io::stdin().read(&mut [0]);
        }
    }

    #[tokio::test]
    async fn invalid_pid_does_not_establish_complete_ancestry() {
        assert_eq!(super::super::chain(0).await, Chain::default());
        assert!(birth(0).await.is_err());
    }
}
