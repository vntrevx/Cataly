//! Selecting and signing in to OMP from native Setup.

use std::fs;
use std::process::{ChildStdin, Command};

use super::{TestHub, WizardAction, install_for_wizard, run_wizard, support, text};

#[test]
fn prepare_omp_requires_owner_selection_before_an_upgrade() {
    let hub = TestHub::new("");
    let prefix = hub.root.join("other install");
    support::create_private_dir(&prefix);
    let pointer = hub.private_file("other install/current", "0.0.1");
    // Occupy the managed slot as well: even a regression must not attempt a download.
    support::create_private_dir(&hub.root.join("local/CatalyTools"));
    let folder = "local/CatalyTools/omp-19.6.0";
    support::create_private_dir(&hub.root.join(folder));
    let program = hub.private_file(&format!("{folder}/omp.exe"), "not the pinned OMP");
    hub.write_config(&format!("[omp]\npath = {}\n", support::toml_path(&program)));
    let before = std::fs::read(hub.config_path()).unwrap();
    let result = hub
        .command(&["--internal-windows-onboarding", "--prepare-omp", "--prefix"])
        .arg(&prefix)
        .env("PATH", "")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(6), "{}", text(&result));
    assert!(String::from_utf8_lossy(&result.stderr).contains("connection setup"));
    assert!(!String::from_utf8_lossy(&result.stdout).contains("omp-ready"));
    assert_eq!(std::fs::read(hub.config_path()).unwrap(), before);
    assert_eq!(std::fs::read_to_string(pointer).unwrap(), "0.0.1");
    assert_eq!(
        std::fs::read_to_string(program).unwrap(),
        "not the pinned OMP"
    );
}

// Only public CLI commands. The catalog starts empty and changes after each login.
const LOGIN: &str = r##"
use std::{env, fs, io};

fn main() {
    let exe = env::current_exe().unwrap();
    let first = exe.with_extension("first");
    let second = exe.with_extension("second");
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["--version"] {
        println!("omp/19.6.0");
    } else if args == ["config", "get", "modelRoles", "--json"] {
        println!("{{\"value\":{{}}}}");
    } else if args == ["login", "openai-codex"] {
        println!("private-login-url");
        fs::write(first, []).unwrap();
    } else if args == ["login", "anthropic"] {
        assert!(first.exists());
        if exe.with_extension("manual").exists() {
            let mut line = String::new();
            io::stdin().read_line(&mut line).unwrap();
            assert_eq!(line, "private-login-code#state\n");
            eprintln!("{line}");
        }
        fs::write(second, []).unwrap();
    } else if args == ["models", "--json"] {
        let models = if second.exists() {
            r#"{"provider":"openai-codex","id":"new"},{"provider":"anthropic","id":"claude"}"#
        } else if first.exists() {
            r#"{"provider":"openai-codex","id":"first"}"#
        } else {
            ""
        };
        println!("{{\"models\":[{models}]}}");
    } else {
        std::process::exit(1);
    }
}
"##;

pub(super) fn reply(
    line: &str,
    manual: bool,
    accounts: &mut impl Iterator<Item = &'static str>,
    input: &mut Option<ChildStdin>,
) -> Option<&'static str> {
    match line {
        "\x1eP Chat accounts: OMP chat: " => accounts.next(),
        "\x1eS Claude sign-in code:" => manual.then_some("code:private-login-code#state"),
        "\x1eP Claude sign-in complete." if manual => Some("continue"),
        // Simulate a paste queued by the GUI just before it closed the secret field.
        "\x1eP Claude sign-in complete." => Some("code:private-login-late\ncontinue"),
        line if line.starts_with("\x1eP Chat model:") => Some("anthropic/claude"),
        line if line.starts_with("\x1eS ") || line.starts_with("\x1eP ") => {
            drop(input.take());
            None
        }
        _ => None,
    }
}

#[test]
fn wizard_links_both_accounts_before_discord_with_manual_or_automatic_callback() {
    let mut hub = TestHub::new("[update]\ncheck = false\n");
    let runtime = install_for_wizard(&hub);
    hub.env.push(("CATALY_SETUP_CHAT_LOGIN".into(), "2".into()));
    let dir = hub.root.join("local/omp");
    support::create_private_dir(&dir);
    let source = dir.join("login.rs");
    let omp = dir.join("omp.exe");
    fs::write(&source, LOGIN).unwrap();
    let built = Command::new("rustc")
        .arg(source)
        .args(["--edition=2024", "-o"])
        .arg(&omp)
        .output()
        .unwrap();
    assert!(built.status.success(), "{}", text(&built));
    let config = fs::read(hub.config_path()).unwrap();
    for manual in [false, true] {
        if manual {
            fs::write(omp.with_extension("manual"), []).unwrap();
        }
        let lines = run_wizard(&hub, &runtime, WizardAction::Login { manual });
        let models: Vec<_> = lines
            .iter()
            .filter_map(|line| line.strip_prefix("\x1eM "))
            .collect();
        assert_eq!(
            models,
            [
                "openai-codex/first",
                "anthropic/claude",
                "openai-codex/new",
                "anthropic/claude",
            ],
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("\x1eS Paste your Discord bot token")),
            "{lines:?}"
        );
        assert_eq!(fs::read(hub.config_path()).unwrap(), config);
        fs::remove_file(omp.with_extension("first")).unwrap();
        fs::remove_file(omp.with_extension("second")).unwrap();
    }
}
