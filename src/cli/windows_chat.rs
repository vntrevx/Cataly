//! Chat uses OMP's own subscription logins and profile, separate from the Codex voice login.

use std::path::Path;

use tokio::process::Command;

use super::setup::ChatAccount;
use crate::sys::command::{PASS_ENV, browser_login, browser_login_with_code};

pub(super) async fn sign_in(
    omp: &Path,
    account: ChatAccount,
    code: impl Future<Output = Result<String, String>>,
) -> Result<(), String> {
    let extension = omp.extension().and_then(std::ffi::OsStr::to_str);
    if !omp.is_absolute() || !extension.is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) {
        return Err("Chat sign-in needs the full path to OMP's Windows executable.".into());
    }
    let inherited = PASS_ENV
        .into_iter()
        .filter_map(|key| std::env::var_os(key).map(|value| (key, value)));
    let mut cmd = Command::new(omp);
    cmd.args(["login", account.provider()])
        .env_clear()
        .envs(inherited)
        .envs(crate::omp::child_env());
    match account {
        ChatAccount::ChatGpt => browser_login(cmd).await,
        ChatAccount::Claude => browser_login_with_code(cmd, account.name(), code).await,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use tokio::time::{sleep, timeout};

    use super::*;
    use crate::sys::ancestry::birth;
    use crate::sys::fs::tests::scratch;

    // A native CLI with an optional input prompt and a browser that outlives a successful login.
    const FIXTURE: &str = r#"
use std::io::{IsTerminal, Read};
use std::time::Duration;
use std::{env, fs, io, process, thread};

fn main() {
    let exe = env::current_exe().unwrap();
    if env::args().nth(1).as_deref() == Some("browser") {
        for _ in 0..500 {
            if exe.with_extension("finish").exists() {
                fs::write(exe.with_extension("confirmed"), b"").unwrap();
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        return;
    }
    assert_eq!(env::var("PI_NOTIFICATIONS").unwrap(), "off");
    assert!(!io::stdin().is_terminal());
    assert!(!io::stdout().is_terminal());
    assert!(!io::stderr().is_terminal());
    if env::args().skip(1).eq(["login", "anthropic"]) {
        if exe.with_extension("manual").exists() {
            let mut answer = String::new();
            io::stdin().read_line(&mut answer).unwrap();
            assert_eq!(answer, "opaque#state\n");
        }
        return;
    }
    assert!(env::args().skip(1).eq(["login", "openai-codex"]));
    if exe.with_extension("fail").exists() {
        println!("private sign-in URL");
        eprintln!("private account details");
        process::exit(3);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || tx.send(io::stdin().read(&mut [0])).unwrap());
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(100)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    let browser = process::Command::new(&exe).arg("browser").spawn().unwrap();
    fs::write(exe.with_extension("pid"), browser.id().to_string()).unwrap();
    if exe.with_extension("block").exists() {
        thread::sleep(Duration::from_secs(15));
    }
}
"#;

    async fn chat_gpt(omp: &Path) -> Result<(), String> {
        sign_in(omp, ChatAccount::ChatGpt, std::future::pending()).await
    }

    #[tokio::test]
    async fn browser_survives_success_but_the_pending_job_is_cancelled_on_close() {
        let dir = scratch("chat-login");
        let source = dir.join("fixture.rs");
        let omp = dir.join("OMP & Chat.exe");
        fs::write(&source, FIXTURE).unwrap();
        let built = timeout(
            Duration::from_secs(30),
            Command::new("rustc")
                .arg(&source)
                .args(["--edition=2024", "-o"])
                .arg(&omp)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );

        for manual in [false, true] {
            if manual {
                fs::write(omp.with_extension("manual"), []).unwrap();
            }
            let code = async {
                if manual {
                    Ok("opaque#state".to_owned())
                } else {
                    std::future::pending().await
                }
            };
            timeout(
                Duration::from_secs(5),
                sign_in(&omp, ChatAccount::Claude, code),
            )
            .await
            .unwrap()
            .unwrap();
        }
        timeout(Duration::from_secs(5), chat_gpt(&omp))
            .await
            .unwrap()
            .unwrap();
        fs::write(omp.with_extension("finish"), []).unwrap();
        timeout(Duration::from_secs(5), async {
            while !omp.with_extension("confirmed").exists() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        fs::write(omp.with_extension("fail"), []).unwrap();
        let error = chat_gpt(&omp).await.unwrap_err();
        assert!(!error.contains("private"));
        fs::remove_file(omp.with_extension("fail")).unwrap();

        fs::remove_file(omp.with_extension("finish")).unwrap();
        let pid_file = omp.with_extension("pid");
        fs::remove_file(&pid_file).unwrap();
        fs::write(omp.with_extension("block"), []).unwrap();
        let task = tokio::spawn(async move { chat_gpt(&omp).await });
        let pid = timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = fs::read_to_string(&pid_file)
                    && let Ok(pid) = text.parse::<u32>()
                {
                    break pid;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let instance = birth(pid).await.unwrap().unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        timeout(Duration::from_secs(2), async {
            while birth(pid).await.unwrap().as_ref() == Some(&instance) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}
