//! Keep the group leader unreaped through escalation, even when its owner is cancelled.

use std::io;
use std::process::ExitStatus;
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{self, Pid, Signal, WaitId, WaitIdOptions, waitid};
use tokio::process::{Child as Process, Command};

use super::{CommandError, Spawned};

// Only the two daemon entry points install this queue. A foreground CLI keeps its terminal group.
type Pending = (Instant, Option<Pid>, Process);
static CLEANUP: Mutex<Option<mpsc::Sender<Pending>>> = Mutex::new(None);
const POLL: Duration = Duration::from_millis(25);

// Keep the leader waitable: its PID pins the group until the last signal.
fn exited(pid: Pid) -> bool {
    let opts = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    matches!(waitid(WaitId::Pid(pid), opts), Ok(Some(_)))
}

fn signal_group(pid: Pid, signal: Signal) -> rustix::io::Result<()> {
    match process::kill_process_group(pid, signal) {
        // XNU skips zombies; an unsignallable descendant under another UID can also survive.
        Err(rustix::io::Errno::PERM) if cfg!(target_os = "macos") && exited(pid) => Ok(()),
        result => result,
    }
}

fn due(pid: Pid, deadline: &mut Instant) -> bool {
    if exited(pid) {
        *deadline = (*deadline).min(Instant::now() + Duration::from_secs(1));
    }
    Instant::now() >= *deadline
}

fn cleanup() -> MutexGuard<'static, Option<mpsc::Sender<Pending>>> {
    CLEANUP.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct Groups(Option<thread::JoinHandle<()>>);

pub(crate) fn daemon_groups() -> Groups {
    let (tx, rx) = mpsc::channel::<Pending>();
    let worker = thread::spawn(move || {
        while let Ok(first) = rx.recv() {
            let mut pending = vec![first];
            while !pending.is_empty() {
                pending.extend(rx.try_iter());
                // Escalate all due groups before polling any leader for reap.
                let until = Instant::now() + super::KILL_GRACE;
                for (deadline, group, _) in &mut pending {
                    if let Some(pid) = *group
                        && due(pid, deadline)
                    {
                        cleanup_signal(signal_group(pid, Signal::KILL));
                        *group = None;
                        *deadline = until;
                    }
                }
                pending.retain_mut(|(deadline, group, leader)| {
                    group.is_some()
                        || (matches!(leader.try_wait(), Ok(None)) && Instant::now() < *deadline)
                });
                if !pending.is_empty() {
                    thread::sleep(POLL);
                }
            }
        }
    });
    *cleanup() = Some(tx);
    Groups(Some(worker))
}

impl Drop for Groups {
    fn drop(&mut self) {
        cleanup().take();
        if self.0.take().is_some_and(|worker| worker.join().is_err()) {
            crate::log::warn("child cleanup thread failed", &[]);
        }
    }
}

pub(super) fn spawn_child(mut cmd: Command, program: &str) -> Result<Spawned, CommandError> {
    let grouped = cleanup().is_some();
    if grouped {
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|source| CommandError::Spawn {
        program: program.to_string(),
        source,
    })?;
    Ok(Spawned {
        stdin: child.stdin.take(),
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
        child: Child {
            process: Some(child),
            grouped,
            deadline: None,
        },
    })
}

pub(super) fn cleanup_signal(result: rustix::io::Result<()>) {
    if let Err(e) = result
        && e != rustix::io::Errno::SRCH
    {
        crate::log::warn("child signal failed", &[("error", &e)]);
    }
}

pub(super) struct Child {
    process: Option<Process>,
    grouped: bool,
    deadline: Option<Instant>,
}

impl Child {
    pub(super) fn id(&self) -> Option<u32> {
        self.process.as_ref()?.id()
    }

    fn pid(&self) -> Option<Pid> {
        Pid::from_raw(i32::try_from(self.id()?).ok()?)
    }

    pub(super) fn signal(&mut self, signal: Signal, grace: Duration) -> rustix::io::Result<()> {
        let pid = self.pid().ok_or(rustix::io::Errno::SRCH)?;
        if !self.grouped {
            return process::kill_process(pid, signal);
        }
        signal_group(pid, signal)?;
        if signal == Signal::TERM {
            self.deadline.get_or_insert_with(|| Instant::now() + grace);
        } else {
            self.deadline = None;
        }
        Ok(())
    }

    pub(super) async fn wait(&mut self) -> io::Result<ExitStatus> {
        // A shell may exit on TERM while its children ignore it.
        if let Some(group) = self.pid()
            && let Some(deadline) = &mut self.deadline
        {
            while !due(group, deadline) {
                let next = (*deadline).min(Instant::now() + POLL);
                tokio::time::sleep_until(next.into()).await;
            }
            cleanup_signal(self.signal(Signal::KILL, Duration::ZERO));
        }
        let leader = self.process.as_mut().ok_or(io::ErrorKind::NotFound)?;
        leader.wait().await
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if !self.grouped {
            return;
        }
        let Some(group) = self.pid() else { return };
        if self.deadline.is_none() {
            cleanup_signal(self.signal(Signal::TERM, super::KILL_GRACE));
        }
        if let Some(deadline) = self.deadline
            && let Some(tx) = cleanup().as_ref()
            && let Some(leader) = self.process.take()
        {
            if let Err(pending) = tx.send((deadline, Some(group), leader)) {
                cleanup_signal(signal_group(group, Signal::KILL));
                drop(pending);
            }
            return;
        }
        cleanup_signal(signal_group(group, Signal::KILL));
    }
}
