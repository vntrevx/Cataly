use super::*;
use crate::sys::ancestry::{ChainEnd, birth, chain};

const MODE: &str = "CATALY_COMMAND_FIXTURE";
const PID_FILE: &str = "CATALY_COMMAND_FIXTURE_PID_FILE";
const FIXTURE: &str = "sys::command::windows_tests::child_fixture";

fn argv() -> Vec<String> {
    vec![
        std::env::current_exe()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned(),
        "--exact".into(),
        FIXTURE.into(),
        "--nocapture".into(),
    ]
}

fn spec<'a>(argv: &'a [String], env: &'a [(&'a str, &'a str)], timeout: Duration) -> Spec<'a> {
    Spec {
        argv,
        cwd: None,
        env,
        timeout,
        kill_grace: Duration::from_secs(2),
        output_cap: 1024,
        output: Output::Capture,
    }
}

#[test]
fn child_fixture() {
    match std::env::var(MODE).as_deref() {
        Ok("output") => {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&[b'x'; 4096]).unwrap();
            stdout.flush().unwrap();
            std::process::exit(3);
        }
        Ok("leaf") => std::thread::sleep(Duration::from_secs(20)),
        Ok("tree") => {
            let leaf = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", FIXTURE])
                .env(MODE, "leaf")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let pid_file = std::env::var_os(PID_FILE).unwrap();
            std::fs::write(pid_file, leaf.id().to_string()).unwrap();
            // The launcher intentionally exits with its grandchild still active.
            std::process::exit(0);
        }
        Ok("input") => {
            use std::io::Read as _;
            assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
        }
        _ => {}
    }
}

#[tokio::test]
async fn captures_capped_output_and_native_exit_code() {
    let argv = argv();
    let env = [(MODE, "output")];
    let done = run(&spec(&argv, &env, Duration::from_secs(5)))
        .await
        .unwrap();
    assert_eq!(done.exit, Exit::Code(3));
    assert_eq!(done.stdout.len(), 1024);
    assert!(done.stdout_bytes >= 4096 && done.truncated && !done.timed_out);
    assert!(done.stdout_sha256.is_none());
}

#[tokio::test]
async fn timeout_terminates_the_owned_process() {
    let argv = argv();
    let env = [(MODE, "leaf")];
    let child = spawn(&spec(&argv, &env, Duration::from_millis(250))).unwrap();
    let pid = child.pid().unwrap();
    let instance = birth(pid).await.unwrap().unwrap();
    let done = child.wait(None).await;
    assert!(done.timed_out && !done.cancelled && !done.pipes_held);
    assert_ne!(done.exit, Exit::Unknown);
    assert_ne!(birth(pid).await.unwrap(), Some(instance));
}

#[tokio::test]
async fn cancelling_terminates_a_grandchild_even_after_the_launcher_exits() {
    let dir = crate::sys::fs::tests::scratch("windows-command-job");
    let pid_file = dir.join("leaf.pid");
    let argv = argv();
    let env = [(MODE, "tree"), (PID_FILE, pid_file.to_str().unwrap())];
    let child = spawn(&spec(&argv, &env, Duration::from_secs(8))).unwrap();
    let launcher = child.pid().unwrap();
    let (cancel, stopped) = watch::channel(false);
    let waiter = tokio::spawn(child.wait(Some(stopped)));
    let pid = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.parse::<u32>()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let instance = birth(pid).await.unwrap().unwrap();
    timeout(Duration::from_secs(2), async {
        while birth(launcher).await.unwrap().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let ancestry = chain(pid).await;
    assert_eq!(ancestry.end, ChainEnd::DeadParent);
    assert!(!ancestry.complete);
    assert!(!waiter.is_finished(), "the live grandchild owns the job");
    cancel.send(true).unwrap();
    let done = waiter.await.unwrap();
    assert!(done.cancelled && !done.timed_out && !done.pipes_held);
    assert_eq!(
        done.exit,
        Exit::Code(0),
        "the launcher exited before cancellation"
    );
    // The job wait uses aggregate accounting, not this process handle. Check the original
    // descendant's identity against a bounded deadline after cancellation.
    timeout(Duration::from_secs(2), async {
        while birth(pid).await.unwrap().as_ref() == Some(&instance) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the cancelled job's grandchild must exit");
}

#[tokio::test]
async fn attached_child_ends_on_input_close_without_a_forced_kill() {
    let argv = argv();
    let mut child = attach(&argv, None, &[(MODE, "input")], None, 1024).unwrap();
    let mut stdout = child.take_stdout().unwrap();
    let pump = tokio::spawn(async move {
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).await.unwrap();
        output
    });
    let end = child
        .close(Duration::from_secs(5), Duration::from_secs(2))
        .await;
    assert_eq!(end, (Exit::Code(0), Step::Input));
    assert_ne!(pump.await.unwrap(), b"");
}

#[tokio::test]
async fn worker_kill_capability_only_acts_while_the_job_is_owned() {
    let argv = argv();
    let child = attach(&argv, None, &[(MODE, "leaf")], None, 1024).unwrap();
    let pid = child.pid().unwrap();
    let instance = birth(pid).await.unwrap().unwrap();
    let capability = child.kill_handle();
    let closing = tokio::spawn(child.close(Duration::from_secs(3), Duration::from_secs(2)));

    capability.start_kill().unwrap();
    let (exit, _) = closing.await.unwrap();
    assert_eq!(exit, Exit::Code(1));
    assert_ne!(birth(pid).await.unwrap(), Some(instance));
    assert!(capability.start_kill().is_err());
}
