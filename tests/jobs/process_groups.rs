use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::time::Duration;

use rustix::process::{Pid, getpgid, getpgrp};
use serde_json::json;

use super::support::{BIN, LeadBridge, TestHub};

fn isolated_hub() -> (TestHub, LeadBridge) {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[lead]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        omp.display(),
        hub.root.display()
    ));
    // Even on an unfixed hub the group's TERM must never reach the test runner.
    hub.child = Some(hub.hub_command(BIN).process_group(0).spawn().unwrap());
    hub.wait_ready();
    let pid = Pid::from_raw(i32::try_from(hub.pid()).unwrap()).unwrap();
    assert_eq!(getpgid(Some(pid)).unwrap(), pid);
    assert_ne!(pid, getpgrp());
    let (bridge, hello) = LeadBridge::connect(&hub);
    assert_eq!(hello["role"], "lead");
    (hub, bridge)
}

// Only the grandchild holds the socket. EOF observes its death even before init reaps it.
fn tree_command(hub: &TestHub, action: &str) -> (UnixListener, serde_json::Value) {
    let socket = hub.root.join("tree.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let script = "import os, socket, signal, sys
if sys.argv[2] == 'detach': os.setsid()
signal.signal(signal.SIGTERM, signal.SIG_IGN)
parent = os.getppid()
s = socket.socket(socket.AF_UNIX)
s.settimeout(30)
s.connect(sys.argv[1])
while data := s.recv(1):
 if sys.argv[2] == 'wait': assert os.getppid() == parent == os.getpgrp()
 s.sendall(data)";
    let shell =
        "python3 -c \"$1\" \"$2\" \"$3\" >/dev/null 2>&1 & if [ \"$3\" != exit ]; then wait; fi";
    (
        listener,
        json!(["sh", "-c", shell, "tree", script, socket, action]),
    )
}

fn connected(hub: &TestHub, listener: &UnixListener) -> UnixStream {
    let stream = hub
        .until(Duration::from_secs(10), || listener.accept().ok())
        .0;
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
}

fn tree(hub: &TestHub, bridge: &mut LeadBridge, action: &str) -> UnixStream {
    let (listener, argv) = tree_command(hub, action);
    let (text, error) = bridge.tool(&json!({
        "op":"job.start", "name":"tree", "restarts":0, "argv":argv
    }));
    assert!(!error, "{text}");
    connected(hub, &listener)
}

#[test]
fn kill_zero_spares_the_hub_another_job_and_the_session() {
    let (mut hub, mut bridge) = isolated_hub();
    let mut sibling = tree(&hub, &mut bridge, "wait");
    let session = || hub.json(&["chat", "status", "--json"])["session"]["pid"].clone();
    let before = session();
    let (text, error) = bridge.tool(&json!({
        "op":"job.start", "name":"sender", "restarts":0, "argv":["sh", "-c", "kill 0"]
    }));
    assert!(!error, "{text}");
    hub.until(Duration::from_secs(10), || {
        let (jobs, error) = bridge.tool(&json!({"op":"jobs"}));
        assert!(!error, "{jobs}");
        jobs.contains("last exit signal 15").then_some(())
    });
    assert_eq!(session(), before);
    let pid = Pid::from_raw(i32::try_from(before.as_u64().unwrap()).unwrap()).unwrap();
    assert_eq!(getpgid(Some(pid)).unwrap(), pid);
    echo(&mut sibling);
    drop(sibling);
    assert!(hub.stop().success());
}

fn echo(sibling: &mut UnixStream) {
    sibling.write_all(b"x").unwrap();
    let mut echo = [0];
    sibling.read_exact(&mut echo).unwrap();
    assert_eq!(echo, *b"x");
}

#[test]
fn stopping_a_job_kills_a_term_ignoring_grandchild_after_its_shell_exits() {
    let (mut hub, mut bridge) = isolated_hub();
    let mut child = tree(&hub, &mut bridge, "wait");
    let started = std::time::Instant::now();
    let (text, error) = bridge.tool(&json!({"op":"job.stop", "name":"tree"}));
    assert!(!error, "{text}");
    assert_eq!(child.read(&mut [0]).expect("grandchild still running"), 0);
    assert!((Duration::from_secs(1)..Duration::from_secs(5)).contains(&started.elapsed()));
    assert!(hub.stop().success());
}

#[test]
fn scheduled_timeout_kills_a_term_ignoring_grandchild() {
    let mut hub = TestHub::new("");
    let (listener, argv) = tree_command(&hub, "wait");
    let at = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(2);
    hub.write_config(&format!(
        "[jobs.tree]\nkind = \"once\"\nat = \"{}\"\nargv = {argv}\ncwd = \"/\"\ntimeout = \"5s\"\n",
        at.strftime("%Y-%m-%dT%H:%M:%SZ")
    ));
    hub.start();
    let mut child = connected(&hub, &listener);
    assert_eq!(
        child.read(&mut [0]).expect("grandchild survived timeout"),
        0
    );
    hub.until(Duration::from_secs(5), || {
        (hub.job("tree")["last_run"]["outcome"] == "error: time limit").then_some(())
    });
    assert!(hub.stop().success());
}

#[test]
fn shutdown_drains_dropped_jobs_but_spares_detached_and_natural_exits() {
    for action in ["exit", "wait", "detach"] {
        let (mut hub, mut bridge) = isolated_hub();
        let mut child = tree(&hub, &mut bridge, action);
        if action == "exit" {
            hub.until(Duration::from_secs(10), || {
                let (jobs, error) = bridge.tool(&json!({"op":"jobs"}));
                assert!(!error, "{jobs}");
                jobs.contains("last exit status 0").then_some(())
            });
        }
        assert!(hub.stop().success());
        if action == "wait" {
            assert_eq!(child.read(&mut [0]).expect("job survived shutdown"), 0);
        } else {
            echo(&mut child);
        }
    }
}
