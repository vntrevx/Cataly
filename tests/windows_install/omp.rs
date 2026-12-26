//! Selecting and signing in to OMP from native Setup.

use std::fs;
use std::process::{ChildStdin, Command};

use super::{
    Choice, Credential, Label, Prompt, TestHub, Title, WizardAction, install_for_wizard,
    option_record, question, run_wizard, support, text,
};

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
        if exe.with_extension("manual").exists() {
            let mut line = String::new();
            io::stdin().read_line(&mut line).unwrap();
            assert_eq!(line, "private-login-code#state\n");
            eprintln!("{line}");
        }
        fs::write(second, []).unwrap();
    } else if args == ["models", "--json"] {
        let models = if second.exists() && first.exists() {
            r#"{"provider":"openai-codex","id":"new"},{"provider":"anthropic","id":"claude"}"#
        } else if second.exists() {
            r#"{"provider":"anthropic","id":"claude"}"#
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
    prompt: Prompt<String>,
    manual: bool,
    accounts: &mut impl Iterator<Item = &'static str>,
    choices: &mut Vec<Choice<String>>,
    input: &mut Option<ChildStdin>,
) -> Option<String> {
    match prompt {
        Prompt::Menu { title, selected } => {
            assert!(selected.is_none_or(|index| index < choices.len()));
            let expected = match title {
                Title::NoAccounts | Title::Chat => accounts.next().unwrap(),
                Title::Model => "anthropic/claude",
                _ => unreachable!("unexpected menu during sign-in"),
            };
            let Choice(label, reply) = choices.drain(..).find(|c| c.1 == expected).unwrap();
            match (title, label, expected) {
                (Title::NoAccounts, Label::Login, "login")
                | (Title::NoAccounts | Title::Chat, Label::LoginClaude, "login:anthropic")
                | (Title::Model, Label::Model, "anthropic/claude") => {}
                (Title::Chat, Label::Provider(name), "provider:anthropic") => {
                    assert_eq!(name, "anthropic");
                }
                _ => unreachable!("wrong account or model label for {expected}"),
            }
            Some(reply)
        }
        Prompt::ClaudeCode => manual.then(|| "code:private-login-code#state".into()),
        Prompt::ClaudeComplete(reply) => {
            assert_eq!(reply, "continue");
            if manual {
                Some(reply)
            } else {
                // Simulate a paste queued just before the GUI closed the secret field.
                Some(format!("code:private-login-late\n{reply}"))
            }
        }
        Prompt::Secret(Credential::DiscordToken { rejected: false }) => {
            assert!(accounts.next().is_none());
            drop(input.take());
            None
        }
        _ => unreachable!("unexpected prompt during sign-in"),
    }
}

#[test]
fn wizard_links_claude_alone_or_after_chatgpt_before_discord() {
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
    for (chatgpt_first, manual) in [(false, false), (true, false), (true, true)] {
        if manual {
            fs::write(omp.with_extension("manual"), []).unwrap();
        }
        let lines = run_wizard(
            &hub,
            &runtime,
            WizardAction::Login {
                chatgpt_first,
                manual,
            },
        );
        let choices: Vec<_> = lines
            .iter()
            .filter_map(|line| option_record(line))
            .filter_map(|Choice(label, reply)| {
                matches!(label, Label::Provider(_) | Label::Model).then_some(reply)
            })
            .collect();
        if chatgpt_first {
            // The refreshed menu puts Claude first even though OMP lists ChatGPT first.
            assert_eq!(
                choices,
                [
                    "provider:openai-codex",
                    "provider:anthropic",
                    "provider:openai-codex",
                    "anthropic/claude",
                ],
                "{lines:?}"
            );
            fs::remove_file(omp.with_extension("first")).unwrap();
        } else {
            assert_eq!(choices, ["provider:anthropic", "anthropic/claude"]);
            assert!(!omp.with_extension("first").exists());
        }
        let mut prompts = lines.iter().filter_map(|line| question(line));
        assert!(matches!(
            prompts.next(),
            Some(Prompt::Menu {
                title: Title::NoAccounts,
                ..
            })
        ));
        assert!(
            prompts.any(|p| matches!(p, Prompt::ClaudeCode)),
            "{lines:?}"
        );
        assert!(matches!(prompts.next(), Some(Prompt::ClaudeComplete(_))));
        assert!(matches!(
            prompts.next(),
            Some(Prompt::Menu {
                title: Title::Chat,
                ..
            })
        ));
        assert!(matches!(
            prompts.next(),
            Some(Prompt::Menu {
                title: Title::Model,
                ..
            })
        ));
        assert!(matches!(
            prompts.next(),
            Some(Prompt::Secret(Credential::DiscordToken { rejected: false }))
        ));
        assert_eq!(fs::read(hub.config_path()).unwrap(), config);
        fs::remove_file(omp.with_extension("second")).unwrap();
    }
}
