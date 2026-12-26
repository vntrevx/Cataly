//! Native Windows installation: signed assets, a durable activation, and safe removal.

#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

#[path = "windows_install/maintenance.rs"]
mod maintenance;
#[path = "windows_install/omp.rs"]
mod omp;
#[path = "../src/cli/windows_onboarding/prompt.rs"]
mod prompt;
mod support;

use prompt::{Choice, Credential, Field, Label, Prompt, Title};

use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[cfg(debug_assertions)]
use serde_json::Value;

use support::discord::{FakeDiscord, GUILD};
use support::release::{SEED, V1, key_hex, sign_folder, text};
use support::{BIN, TempRoot, TestHub};

/// Run this test executable as the terminal program so both sides of the Windows
/// launcher exercise native argv, inherited handles and the actual child exit status.
#[test]
fn tern_console_preserves_environment_arguments_and_stdio() {
    let image = std::env::current_exe().unwrap();
    let name = "session & test=1.exe";
    if image.ends_with(name) {
        assert_eq!(std::env::var("CATALY_LAUNCH").unwrap(), "test-tern-console");
        assert_eq!(std::env::var("PI_JS").unwrap(), "0");
        assert_eq!(std::env::var("PI_PY").unwrap(), "0");
        assert_eq!(
            std::env::var("CATALY_SOCKET").unwrap(),
            r"C:\test & work=here\hub.sock"
        );
        assert_eq!(
            Path::new(&std::env::var_os("CATALY_BRIDGE_EXE").unwrap())
                .canonicalize()
                .unwrap(),
            Path::new(BIN).canonicalize().unwrap()
        );
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "terminal input");
        writeln!(std::io::stdout().lock(), "terminal output").unwrap();
        std::process::exit(17);
    }
    let dir = TempRoot::new("cy-tern");
    let program = dir.join(name);
    std::fs::copy(image, &program).unwrap();
    let mut launcher = Install::command_in(&dir, Path::new(BIN))
        .env("PI_JS", "1")
        .env("PI_PY", "1")
        .env("CATALY_BRIDGE_EXE", "wrong.exe")
        .args([
            "--internal-tern",
            "CATALY_LAUNCH=test-tern-console",
            r"CATALY_SOCKET=C:\test & work=here\hub.sock",
            "PI_JS=0",
            "PI_PY=0",
            "--",
        ])
        .arg(&program)
        .args([
            "--exact",
            "tern_console_preserves_environment_arguments_and_stdio",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(launcher.stdin.take().unwrap(), "terminal input").unwrap();
    let result = launcher.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(17), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stdout).contains("terminal output"));
}

struct Install {
    dir: TempRoot,
    signed: PathBuf,
    extension: Vec<u8>,
}

impl Install {
    fn new() -> Self {
        let dir = TempRoot::new("cy-windows-install");
        let signed = dir.join("signed");
        std::fs::create_dir(&signed).unwrap();
        std::fs::copy(BIN, signed.join(support::release::binary_name(V1))).unwrap();
        let output = Self::command_in(&dir, Path::new(BIN))
            .arg("extension")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        std::fs::write(signed.join(format!("cataly-{V1}.ts")), &output.stdout).unwrap();
        sign_folder(&signed, SEED);
        Self {
            dir,
            signed,
            extension: output.stdout,
        }
    }

    fn command_in(dir: &Path, exe: &Path) -> Command {
        let mut cmd = Command::new(exe);
        cmd.env("HOME", dir.join("home"))
            .env("USERPROFILE", dir.join("home"))
            .env("APPDATA", dir.join("roaming"))
            .env("LOCALAPPDATA", dir.join("local"))
            .env("PI_CODING_AGENT_DIR", dir.join("omp-agent"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("XDG_RUNTIME_DIR", dir.join("runtime"))
            .env("CATALY_RELEASE_KEY", key_hex())
            .env("PATH", "")
            .env_remove("CATALY_SOCKET")
            .env_remove("CATALY_FAULT");
        cmd
    }

    fn root(&self) -> PathBuf {
        // cmd.exe treats a forward slash in an unquoted mklink argument as a switch.
        self.dir.join("local").join("Cataly")
    }

    fn facade(&self) -> PathBuf {
        self.root().join("bin/cataly.exe")
    }

    fn bridge(&self) -> PathBuf {
        self.dir.join("omp-agent/extensions/cataly.ts")
    }

    fn install(&self) -> Command {
        let mut cmd = Self::command_in(&self.dir, Path::new(BIN));
        cmd.args(["install", "--no-path", "--from"])
            .arg(&self.signed);
        cmd
    }

    fn update(&self) -> Output {
        Self::command_in(&self.dir, Path::new(BIN))
            .args(["update", "--from"])
            .arg(&self.signed)
            .output()
            .unwrap()
    }

    fn installed(&self, args: &[&str]) -> Output {
        Self::command_in(&self.dir, &self.facade())
            .args(args)
            .output()
            .unwrap()
    }
}

const TEST_BOT_TOKEN: &str = "onboarding-loopback-token";
const NO_WINDOW: u32 = 0x0800_0000;

fn install_for_wizard(hub: &TestHub) -> PathBuf {
    let i = Install::new();
    let install = hub
        .command(&["install", "--no-path", "--from"])
        .env("CATALY_RELEASE_KEY", key_hex())
        .arg(&i.signed)
        .output()
        .unwrap();
    assert!(install.status.success(), "{}", text(&install));
    hub.root
        .join(format!("local/Cataly/versions/{V1}/cataly.exe"))
}

fn onboarding_step(hub: &TestHub, runtime: &Path, flag: &str) -> String {
    let output = hub
        .sandboxed(runtime)
        .env("CATALY_RELEASE_KEY", key_hex())
        .env("PATH", "")
        .args(["--internal-windows-onboarding", flag])
        .creation_flags(NO_WINDOW)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(TEST_BOT_TOKEN));
    String::from_utf8(output.stdout).unwrap()
}

fn doctor(hub: &TestHub, runtime: &Path, flag: &str) -> String {
    let stdout = onboarding_step(hub, runtime, flag);
    let mut lines = stdout.lines();
    let reason = lines.next_back().unwrap().strip_prefix("\x1eR ").unwrap();
    assert!(lines.all(|line| matches!(
        line,
        "\x1eG check-config" | "\x1eG check-hub" | "\x1eG check-chat" | "\x1eG repair"
    )));
    reason.to_owned()
}

#[test]
fn setup_doctor_refuses_bad_settings_foreign_bridges_and_session_authority() {
    let mut hub = TestHub::new("");
    let runtime = install_for_wizard(&hub);
    let bridge = hub.root.join("home/.omp/agent/extensions/cataly.ts");
    std::fs::remove_file(hub.config_path()).unwrap();
    assert_eq!(doctor(&hub, &runtime, "--diagnose"), "setup");
    assert!(!hub.config_path().exists());

    hub.write_config(&format!("[broken = \"{TEST_BOT_TOKEN}\"\n"));
    let corrupt = std::fs::read(hub.config_path()).unwrap();
    for flag in ["--diagnose", "--recover"] {
        assert_eq!(doctor(&hub, &runtime, flag), "config");
    }
    assert_eq!(std::fs::read(hub.config_path()).unwrap(), corrupt);

    hub.write_config("[update]\ncheck = false\n");
    std::fs::write(&bridge, "unrelated extension").unwrap();
    for flag in ["--diagnose", "--recover"] {
        assert_eq!(doctor(&hub, &runtime, flag), "bridge-conflict");
    }
    assert_eq!(
        std::fs::read_to_string(&bridge).unwrap(),
        "unrelated extension"
    );
    std::fs::remove_file(&bridge).unwrap();
    hub.env.push(("CATALY_LAUNCH".into(), "session".into()));
    assert_eq!(doctor(&hub, &runtime, "--recover"), "blocked");
    assert!(!bridge.exists());
    assert!(!hub.state().join("cataly.db").exists());
}

#[test]
fn setup_doctor_waits_for_consent_and_reloads_without_restarting() {
    let hub = TestHub::new("[update]\ncheck = false\n");
    let runtime = install_for_wizard(&hub);
    let bridge = hub.root.join("home/.omp/agent/extensions/cataly.ts");
    let expected = std::fs::read(&bridge).unwrap();
    let diagnose = || doctor(&hub, &runtime, "--diagnose");
    let recover = || doctor(&hub, &runtime, "--recover");
    assert_eq!(diagnose(), "hub-off");
    std::fs::remove_file(&bridge).unwrap();
    assert_eq!(diagnose(), "bridge");
    assert!(!bridge.exists());
    assert!(!hub.state().join("cataly.db").exists());

    // Starting the hub is not proof of working chat: this home has no Discord configuration.
    assert_eq!(recover(), "setup");
    assert_eq!(std::fs::read(&bridge).unwrap(), expected);
    let status = || hub.json(&["status", "--json"]);
    let before = status();
    hub.write_config("[update]\ncheck = false\n# owner edit\n");
    let saved = std::fs::read(hub.config_path()).unwrap();
    assert_eq!(diagnose(), "stale");
    assert_eq!(status()["config_digest"], before["config_digest"]);
    assert_eq!(recover(), "setup");
    let after = status();
    assert_eq!(after["pid"], before["pid"]);
    assert_eq!(after["config_digest"], support::release::sha256(&saved));
    assert_eq!(std::fs::read(hub.config_path()).unwrap(), saved);
    stop_installed_hub(&hub);

    // A held single-instance guard without a reachable pipe is not permission to start again.
    let lock = std::fs::File::open(hub.state().join("hub.lock")).unwrap();
    lock.try_lock().unwrap();
    assert_eq!(diagnose(), "hub-timeout");
    assert_eq!(recover(), "hub-timeout");
    assert_eq!(hub.cli(&["status"]).status.code(), Some(3));
}

#[derive(Clone, Copy)]
enum WizardAction {
    StopAtInvite,
    Login {
        chatgpt_first: bool,
        manual: bool,
    },
    #[cfg(feature = "voice")]
    DownloadOmp,
    StartAtSignIn,
    #[cfg(feature = "voice")]
    DeclineVoice,
    #[cfg(feature = "voice")]
    Codex(&'static str),
    Apply(&'static str),
}

impl WizardAction {
    fn accounts(self) -> impl Iterator<Item = &'static str> {
        let chatgpt_first = matches!(
            self,
            Self::Login {
                chatgpt_first: true,
                ..
            }
        );
        chatgpt_first
            .then_some("login")
            .into_iter()
            .chain(["login:anthropic", "provider:anthropic"])
    }

    fn answers(self) -> (&'static str, &'static str, bool) {
        match self {
            Self::Apply(voice) => (voice, "", true),
            Self::StopAtInvite | Self::Login { .. } => ("", "", false),
            #[cfg(feature = "voice")]
            Self::DownloadOmp => ("Codex", "off", true),
            Self::StartAtSignIn => ("", "", true),
            #[cfg(feature = "voice")]
            Self::DeclineVoice => ("OpenAI", "", false),
            #[cfg(feature = "voice")]
            Self::Codex(join) => ("Codex", join, true),
        }
    }
}

fn start_wizard(hub: &TestHub, runtime: &Path, action: WizardAction) -> std::process::Child {
    hub.sandboxed(runtime)
        .env("CATALY_RELEASE_KEY", key_hex())
        .env("PATH", "")
        .arg("--internal-windows-onboarding")
        .args(matches!(action, WizardAction::StartAtSignIn).then_some("--start-at-sign-in"))
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

const VOICE_KEY: &str = "test-voice-key-must-not-be-logged";

fn question(line: &str) -> Option<Prompt<String>> {
    line.strip_prefix("\x1eQ ")
        .map(|text| serde_json::from_str(text).unwrap())
}

fn option_record(line: &str) -> Option<Choice<String>> {
    line.strip_prefix("\x1eO ")
        .map(|text| serde_json::from_str(text).unwrap())
}

fn reply_to_prompt(
    prompt: Prompt<String>,
    action: WizardAction,
    tools: bool,
    choices: &mut Vec<Choice<String>>,
    rechecked: &mut bool,
) -> String {
    let (voice, auto_join, apply) = action.answers();
    match prompt {
        Prompt::Menu { title, selected } => {
            assert!(selected.is_none_or(|index| index < choices.len()));
            let saved = choices
                .iter()
                .any(|choice| matches!(choice.0, Label::KeepChat(_)));
            let Choice(_, reply) = choices
                .drain(..)
                .find(|Choice(label, value)| match title {
                    Title::LocalOmp | Title::DownloadOmp => matches!(
                        (tools, label),
                        (true, Label::UseOmp) | (false, Label::SkipOmp)
                    ),
                    Title::Chat | Title::NoAccounts if saved => matches!(label, Label::KeepChat(_)),
                    Title::Chat | Title::NoAccounts if tools => matches!(
                        (cfg!(feature = "ops"), label),
                        (true, Label::PanelOnly) | (false, Label::LeaveOff)
                    ),
                    Title::Chat | Title::NoAccounts => {
                        matches!(label, Label::Provider(name) if name == "fake")
                    }
                    Title::StartChat => {
                        assert!(selected.is_none());
                        matches!(label, Label::Start)
                    }
                    Title::Voice => value == voice,
                    Title::AutoJoin => value == auto_join,
                    Title::Model => value == "fake/primary",
                })
                .unwrap();
            reply
        }
        Prompt::CodexRequired { retry, skip } => {
            if std::mem::replace(rechecked, true) {
                skip
            } else {
                retry
            }
        }
        Prompt::CodexSignIn(value) | Prompt::MessageContent(value) => value,
        Prompt::ClaudeCode | Prompt::ClaudeComplete(_) => unreachable!("unexpected Claude sign-in"),
        Prompt::Field(Field::VoiceChannel) => "Lounge".into(),
        Prompt::Field(Field::DailyMinutes) => "12".into(),
        Prompt::Field(Field::DailySpending) => "0.75".into(),
        Prompt::Field(Field::ChatModel) => "fake/primary".into(),
        Prompt::Field(Field::DiscordServer) => "1".into(),
        Prompt::Field(Field::DiscordOwner) => support::discord::APP_OWNER.into(),
        Prompt::Secret(Credential::OpenAiKey | Credential::GeminiKey) => VOICE_KEY.into(),
        Prompt::Secret(Credential::DiscordToken { .. }) => TEST_BOT_TOKEN.into(),
        Prompt::Apply { yes, no, .. } => {
            if apply {
                yes
            } else {
                no
            }
        }
    }
}

// Drive the same pipe protocol as the GUI, through the signed version that was just installed.
fn run_wizard(hub: &TestHub, runtime: &Path, action: WizardAction) -> Vec<String> {
    let stop_at_invite = matches!(action, WizardAction::StopAtInvite);
    #[cfg(feature = "voice")]
    let tools = matches!(action, WizardAction::DownloadOmp);
    #[cfg(not(feature = "voice"))]
    let tools = false;
    let (_, _, apply) = action.answers();
    let mut child = start_wizard(hub, runtime, action);
    let mut input = child.stdin.take();
    let output = BufReader::new(child.stdout.take().unwrap());
    let mut error = child.stderr.take().unwrap();
    let (error_tx, error_rx) = std::sync::mpsc::sync_channel(1);
    let diagnostics = std::thread::spawn(move || {
        let mut text = String::new();
        error.read_to_string(&mut text).unwrap();
        let _ = error_tx.send(text);
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut rechecked = false;
        let mut choices = Vec::new();
        let mut accounts = action.accounts();
        for line in output.lines() {
            let line = line.unwrap();
            if stop_at_invite && line.starts_with("\x1eL https://discord.com/oauth2/") {
                drop(input.take());
            }
            if let Some(choice) = option_record(&line) {
                choices.push(choice);
            }
            let reply = question(&line).and_then(|prompt| {
                if let WizardAction::Login { manual, .. } = action {
                    omp::reply(prompt, manual, &mut accounts, &mut choices, &mut input)
                } else {
                    Some(reply_to_prompt(
                        prompt,
                        action,
                        tools,
                        &mut choices,
                        &mut rechecked,
                    ))
                }
            });
            if tx.send(line).is_err() {
                break;
            }
            if let (Some(reply), Some(input)) = (reply, &mut input) {
                writeln!(input, "{reply}").unwrap();
                input.flush().unwrap();
            }
        }
    });
    let mut lines = Vec::new();
    let deadline = Instant::now()
        + Duration::from_secs(if tools {
            600
        } else if stop_at_invite {
            18
        } else {
            55
        });
    let timed_out = loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) => lines.push(line),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break false,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break true,
        }
    };
    let stderr = if timed_out {
        None
    } else {
        error_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
    };
    if stderr.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    assert!(
        stderr.is_some(),
        "setup did not release its output pipes on exit:\n{}",
        lines.join("\n")
    );
    let stderr = stderr.unwrap();
    let status = child.wait().unwrap();
    diagnostics.join().unwrap();
    reader.join().unwrap();
    assert!(
        status.success() == apply,
        "{status}: {stderr}\n{}",
        lines.join("\n")
    );
    check_wizard_output(action, &lines, &stderr);
    lines
}

fn check_wizard_output(action: WizardAction, lines: &[String], stderr: &str) {
    for secret in [TEST_BOT_TOKEN, VOICE_KEY, "private-login"] {
        assert!(!stderr.contains(secret));
        assert!(lines.iter().all(|line| !line.contains(secret)));
    }
    if matches!(action, WizardAction::StopAtInvite) {
        assert!(stderr.contains("Discord setup was stopped."), "{stderr}");
    } else if !matches!(action, WizardAction::Login { .. }) && !action.answers().2 {
        assert!(stderr.contains("Settings were not applied."), "{stderr}");
    }
}

// Setup detaches the installed hub. Its lock is dropped before Windows unmaps
// the executable, so wait on the process itself before removing the installation.
fn stop_installed_hub(hub: &TestHub) {
    use winsafe::{HPROCESS, co};

    let status = hub.json(&["status", "--json"]);
    let pid = u32::try_from(status["pid"].as_u64().unwrap()).unwrap();
    let process = HPROCESS::OpenProcess(co::PROCESS::SYNCHRONIZE, false, pid).unwrap();
    hub.request_stop();
    assert_eq!(
        process.WaitForSingleObject(Some(30_000)).unwrap(),
        co::WAIT::OBJECT_0,
        "the installed hub did not exit after accepting its graceful stop"
    );
}

#[test]
fn bootstrap_selects_the_highest_stable_release_after_large_release_notes() {
    let hub = TestHub::new("");
    let list = hub.root.join("releases.json");
    let mut file = std::fs::File::create(&list).unwrap();
    file.write_all(br#"[{"body":""#).unwrap();
    let mut notes = std::io::repeat(b'x').take(8 * 1024 * 1024 + 1);
    std::io::copy(&mut notes, &mut file).unwrap();
    file.write_all(
        br#"","tag_name":"v1.9.0","draft":false,"prerelease":false,
              "assets":[{"name":"SHA256SUMS"},{"name":"cataly-1.9.0-windows-x64"},{"name":"cataly-1.9.0.ts"}]},
            {"assets":[{"name":"SHA256SUMS"},{"name":"cataly-1.10.0-windows-x64"},{"name":"cataly-1.10.0.ts"}],
              "tag_name":"v1.10.0","draft":false,"prerelease":false},
            {"tag_name":"v2.0.0","draft":false,"prerelease":true,
              "assets":[{"name":"SHA256SUMS"},{"name":"cataly-2.0.0-windows-x64"},{"name":"cataly-2.0.0.ts"}]},
            {"tag_name":"v3.0.0","assets":[{"name":"SHA256SUMS"},{"name":"cataly-3.0.0-windows-x64"}]}]"#,
    )
    .unwrap();
    drop(file);

    let result = bootstrap_selector(&hub, &list).output().unwrap();
    assert!(result.status.success(), "{}", text(&result));
    assert_eq!(String::from_utf8(result.stdout).unwrap().trim(), "v1.10.0");
}

fn bootstrap_selector(hub: &TestHub, list: &Path) -> Command {
    // Load the bootstrap's functions without entering the network or activation stages.
    let (functions, _) = include_str!("../install.ps1")
        .split_once("$Tmp = Join-Path")
        .unwrap();
    let bootstrap = hub.root.join("select.ps1");
    std::fs::write(
        &bootstrap,
        format!("{functions}\nGet-StableReleaseTag $env:RELEASES\n"),
    )
    .unwrap();
    let shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut command = hub.sandboxed(shell);
    command
        .env("OS", "Windows_NT")
        .env("PROCESSOR_ARCHITECTURE", "AMD64")
        .env("BOOTSTRAP", bootstrap)
        .env("RELEASES", list)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r"$options = @{}
              if ($env:TEST_PREFIX) { $options.Prefix = $env:TEST_PREFIX }
              if ($env:TEST_EDITION) { $options.Edition = $env:TEST_EDITION }
              & ([ScriptBlock]::Create([IO.File]::ReadAllText($env:BOOTSTRAP))) @options",
        ]);
    command
}

#[test]
fn bootstrap_uses_the_selected_receipt_unless_the_owner_chooses_an_edition() {
    let hub = TestHub::new("");
    let list = hub.root.join("releases.json");
    std::fs::write(
        &list,
        br#"[{"tag_name":"v1.0.0","assets":[{"name":"SHA256SUMS"},
              {"name":"cataly-1.0.0-windows-x64"},{"name":"cataly-1.0.0.ts"}]},
             {"tag_name":"v2.0.0","assets":[{"name":"SHA256SUMS"},
              {"name":"cataly-2.0.0-windows-x64-core"},{"name":"cataly-2.0.0.ts"}]}]"#,
    )
    .unwrap();
    let prefix = hub.root.join("alternate program");
    let records = prefix.join("records");
    std::fs::create_dir_all(&records).unwrap();
    let current = prefix.join("current");
    let mut select = bootstrap_selector(&hub, &list);
    select.env("TEST_PREFIX", &prefix);
    let selected = |cmd: &mut Command| {
        let result = cmd.output().unwrap();
        assert!(result.status.success(), "{}", text(&result));
        String::from_utf8(result.stdout).unwrap().trim().to_owned()
    };
    assert_eq!(selected(&mut select), "v1.0.0");
    std::fs::write(
        records.join("1.0.0.json"),
        br#"{"version":"1.0.0","target":"windows-x64","role":"previous"}"#,
    )
    .unwrap();
    std::fs::write(
        records.join("2.0.0.json"),
        br#"{"version":"2.0.0","target":"windows-x64","role":"current","edition":"core"}"#,
    )
    .unwrap();
    std::fs::write(prefix.join("entrypoints.json"), b"{}").unwrap();
    std::fs::write(&current, "2.0.0").unwrap();
    assert_eq!(selected(&mut select), "v2.0.0");
    // A pre-Core CLI drops edition on rollback. A stale digest must not select Core.
    let digest = "a".repeat(64);
    let marker = records.join("2.0.0.core");
    std::fs::write(
        records.join("2.0.0.json"),
        format!(
            r#"{{"version":"2.0.0","target":"windows-x64","role":"current","binary_sha256":"{digest}"}}"#
        ),
    )
    .unwrap();
    std::fs::write(&marker, "b".repeat(64)).unwrap();
    assert_eq!(selected(&mut select), "v1.0.0");
    std::fs::write(marker, digest).unwrap();
    assert_eq!(selected(&mut select), "v2.0.0");
    // The rollback pointer wins even before roles are settled. A legacy release is Full.
    std::fs::write(&current, "1.0.0").unwrap();
    assert_eq!(selected(&mut select), "v1.0.0");
    std::fs::remove_file(&current).unwrap();
    std::fs::create_dir(&current).unwrap();
    assert_eq!(selected(&mut select), "v2.0.0");
    assert_eq!(selected(select.env("CATALY_EDITION", "full")), "v1.0.0");
    assert_eq!(selected(select.env("TEST_EDITION", "core")), "v2.0.0");
}

#[test]
fn setup_updates_a_running_native_hub_and_keeps_its_settings() {
    use support::release::{bump, release, variant};

    let mut hub = TestHub::new("[update]\ncheck = false\n# keep my settings\n");
    let saved = std::fs::read(hub.config_path()).unwrap();
    let runtime = install_for_wizard(&hub);
    let version = bump(V1, 1);
    let assets = release(
        &hub.root.join("new release"),
        &variant(&version, false),
        &version,
    );
    hub.env
        .push(("CATALY_RELEASE_KEY".into(), key_hex().into()));
    hub.start_as(runtime.to_str().unwrap());
    let old = hub.pid();
    assert_eq!(hub.json(&["status", "--json"])["version"], V1);
    let script = include_str!("../install.ps1");
    let key = script
        .lines()
        .find(|line| line.starts_with("$ReleaseKey = "))
        .unwrap();
    let bootstrap = hub.root.join("install.ps1");
    std::fs::write(
        &bootstrap,
        script.replace(key, &format!("$ReleaseKey = '{}'", key_hex())),
    )
    .unwrap();
    let shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let updated = hub
        .sandboxed(shell)
        .env("OS", "Windows_NT")
        .env("PROCESSOR_ARCHITECTURE", "AMD64")
        .env("BOOTSTRAP", bootstrap)
        .env("ASSETS", assets)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "& ([ScriptBlock]::Create([IO.File]::ReadAllText($env:BOOTSTRAP))) -From $env:ASSETS -Update",
        ])
        .output()
        .unwrap();
    assert!(updated.status.success(), "{}", text(&updated));
    assert!(hub.wait_exit(Duration::from_secs(15)).success());
    let new = hub.json(&["status", "--json"]);
    assert_ne!(new["pid"], old);
    assert_eq!(new["version"], version);
    assert_eq!(std::fs::read(hub.config_path()).unwrap(), saved);
    assert!(runtime.is_file(), "rollback image must remain installed");
    stop_installed_hub(&hub);
}

#[test]
fn native_onboarding_saves_the_token_and_opens_the_panel_or_home() {
    const OPS: &str = "500000000000000011";
    let fake = FakeDiscord::start();
    fake.set_token(TEST_BOT_TOKEN);
    fake.join(GUILD, "Onboarding test server");
    fake.named("500000000000000010", "cataly", 0, GUILD);
    fake.named(OPS, "cataly-ops", 0, GUILD);
    fake.forum("500000000000000013", "cataly-work", &[]);
    let hub = TestHub::new(&format!(
        "[slack]\nowner = \"U0123ABCD\"\n[discord]\napi_base = \"{}\"\n",
        fake.base()
    ));
    let runtime = install_for_wizard(&hub);
    let first = run_wizard(&hub, &runtime, WizardAction::Apply(""));
    let install = first
        .iter()
        .position(|s| {
            matches!(
                question(s),
                Some(Prompt::Menu {
                    title: Title::DownloadOmp,
                    ..
                })
            )
        })
        .unwrap();
    assert!(
        install
            < first
                .iter()
                .position(|s| matches!(
                    question(s),
                    Some(Prompt::Secret(Credential::DiscordToken { rejected: false }))
                ))
                .unwrap()
    );
    assert!(!hub.root.join("local/omp/omp.exe").exists());
    assert!(
        !hub.root
            .join("local/CatalyTools/omp-19.6.0/omp.exe")
            .exists()
    );
    assert!(
        first
            .iter()
            .any(|line| matches!(question(line), Some(Prompt::Apply { .. })))
    );
    assert!(
        first
            .iter()
            .any(|line| line.starts_with("\x1eN Chat unavailable: OMP was not found")),
        "{first:?}"
    );
    let posts = fake.bot_messages(OPS);
    let url = if cfg!(feature = "ops") {
        let panel = posts
            .iter()
            .find(|post| post["components"].is_array())
            .unwrap();
        format!(
            "\x1eD https://discord.com/channels/{GUILD}/{OPS}/{}",
            panel["id"].as_str().unwrap()
        )
    } else {
        assert!(posts.iter().all(|post| !post["components"].is_array()));
        format!("\x1eH https://discord.com/channels/{GUILD}/500000000000000010")
    };
    assert!(first.contains(&url), "{}", first.join("\n"));
    let mut saved = std::fs::read(hub.config_path()).unwrap();
    assert!(String::from_utf8_lossy(&saved).contains("owner = \"U0123ABCD\""));
    let comment = b"\n# Settings edited after the hub started\n";
    std::fs::OpenOptions::new()
        .append(true)
        .open(hub.config_path())
        .unwrap()
        .write_all(comment)
        .unwrap();
    saved.extend_from_slice(comment);
    let second = run_wizard(&hub, &runtime, WizardAction::Apply(""));
    assert!(second.contains(&url), "{}", second.join("\n"));
    assert!(
        !second
            .iter()
            .any(|line| matches!(question(line), Some(Prompt::Secret(_))))
    );
    assert_eq!(std::fs::read(hub.config_path()).unwrap(), saved);
    assert_eq!(fake.bot_messages(OPS).len(), posts.len());
    let status = hub.call("status", serde_json::json!({})).unwrap();
    assert_eq!(status["config_digest"], support::release::sha256(&saved));
    assert!(!hub.root.join("local/Cataly/service").exists());
    // The Run key is per account, not per test home. Exercise it only on the disposable
    // Windows runner, never in a developer's real sign-in settings.
    if std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted") {
        verify_sign_in_recovery(&hub, &runtime);
    } else {
        stop_installed_hub(&hub);
    }
}

fn verify_sign_in_recovery(hub: &TestHub, runtime: &Path) {
    use winsafe::{HPROCESS, co};

    let lines = run_wizard(hub, runtime, WizardAction::StartAtSignIn);
    assert!(
        !lines.iter().any(|s| s.contains("not monitored")),
        "{lines:?}"
    );
    assert!(!hub.root.join("local/Cataly/service.lock").exists());
    assert!(
        lines
            .iter()
            .any(|s| s.contains("Cataly will start when you sign in")),
        "{lines:?}"
    );
    let pid = u32::try_from(hub.json(&["status", "--json"])["pid"].as_u64().unwrap()).unwrap();
    let process = HPROCESS::OpenProcess(
        co::PROCESS::QUERY_LIMITED_INFORMATION | co::PROCESS::TERMINATE | co::PROCESS::SYNCHRONIZE,
        false,
        pid,
    )
    .unwrap();
    let image = process
        .QueryFullProcessImageName(co::PROCESS_NAME::WIN32)
        .unwrap();
    assert_eq!(
        Path::new(&image).canonicalize().unwrap(),
        runtime.canonicalize().unwrap()
    );
    process.TerminateProcess(70).unwrap();
    assert_eq!(
        process.WaitForSingleObject(Some(10_000)).unwrap(),
        co::WAIT::OBJECT_0
    );
    hub.until(Duration::from_secs(30), || {
        let out = hub.cli(&["status", "--json"]);
        let latest: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
        (out.status.success() && latest["pid"].as_u64()? != u64::from(pid)).then_some(())
    });
    let disabled = hub
        .sandboxed(runtime)
        .args(["setup", "--service", "off", "--yes"])
        .output()
        .unwrap();
    assert!(disabled.status.success(), "{}", text(&disabled));
    assert!(!hub.root.join("local/Cataly/service").exists());
    assert_eq!(hub.cli(&["status"]).status.code(), Some(3));
}

#[test]
#[cfg(feature = "voice")]
fn windows_setup_installs_only_omp_and_keeps_codex_manual() {
    // Like the stock OMP contract tests, this explicitly opts into external downloads.
    if std::env::var("CATALY_CONTRACT_WINDOWS_OMP_INSTALL").as_deref() != Ok("1") {
        return;
    }
    let fake = FakeDiscord::start();
    fake.set_token(TEST_BOT_TOKEN);
    fake.join(GUILD, "Onboarding test server");
    fake.named("500000000000000010", "cataly", 0, GUILD);
    fake.named("500000000000000011", "cataly-ops", 0, GUILD);
    fake.named("500000000000000012", "Lounge", 2, GUILD);
    fake.forum("500000000000000013", "cataly-work", &[]);
    let hub = TestHub::new(&format!(
        "[update]\ncheck = false\n[discord]\napi_base = \"{}\"\n",
        fake.base()
    ));
    let runtime = install_for_wizard(&hub);
    let run = || run_wizard(&hub, &runtime, WizardAction::DownloadOmp);
    let first = run();
    assert!(
        first
            .iter()
            .any(|s| s.contains("Downloading and verifying OMP"))
    );
    let link = if cfg!(feature = "ops") {
        "\x1eD "
    } else {
        "\x1eH "
    };
    assert!(first.iter().any(|s| s.starts_with(link)));
    let omp = hub.root.join("local/CatalyTools/omp-19.6.0/omp.exe");
    assert!(omp.with_file_name("cataly-omp").is_file());
    assert!(!hub.root.join("local/omp/omp.exe").exists());
    let codex = hub.root.join("local/Programs/OpenAI/Codex/bin/codex.exe");
    let stamp = || std::fs::metadata(&omp).unwrap().modified().unwrap();
    let original = stamp();
    let saved = std::fs::read_to_string(hub.config_path()).unwrap();
    assert!(!saved.contains("[voice]"));
    assert!(!codex.exists());
    let second = run();
    assert!(
        !second
            .iter()
            .any(|s| s.contains("Downloading and verifying"))
    );
    assert_eq!(original, stamp());
    assert!(!codex.exists());
    assert_eq!(std::fs::read_to_string(hub.config_path()).unwrap(), saved);
    for lines in [first, second] {
        assert_eq!(
            lines
                .iter()
                .filter(|l| matches!(question(l), Some(Prompt::CodexRequired { .. })))
                .count(),
            2
        );
        assert!(!lines.iter().any(|l| matches!(
            question(l),
            Some(
                Prompt::CodexSignIn(_)
                    | Prompt::Menu {
                        title: Title::AutoJoin,
                        ..
                    }
            )
        )));
    }
    stop_installed_hub(&hub);
}

#[cfg(feature = "voice")]
fn verify_codex_sign_in(hub: &TestHub, runtime: &Path) {
    let codex = hub.root.join("local/Programs/OpenAI/Codex/bin/codex.exe");
    assert!(!codex.exists(), "API voice must not install Codex");
    std::fs::create_dir_all(codex.parent().unwrap()).unwrap();
    let built = Command::new("rustc")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/codex_login.rs"))
        .args(["--edition=2024", "-o"])
        .arg(&codex)
        .output()
        .unwrap();
    assert!(built.status.success(), "{}", text(&built));
    let original = support::release::sha256(&std::fs::read(&codex).unwrap());
    let lines = run_wizard(hub, runtime, WizardAction::Codex("on"));
    assert!(
        lines
            .iter()
            .any(|l| matches!(question(l), Some(Prompt::CodexSignIn(_)))),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("\x1eN Codex CLI and ChatGPT voice sign-in verified"))
    );
    assert!(lines.iter().all(|l| !l.contains("fixture-account")));
    assert_eq!(
        support::release::sha256(&std::fs::read(&codex).unwrap()),
        original
    );
    assert!(lines.iter().all(|l| {
        !matches!(
            question(l),
            Some(
                Prompt::Secret(Credential::OpenAiKey | Credential::GeminiKey)
                    | Prompt::Field(Field::DailySpending)
            )
        )
    }));
    let login = lines
        .iter()
        .position(|l| l.contains("codex login") && l.contains("12 minutes a day"))
        .unwrap();
    assert!(lines[login].contains("auto-join on"));
    assert!(lines[login].contains("subscription quota"));
    let apply = lines
        .iter()
        .position(|l| matches!(question(l), Some(Prompt::Apply { .. })))
        .unwrap();
    assert!(login < apply);
}

#[test]
#[cfg(feature = "voice")]
fn native_voice_setup_requires_opt_in_and_keeps_separate_provider_keys() {
    let fake = FakeDiscord::start();
    fake.set_token(TEST_BOT_TOKEN);
    fake.join(GUILD, "Onboarding test server");
    fake.named("500000000000000010", "cataly", 0, GUILD);
    fake.named("500000000000000011", "cataly-ops", 0, GUILD);
    fake.named("500000000000000012", "Lounge", 2, GUILD);
    fake.forum("500000000000000013", "cataly-work", &[]);
    let hub = TestHub::new(&format!(
        "[update]\ncheck = false\n[discord]\napi_base = \"{}\"\n",
        fake.base()
    ));
    let runtime = install_for_wizard(&hub);
    let config = || {
        let text = std::fs::read_to_string(hub.config_path()).unwrap();
        assert!(!text.contains("test-voice-key"));
        text.parse::<toml::Table>().unwrap()
    };
    run_wizard(&hub, &runtime, WizardAction::Apply(""));
    assert!(!config().contains_key("voice"));
    run_wizard(&hub, &runtime, WizardAction::DeclineVoice);
    assert!(!config().contains_key("voice"));
    let secrets = hub.config_path().parent().unwrap().join("secrets");
    assert!(!secrets.join("voice-key-openai").exists());
    for (choice, provider) in [("OpenAI", "openai"), ("Gemini", "gemini")] {
        let lines = run_wizard(&hub, &runtime, WizardAction::Apply(choice));
        assert!(!lines.iter().any(|l| matches!(
            question(l),
            Some(Prompt::Menu {
                title: Title::AutoJoin,
                ..
            })
        )));
        let cost = lines
            .iter()
            .position(|l| l.contains("12 minutes and 0.75 USD a day"))
            .unwrap();
        let apply = lines
            .iter()
            .position(|l| matches!(question(l), Some(Prompt::Apply { .. })))
            .unwrap();
        assert!(cost < apply);
        assert!(lines.iter().any(|l| matches!(
            (provider, question(l)),
            ("openai", Some(Prompt::Secret(Credential::OpenAiKey)))
                | ("gemini", Some(Prompt::Secret(Credential::GeminiKey)))
        )));
        let voice = &config()["voice"];
        assert_eq!(voice["enabled"].as_bool(), Some(true));
        assert_eq!(voice["voice_channel"].as_str(), Some("500000000000000012"));
        assert_eq!(voice["text_channel"].as_str(), Some("500000000000000010"));
        assert_eq!(voice["daily_minutes"].as_integer(), Some(12));
        assert_eq!(voice["spending_cap_usd"].as_float(), Some(0.75));
        let key = Path::new(voice["key_file"].as_str().unwrap());
        assert!(key.ends_with(format!("voice-key-{provider}")));
        assert_eq!(
            std::fs::read_to_string(key).unwrap(),
            "test-voice-key-must-not-be-logged"
        );
    }
    let saved = config()["voice"].clone();
    assert_eq!(saved["provider"].as_str(), Some("gemini"));
    for action in [WizardAction::Apply(""), WizardAction::Codex("on")] {
        run_wizard(&hub, &runtime, action);
        assert_eq!(config()["voice"], saved);
    }
    verify_codex_sign_in(&hub, &runtime);
    let subscription = &config()["voice"];
    assert_eq!(subscription["provider"].as_str(), Some("codex"));
    assert_eq!(subscription["codex_auto_join"].as_bool(), Some(true));
    assert_eq!(subscription["daily_minutes"].as_integer(), Some(12));
    assert!(subscription.get("key_file").is_none());
    assert!(subscription.get("spending_cap_usd").is_none());
    let again = run_wizard(&hub, &runtime, WizardAction::Codex(""));
    assert!(
        !again
            .iter()
            .any(|l| matches!(question(l), Some(Prompt::CodexSignIn(_))))
    );
    assert!(
        again.iter().any(|l| l.contains("Auto-join is on")),
        "{again:?}"
    );
    assert_eq!(&config()["voice"], subscription);
    run_wizard(&hub, &runtime, WizardAction::Codex("off"));
    assert_eq!(config()["voice"]["codex_auto_join"].as_bool(), Some(false));
    assert_eq!(config()["voice"]["enabled"].as_bool(), Some(true));
    let lines = run_wizard(&hub, &runtime, WizardAction::Apply("Gemini"));
    assert!(!lines.iter().any(|l| matches!(
        question(l),
        Some(Prompt::Secret(
            Credential::OpenAiKey | Credential::GeminiKey
        ))
    )));
    assert_eq!(config()["voice"], saved);
    run_wizard(&hub, &runtime, WizardAction::Apply("Off"));
    assert_eq!(config()["voice"]["enabled"].as_bool(), Some(false));
    stop_installed_hub(&hub);
}

#[test]
fn native_onboarding_finds_stock_omp_outside_path_and_answers_in_the_home_channel() {
    use support::contract::{enabled, installed_omp};
    use support::discord::APP_OWNER;
    use support::model::{FakeModel, models_yml};

    const HOME: &str = "500000000000000010";
    if !enabled() {
        return;
    }
    let fake = FakeDiscord::start();
    fake.set_token(TEST_BOT_TOKEN);
    fake.join(GUILD, "Onboarding test server");
    fake.named(HOME, "cataly", 0, GUILD);
    fake.named("500000000000000011", "cataly-ops", 0, GUILD);
    fake.forum("500000000000000013", "cataly-work", &[]);
    let hub = TestHub::new(&format!(
        "[update]\ncheck = false\n[discord]\napi_base = \"{}\"\n",
        fake.base()
    ));
    let runtime = install_for_wizard(&hub);
    let model = FakeModel::start();
    let agent = hub.root.join("home/.omp/agent");
    std::fs::write(
        agent.join("models.yml"),
        models_yml(model.port, &["primary", "alternate"]),
    )
    .unwrap();
    // An existing OMP default must not silently bypass the account and model pickers.
    std::fs::write(
        agent.join("config.yml"),
        "startup:\n  setupWizard: false\nmodelRoles:\n  default: fake/alternate\n",
    )
    .unwrap();
    let dir = hub.root.join("local/omp");
    std::fs::create_dir(&dir).unwrap();
    let exe = dir.join("omp.exe");
    std::fs::copy(installed_omp(), &exe).unwrap();
    let before = std::fs::read(hub.config_path()).unwrap();
    let prepared = onboarding_step(&hub, &runtime, "--prepare-omp");
    assert!(prepared.lines().any(|line| line == "\x1eG omp-ready"));
    assert!(!prepared.contains("omp-download"));
    assert_eq!(std::fs::read(hub.config_path()).unwrap(), before);
    let bridge = agent.join("extensions/cataly.ts");
    let expected = std::fs::read(&bridge).unwrap();
    std::fs::remove_file(&bridge).unwrap();
    let lines = run_wizard(&hub, &runtime, WizardAction::Apply(""));
    assert_eq!(std::fs::read(&bridge).unwrap(), expected);
    assert!(!lines.iter().any(|s| matches!(
        question(s),
        Some(Prompt::Menu {
            title: Title::DownloadOmp,
            ..
        })
    )));
    assert!(lines.iter().any(|s| matches!(option_record(s), Some(Choice(Label::DefaultChat(model), _)) if model == "fake/alternate")), "{lines:?}");
    assert!(lines.iter().any(|s| matches!(option_record(s), Some(Choice(Label::Model, model)) if model == "fake/primary")), "{lines:?}");
    assert!(
        lines.iter().any(|s| matches!(
            question(s),
            Some(Prompt::Menu {
                title: Title::Model,
                selected: None
            })
        )),
        "{lines:?}"
    );
    verify_selected_model(&hub, &exe);
    assert!(!lines.iter().any(|s| matches!(
        option_record(s),
        Some(Choice(Label::Model, model) | Choice(Label::DefaultChat(model), _))
            if model == prompt::RECOMMENDED_CHAT
    )));
    let wait = Duration::from_secs(60);
    hub.until(wait, || {
        (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
    });
    let id = 910_000_000_000_000_001;
    fake.say(FakeDiscord::message(HOME, id, APP_OWNER, "hello"));
    let id = id.to_string();
    let reply = fake.wait(wait, |f| {
        f.bot_messages(HOME)
            .into_iter()
            .find(|m| m["message_reference"]["message_id"] == id)
    });
    let lead = hub.json(&["chat", "status", "--json"]);
    assert_eq!(
        reply["content"],
        support::discord::expected_reply(&lead, "ok")
    );
    // A new OMP transcript may not exist on disk until its first turn.
    verify_chat_recovery(&hub, &runtime, wait);
    verify_home_link(&hub, &runtime, HOME);
    stop_installed_hub(&hub);
}

fn verify_selected_model(hub: &TestHub, exe: &Path) {
    let saved: toml::Table = std::fs::read_to_string(hub.config_path())
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(Path::new(saved["omp"]["path"].as_str().unwrap()), exe);
    assert_eq!(saved["cataly"]["model"].as_str(), Some("fake/primary"));
    assert!(
        saved
            .get("work")
            .and_then(|work| work.get("model"))
            .is_none()
    );
}

fn verify_home_link(hub: &TestHub, runtime: &Path, channel: &str) {
    let reopened = hub
        .sandboxed(runtime)
        .env("CATALY_RELEASE_KEY", key_hex())
        .env("CATALY_SETUP_HOME_LINK", "1")
        .env("PATH", "")
        .args(["--internal-windows-onboarding", "--diagnose"])
        .creation_flags(NO_WINDOW)
        .output()
        .unwrap();
    assert!(reopened.status.success(), "{}", text(&reopened));
    let home = format!("\x1eH {GUILD}/{channel}");
    assert!(
        String::from_utf8(reopened.stdout)
            .unwrap()
            .lines()
            .any(|line| line == home)
    );
}

fn verify_chat_recovery(hub: &TestHub, runtime: &Path, wait: Duration) {
    let chat = || hub.json(&["chat", "status", "--json"]);
    let diagnose = || doctor(hub, runtime, "--diagnose");
    hub.until(wait, || (diagnose() == "ready").then_some(()));
    let original = chat();
    let session = original["session"]["session_id"].as_str().unwrap();
    let stopped = hub.cli(&["chat", "stop"]);
    assert!(stopped.status.success(), "{}", text(&stopped));
    hub.until(wait, || (diagnose() == "chat-off").then_some(()));
    assert_eq!(chat()["phase"], "stopped");
    assert_eq!(doctor(hub, runtime, "--recover"), "ready");
    assert_eq!(chat()["session"]["session_id"], session);
}

#[test]
fn closing_the_native_wizard_during_the_discord_invite_does_not_start_a_hub() {
    let fake = FakeDiscord::start();
    fake.set_token(TEST_BOT_TOKEN);
    fake.set_app_flags(0);
    let hub = TestHub::new(&format!("[discord]\napi_base = \"{}\"\n", fake.base()));
    let runtime = install_for_wizard(&hub);
    let output = run_wizard(&hub, &runtime, WizardAction::StopAtInvite);
    assert!(
        output
            .iter()
            .any(|line| line.starts_with("\x1eL https://discord.com/oauth2/"))
    );
    assert!(
        !output
            .iter()
            .any(|line| line.starts_with("\x1eD ") || line.starts_with("\x1eH "))
    );
    assert!(
        !hub.config_path()
            .parent()
            .unwrap()
            .join("secrets/discord-token")
            .exists()
    );
    assert_eq!(fake.calls("PATCH", "/applications/@me").len(), 0);
    assert!(
        hub.try_request(r#"{"v":1,"id":1,"method":"status"}"#)
            .is_none()
    );
}

#[test]
#[cfg(debug_assertions)]
fn a_crash_between_activation_and_extension_publication_repairs_from_the_signed_version() {
    let i = Install::new();
    let interrupted = i
        .install()
        .env("CATALY_FAULT", "install-windows-current")
        .output()
        .unwrap();
    assert!(!interrupted.status.success());
    assert_eq!(
        std::fs::read(i.root().join("current")).unwrap(),
        V1.as_bytes()
    );
    assert!(i.facade().is_file());
    assert!(!i.bridge().exists(), "publication not yet reached");

    let inspected = i.installed(&["status", "--install", "--json"]);
    assert!(inspected.status.success(), "{}", text(&inspected));
    let installation: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(installation["current"]["version"], V1);
    assert_eq!(std::fs::read(i.bridge()).unwrap(), i.extension);
    assert!(
        !i.dir.join("state/cataly").exists(),
        "install must not start the hub"
    );

    let report = i.installed(&["version", "--json"]);
    assert!(report.status.success(), "{}", text(&report));
    let version: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(version["version"], V1);
    assert_eq!(version["target"], "windows-x64");
}

#[test]
fn windows_install_preserves_an_empty_current_folder_only_after_verification() {
    let i = Install::new();
    let current = i.root().join("current");
    std::fs::create_dir_all(&current).unwrap();
    let unrelated = i.root().join("my-files");
    std::fs::write(&unrelated, b"keep").unwrap();
    let refused = i.install().output().unwrap();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert!(!i.root().join("cataly-install").exists());
    assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep");
    assert!(current.is_dir());
    std::fs::remove_file(unrelated).unwrap();

    let asset = i.signed.join(format!("cataly-{V1}.ts"));
    std::fs::write(&asset, b"tampered").unwrap();
    let refused = i.install().output().unwrap();
    assert!(
        text(&refused).contains("does not match"),
        "{}",
        text(&refused)
    );
    assert!(current.is_dir());
    assert!(!i.bridge().exists());
    std::fs::write(asset, &i.extension).unwrap();
    let installed = i.install().output().unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    assert_eq!(std::fs::read(current).unwrap(), V1.as_bytes());
    assert_eq!(std::fs::read(i.bridge()).unwrap(), i.extension);
    let saved = saved_current(&i);
    assert!(std::fs::read_dir(saved).unwrap().next().is_none());
}

fn saved_current(i: &Install) -> PathBuf {
    std::fs::read_dir(i.dir.join("local"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("Cataly-current-backup-")
        })
        .unwrap()
}

#[test]
fn same_release_repairs_current_and_the_missing_bridge_without_resetting_owner_data() {
    let i = Install::new();
    let installed = i.install().output().unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    let data = i.dir.join("local/CatalyData");
    std::fs::create_dir_all(data.join("secrets")).unwrap();
    std::fs::write(data.join("config.toml"), b"# my config").unwrap();
    std::fs::write(data.join("secrets/token"), b"my token").unwrap();
    let current = i.root().join("current");
    std::fs::remove_file(&current).unwrap();
    std::fs::remove_file(i.bridge()).unwrap();
    std::fs::create_dir(&current).unwrap();
    let version = i.root().join("versions").join(V1);
    std::fs::copy(version.join("cataly.exe"), current.join("cataly.exe")).unwrap();
    std::fs::write(current.join("cataly.ts"), b"mine").unwrap();
    std::fs::remove_file(version.join("cataly.ts")).unwrap();
    let refused = i.install().output().unwrap();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert!(text(&refused).contains("move only"));
    assert_eq!(std::fs::read(current.join("cataly.ts")).unwrap(), b"mine");
    assert!(!version.join("cataly.ts").exists());
    assert!(!i.bridge().exists());

    std::fs::write(current.join("cataly.ts"), &i.extension).unwrap();
    let repaired = i.install().output().unwrap();
    assert!(repaired.status.success(), "{}", text(&repaired));
    assert_eq!(std::fs::read(&current).unwrap(), V1.as_bytes());
    assert_eq!(std::fs::read(i.bridge()).unwrap(), i.extension);
    assert_eq!(
        std::fs::read(version.join("cataly.ts")).unwrap(),
        i.extension
    );
    let saved = saved_current(&i);
    assert!(saved.join("cataly.exe").is_file());
    assert_eq!(std::fs::read(saved.join("cataly.ts")).unwrap(), i.extension);
    assert_eq!(
        std::fs::read(data.join("config.toml")).unwrap(),
        b"# my config"
    );
    assert_eq!(
        std::fs::read(data.join("secrets/token")).unwrap(),
        b"my token"
    );

    // With a healthy pointer the wizard instead runs the same signed release via -Update.
    std::fs::remove_file(i.bridge()).unwrap();
    let updated = i.update();
    assert!(updated.status.success(), "{}", text(&updated));
    assert_eq!(std::fs::read(i.bridge()).unwrap(), i.extension);
}

#[test]
fn same_release_repairs_only_damaged_files_and_keeps_the_running_image() {
    use std::os::windows::fs::OpenOptionsExt as _;

    let i = Install::new();
    let installed = i.install().output().unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    let version = i.root().join("versions").join(V1);
    let exe = version.join("cataly.exe");
    let extension = version.join("cataly.ts");
    let current = i.root().join("current");
    let receipt = i.root().join(format!("records/{V1}.json"));
    let before = std::fs::read(&receipt).unwrap();
    let notes = version.join("notes");
    std::fs::write(&notes, b"keep").unwrap();

    // A live binary permits reads but need not allow deletion or replacement.
    let running = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&exe)
        .unwrap();
    std::fs::remove_file(&extension).unwrap();
    let repaired = i.update();
    assert!(repaired.status.success(), "{}", text(&repaired));
    assert_eq!(std::fs::read(&extension).unwrap(), i.extension);
    drop(running);

    std::fs::remove_file(&exe).unwrap();
    std::fs::write(&extension, b"truncated").unwrap();
    let repaired = i.update();
    assert!(repaired.status.success(), "{}", text(&repaired));
    assert_eq!(std::fs::read(&extension).unwrap(), i.extension);
    let report = i.installed(&["version", "--json"]);
    assert!(report.status.success(), "{}", text(&report));

    // A missing pointer must not be restored until both retained files are usable.
    std::fs::remove_file(&current).unwrap();
    std::fs::write(&exe, b"broken").unwrap();
    let locked = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&exe)
        .unwrap();
    let refused = i.install().output().unwrap();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert!(!current.exists());
    assert_eq!(std::fs::read(&exe).unwrap(), b"broken");
    drop(locked);
    let repaired = i.install().output().unwrap();
    assert!(repaired.status.success(), "{}", text(&repaired));
    let report = i.installed(&["version", "--json"]);
    assert!(report.status.success(), "{}", text(&report));
    assert_eq!(std::fs::read(current).unwrap(), V1.as_bytes());
    assert_eq!(std::fs::read(receipt).unwrap(), before);
    assert_eq!(std::fs::read(notes).unwrap(), b"keep");
    assert_eq!(std::fs::read(i.bridge()).unwrap(), i.extension);
}

fn make_junction(parent: &Path, name: &str, target: &Path) {
    let junction = Command::new("cmd.exe")
        .args(["/D", "/C", "mklink", "/J", name])
        .arg(target)
        .current_dir(parent)
        .output()
        .unwrap();
    assert!(junction.status.success(), "{junction:?}");
}

#[test]
fn same_release_refuses_links_and_conflicting_signed_payloads() {
    let i = Install::new();
    let installed = i.install().output().unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    let versions = i.root().join("versions");
    let version = versions.join(V1);
    let exe = version.join("cataly.exe");
    let extension = version.join("cataly.ts");
    let current = i.root().join("current");
    let owner = i.dir.join("owner");
    std::fs::write(&exe, b"not the release").unwrap();
    std::fs::hard_link(&exe, &owner).unwrap();
    std::fs::remove_file(&extension).unwrap();
    let refused = i.update();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert!(!extension.exists());
    assert_eq!(std::fs::read(&owner).unwrap(), b"not the release");
    std::fs::remove_file(&owner).unwrap();

    let saved = i.root().join("saved");
    std::fs::rename(&version, &saved).unwrap();
    make_junction(&versions, V1, &saved);
    let refused = i.update();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert!(std::fs::read_link(&version).is_ok());
    assert!(!saved.join("cataly.ts").exists());
    std::fs::remove_dir(&version).unwrap();
    std::fs::rename(&saved, &version).unwrap();

    // Even a valid signature does not authorize substituting different bytes at this version.
    std::fs::write(i.signed.join(format!("cataly-{V1}.ts")), b"other").unwrap();
    sign_folder(&i.signed, SEED);
    let refused = i.update();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert_eq!(std::fs::read(current).unwrap(), V1.as_bytes());
    assert_eq!(std::fs::read(exe).unwrap(), b"not the release");
    assert!(!extension.exists());
    assert_eq!(std::fs::read(i.bridge()).unwrap(), i.extension);
}

#[test]
fn same_release_repair_cannot_downgrade_a_newer_selection_even_without_the_pointer() {
    let i = Install::new();
    let installed = i.install().output().unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    let current = i.root().join("current");
    let versions = i.root().join("versions");
    let records = i.root().join("records");
    let newer = support::release::bump(V1, 1);
    let original = records.join(format!("{V1}.json"));
    let receipt = records.join(format!("{newer}.json"));
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&original).unwrap()).unwrap();
    record["version"] = newer.clone().into();
    let bytes = serde_json::to_vec(&record).unwrap();
    std::fs::rename(original, &receipt).unwrap();
    std::fs::write(&receipt, &bytes).unwrap();
    std::fs::rename(versions.join(V1), versions.join(&newer)).unwrap();
    std::fs::write(&current, &newer).unwrap();

    let refused = i.update();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert_eq!(std::fs::read(&current).unwrap(), newer.as_bytes());
    std::fs::remove_file(&current).unwrap();
    let refused = i.install().output().unwrap();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert!(!current.exists());
    assert!(!versions.join(V1).exists());
    assert!(versions.join(newer).join("cataly.exe").is_file());
    assert_eq!(std::fs::read(receipt).unwrap(), bytes);
}

#[test]
#[cfg(debug_assertions)]
fn crash_after_current_backup_resumes_repair_instead_of_first_install() {
    let i = Install::new();
    let installed = i.install().output().unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    let current = i.root().join("current");
    std::fs::remove_file(&current).unwrap();
    std::fs::create_dir(&current).unwrap();
    let interrupted = i
        .install()
        .env("CATALY_FAULT", "install-windows-current-backed-up")
        .output()
        .unwrap();
    assert!(!interrupted.status.success());
    let backup = saved_current(&i);
    assert!(backup.is_dir() && !current.exists());
    // A fresh install would reach switch() and publish a new activation. Repair must
    // recover the verified previous selection and use the same-release path instead.
    let repaired = i
        .install()
        .env("CATALY_FAULT", "install-windows-current")
        .output()
        .unwrap();
    assert!(repaired.status.success(), "{}", text(&repaired));
    assert_eq!(std::fs::read(current).unwrap(), V1.as_bytes());
    assert!(backup.is_dir());
    assert_eq!(std::fs::read(i.bridge()).unwrap(), i.extension);
}

#[test]
fn windows_install_does_not_move_an_unrelated_current_folder_or_junction() {
    let i = Install::new();
    let installed = i.install().output().unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    let current = i.root().join("current");
    std::fs::remove_file(&current).unwrap();
    std::fs::create_dir(&current).unwrap();
    let owner_file = current.join("notes");
    std::fs::write(&owner_file, b"keep").unwrap();
    let refused = i.install().output().unwrap();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert!(text(&refused).contains("move only"));
    assert_eq!(std::fs::read(owner_file).unwrap(), b"keep");

    let target = i.dir.join("empty");
    std::fs::create_dir(&target).unwrap();
    std::fs::rename(&current, i.dir.join("saved")).unwrap();
    make_junction(&i.root(), "current", &target);
    let refused = i.install().output().unwrap();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert!(text(&refused).contains("reparse"), "{}", text(&refused));
    assert!(std::fs::read_link(&current).is_ok());
    assert!(std::fs::read_dir(target).unwrap().next().is_none());
    assert_eq!(std::fs::read(i.bridge()).unwrap(), i.extension);
    std::fs::remove_dir(current).unwrap();
}

#[test]
fn windows_bootstrap_refuses_altered_assets_and_uninstall_preserves_owner_files() {
    let i = Install::new();
    let asset = i.signed.join(format!("cataly-{V1}.ts"));
    std::fs::write(&asset, b"modified signed asset").unwrap();
    let rejected = i.install().output().unwrap();
    assert!(!rejected.status.success());
    assert!(
        text(&rejected).contains("does not match"),
        "{}",
        text(&rejected)
    );
    assert!(!i.facade().exists());
    assert!(!i.bridge().exists());

    std::fs::write(&asset, &i.extension).unwrap();
    let installed = i.install().output().unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    let config = i.dir.join("config/cataly/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, b"# my settings").unwrap();
    let state = i.dir.join("state/cataly/owner.txt");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    std::fs::write(&state, b"my state").unwrap();
    std::fs::write(i.bridge(), b"my replacement extension").unwrap();
    let removed = i.installed(&["uninstall"]);
    assert!(removed.status.success(), "{}", text(&removed));
    let local = i.dir.join("local");
    let pending = || {
        i.root().exists()
            || std::fs::read_dir(&local).unwrap().flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".cataly-retired-")
            })
    };
    let until = Instant::now() + Duration::from_secs(10);
    while pending() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !pending(),
        "uninstaller did not remove {}",
        i.root().display()
    );
    assert_eq!(std::fs::read(config).unwrap(), b"# my settings");
    assert_eq!(std::fs::read(state).unwrap(), b"my state");
    assert_eq!(
        std::fs::read(i.bridge()).unwrap(),
        b"my replacement extension"
    );
}
