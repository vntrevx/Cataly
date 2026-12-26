//! Signed installation's private Windows Setup protocol. Configuration still runs through `setup`;
//! the GUI is an input/display surface, not a second owner-authorization or Discord implementation.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use super::args::{Invocation, parse};
use super::client::Client;
use super::install::{block_on, register_onboarding_startup, start_onboarding_hub};
use super::setup::prompt::{Choice, Label, Prompt, Title};
use super::{Failure, exit, out, owner_only, setup};
use crate::config;
#[cfg(any(feature = "ops", feature = "voice"))]
use crate::config::Config;
use crate::jobs::owner::health::token_path;
use crate::sys::paths::Paths;

mod doctor;
mod owned_omp;
pub(super) mod prerequisite;

pub(super) fn entry(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let mode = args.next();
    let prefix = match args.next() {
        Some(flag)
            if mode.as_deref() == Some(OsStr::new("--prepare-omp")) && flag == "--prefix" =>
        {
            let Some(path) = args.next() else {
                return ExitCode::from(exit::USAGE);
            };
            Some(PathBuf::from(path))
        }
        Some(_) => return ExitCode::from(exit::USAGE),
        None => None,
    };
    if args.next().is_some() {
        return ExitCode::from(exit::USAGE);
    }
    out::enable_wizard();
    let result = match mode.as_deref() {
        None => run(false),
        Some(flag) if flag == OsStr::new("--start-at-sign-in") => run(true),
        Some(flag) if flag == OsStr::new("--prepare-omp") => {
            prerequisite::prepare(prefix.as_deref())
        }
        Some(flag) if flag == OsStr::new("--register-setup") => register_setup(false),
        Some(flag) if flag == OsStr::new("--register-setup-with-path-repair") => {
            register_setup(true)
        }
        Some(flag) if flag == OsStr::new("--diagnose") => doctor::run(false),
        Some(flag) if flag == OsStr::new("--recover") => doctor::run(true),
        _ => return ExitCode::from(exit::USAGE),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let (code, message) = match error {
                Failure::Status(code, message) => (code, message),
                Failure::Usage(message) | Failure::Refused(message) => (exit::FAILED, message),
                Failure::Client(error) => (exit::FAILED, error.to_string()),
            };
            out::error_line(&crate::sys::secrets::mask(&message));
            ExitCode::from(code)
        }
    }
}

fn register_setup(repair_path: bool) -> Result<(), Failure> {
    let paths = Paths::from_env().map_err(|err| Failure::Refused(err.to_string()))?;
    owner_only(&paths)?;
    crate::sys::install::register_setup(repair_path).map_err(Failure::Refused)
}

fn frame(kind: char, text: &str) -> Result<(), Failure> {
    out::wizard_frame(kind, text)
        .map_err(|err| Failure::Refused(format!("The setup window was disconnected: {err}")))
}

fn local_program(relative: &str) -> Result<PathBuf, Failure> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|base| base.is_absolute())
        .map(|base| base.join(relative))
        .ok_or_else(|| Failure::Refused("Cannot locate your Windows application folder.".into()))
}

fn wait_for<T>(
    input: &setup::Terminal,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, Failure> {
    block_on(async {
        tokio::select! {
            biased;
            () = input.wait_for_wizard_close() => Err(Failure::Refused("Setup was stopped.".into())),
            result = work => result.map_err(Failure::Refused),
        }
    })
}

enum OmpSetup<'a> {
    Wizard(&'a setup::Terminal),
    Prepare { upgrade: bool },
}

impl OmpSetup<'_> {
    fn approve(&self, title: Title, question: &str) -> Result<bool, Failure> {
        let Self::Wizard(input) = self else {
            // -PrepareOmp authorizes a download, never a config change.
            return Ok(true);
        };
        out::line(question);
        match input
            .menu(
                title,
                Some(0),
                &[Choice(Label::UseOmp, "yes"), Choice(Label::SkipOmp, "skip")],
                question,
            )
            .as_deref()
        {
            Some("yes") => Ok(true),
            Some("skip") => Ok(false),
            _ => Err(Failure::Refused("OMP setup cancelled.".into())),
        }
    }

    fn run<T>(&self, work: impl Future<Output = Result<T, String>>) -> Result<T, Failure> {
        match self {
            Self::Wizard(input) => wait_for(input, work),
            Self::Prepare { .. } => block_on(work).map_err(Failure::Refused),
        }
    }

    fn check(&self, exe: &Path) -> Result<Option<String>, Failure> {
        // Never forward an unknown program's stdout to Setup.
        if matches!(self, Self::Wizard(_)) {
            out::line("Checking the OMP version…");
        }
        self.run(async { Ok(omp_problem(crate::omp::probe::version(exe).await.ok())) })
    }
}

fn omp_problem(version: Option<crate::omp::Version>) -> Option<String> {
    use crate::omp::MINIMUM;

    match version {
        Some(v) if v >= MINIMUM => None,
        Some(v) => Some(format!("OMP {v} is below the minimum {MINIMUM}.")),
        None => Some(format!(
            "Cannot verify OMP. Chat needs OMP {MINIMUM} or newer."
        )),
    }
}

const OMP_DIGEST: &str = "691bdc9e554988fdaa74b6337c2f3d7873742452505c7c18a799e71667b3f4a3";
const OMP_SIZE: u64 = 330_727_168;

pub(super) fn remove_owned_omp() -> Result<(), String> {
    let tools = local_program("CatalyTools").map_err(|_| "Cannot locate Cataly’s tools.")?;
    owned_omp::remove(&tools, OMP_DIGEST, OMP_SIZE)
        .map_err(|err| format!("Cannot remove Cataly’s OMP download: {err}"))
}

pub(super) fn prepare_omp(
    input: &setup::Terminal,
    setting: &str,
    resolved: Option<PathBuf>,
) -> Result<Option<PathBuf>, Failure> {
    select_omp(&OmpSetup::Wizard(input), setting, resolved)
}

fn select_omp(
    mode: &OmpSetup<'_>,
    setting: &str,
    resolved: Option<PathBuf>,
) -> Result<Option<PathBuf>, Failure> {
    // The running installer and hub do not inherit a recent user PATH change.
    let local = local_program(r"omp\omp.exe")?;
    let configured = resolved.is_some();
    let candidate = if let Some(path) = resolved {
        Some(path)
    } else if local.is_file() {
        if !setting.eq_ignore_ascii_case("omp")
            && Path::new(setting) != local
            && !mode.approve(
                Title::LocalOmp,
                "Use local OMP? The configured program is missing. Check the existing Windows installation instead?",
            )?
        {
            return Ok(None);
        }
        Some(local.clone())
    } else {
        None
    };

    let problem = if let Some(path) = &candidate {
        let Some(reason) = mode.check(path)? else {
            return Ok(candidate);
        };
        if configured && matches!(mode, OmpSetup::Prepare { upgrade: true }) {
            // Activation must probe this exact setting again. The installed wizard can
            // offer the verified copy (or download one) and save it only on Apply.
            return Err(Failure::Status(
                exit::HELD,
                format!(
                    "Select a compatible OMP in connection setup. {reason} Choose the verified OMP, apply the settings, then retry Install / Update. Or update the configured OMP first. No settings were changed."
                ),
            ));
        }
        reason
    } else {
        "No usable OMP was found.".to_owned()
    };

    // Preflight cannot change the config. Rediscover its download (or a repair) and let
    // Apply save the absolute path. The version probe authenticates every managed copy.
    let tools = local_program("CatalyTools")?;
    let managed = tools.join(owned_omp::FOLDER).join("omp.exe");
    let copies = owned_omp::copies(&tools).map_err(|err| Failure::Refused(err.to_string()))?;
    for path in copies {
        if candidate.as_ref() == Some(&path) || !path.is_file() || mode.check(&path)?.is_some() {
            continue;
        }
        if candidate.is_none()
            && (setting.eq_ignore_ascii_case("omp") || Path::new(setting) == path)
        {
            return Ok(Some(path));
        }
        let question =
            format!("Use local OMP? {problem} Use Cataly’s verified OMP 19.6.0 instead?");
        return Ok(mode.approve(Title::LocalOmp, &question)?.then_some(path));
    }
    let free = owned_omp::available(&managed);
    if candidate.is_none() && free {
        return install_omp(
            mode,
            "Install OMP? Chat requires OMP. Download and verify OMP 19.6.0 for Cataly (331 MB)?",
            managed,
        );
    }
    let destination = if free {
        managed
    } else {
        // Preserve even a damaged copy and its receipt.
        tools
            .join(format!(
                "{}-{}",
                owned_omp::FOLDER,
                crate::sys::unique_stem()
            ))
            .join("omp.exe")
    };
    install_omp(
        mode,
        &format!(
            "Repair OMP? {problem} Download and verify OMP 19.6.0 (331 MB) for Cataly without replacing your OMP?"
        ),
        destination,
    )
}

fn install_omp(
    mode: &OmpSetup<'_>,
    question: &str,
    exe: PathBuf,
) -> Result<Option<PathBuf>, Failure> {
    if !mode.approve(Title::DownloadOmp, question)? {
        return Ok(None);
    }
    out::line("Downloading and verifying OMP for Windows…");
    mode.run(prerequisite::download(&exe))?;
    if let Some(problem) = mode.check(&exe)? {
        return Err(Failure::Refused(format!(
            "{problem} Choose Retry to repair OMP or continue without chat."
        )));
    }
    out::line("Using OMP from your Windows application folder.");
    Ok(Some(exe))
}

#[test]
fn setup_rejects_unreadable_and_old_omp_but_accepts_the_hub_minimum() {
    use crate::omp::{MINIMUM, Version};

    let old = omp_problem(Some(Version(18, 22, 0))).unwrap();
    assert!(old.contains("18.22.0") && old.contains(&MINIMUM.to_string()));
    assert!(omp_problem(None).is_some());
    assert_eq!(omp_problem(Some(MINIMUM)), None);
    assert_eq!(omp_problem(Some(Version(19, 7, 0))), None);
}

async fn claude_code(input: &setup::Terminal) -> Result<String, String> {
    let mut answer = input.wizard_answer().await.ok_or("Setup was stopped.")?;
    let prefix = "code:";
    if !answer.strip_prefix(prefix).is_some_and(|code| {
        !code.trim().is_empty() && code.len() <= 4096 && !code.chars().any(char::is_control)
    }) {
        return Err("Claude sign-in needs the code or redirect URL from your browser.".into());
    }
    answer.drain(..prefix.len());
    Ok(answer)
}

/// The callback may finish while a pasted code is in flight. Close the secret field and
/// consume any racing code before the next prompt can interpret it as a model or token.
async fn finish_claude(input: &setup::Terminal) -> Result<(), String> {
    const CONTINUE: &str = "continue";
    out::wizard_record('Q', &Prompt::ClaudeComplete(CONTINUE)).map_err(|_| "Setup was stopped.")?;
    let ack = tokio::time::timeout(Duration::from_secs(15), async {
        let answer = input.wizard_answer().await?;
        if answer.starts_with("code:") {
            input.wizard_answer().await
        } else {
            Some(answer)
        }
    })
    .await;
    if !matches!(ack, Ok(Some(answer)) if answer == CONTINUE) {
        return Err("Setup lost the Claude sign-in window. Choose Retry.".into());
    }
    Ok(())
}

pub(super) fn login_chat(
    input: &setup::Terminal,
    omp: &Path,
    account: setup::ChatAccount,
) -> Result<Vec<String>, Failure> {
    out::line(&format!(
        "Finish signing in to {} for chat in your browser. Keep Setup open.",
        account.name()
    ));
    wait_for(input, async {
        if account == setup::ChatAccount::Claude {
            out::wizard_record('Q', &Prompt::<&str>::ClaudeCode)
                .map_err(|_| "Setup was stopped.")?;
        }
        super::windows_chat::sign_in(omp, account, claude_code(input)).await?;
        if account == setup::ChatAccount::Claude {
            finish_claude(input).await?;
        }
        out::line("Checking available chat models…");
        Ok(crate::omp::usage::chat_models(omp).await)
    })
}

#[cfg(feature = "voice")]
pub(super) fn prepare_codex(input: &setup::Terminal) -> Result<bool, Failure> {
    use crate::host::voice;

    out::line("Checking Codex CLI and ChatGPT voice sign-in…");
    loop {
        match voice::codex_installed() {
            Ok(true) => break,
            Ok(false) => out::line("Codex CLI was not found for this Windows account."),
            Err(reason) => out::line(&reason),
        }
        match input.ask(Prompt::CodexRequired { retry: "retry", skip: "skip" }, "Codex CLI required: Install or repair Codex yourself, then check again. Skip to keep your current voice settings.").as_deref() {
            Some("retry") => {}
            Some("skip") => return Ok(false),
            _ => return Err(Failure::Refused("Voice setup cancelled.".into())),
        }
    }
    out::line("Using your existing Codex CLI.");
    if !wait_for(input, voice::codex_signed_in())? {
        input.ask(Prompt::CodexSignIn(""), "Codex sign-in: Sign in to ChatGPT for voice in your browser. OMP chat uses a separate login.")
            .ok_or_else(|| Failure::Refused("Voice sign-in cancelled.".into()))?;
        out::line("Finish signing in to ChatGPT in your browser. Keep Setup open.");
        wait_for(input, voice::codex_sign_in())?;
    }
    out::line("Codex CLI and ChatGPT voice sign-in verified.");
    Ok(true)
}

fn run(sign_in: bool) -> Result<(), Failure> {
    let paths = Paths::from_env().map_err(|err| Failure::Refused(err.to_string()))?;
    owner_only(&paths)?;
    crate::omp::extension::check_for_start().map_err(|why| {
        Failure::Refused(format!(
            "Could not verify the OMP connection. Choose Install / Update to repair Cataly. {why}"
        ))
    })?;
    let Invocation::Run(parsed) = parse(vec!["setup".to_string()]).map_err(Failure::Usage)? else {
        return Err(Failure::Usage("Invalid Windows setup request.".into()));
    };
    let input = setup::Terminal::wizard();
    if !setup::run_setup(&parsed, &paths, false, Some(&input))? {
        return Err(Failure::Refused(
            "Settings were not applied. Choose Retry when you are ready.".into(),
        ));
    }
    block_on(async {
        tokio::select! {
            biased;
            () = input.wait_for_wizard_close() => {
                Err(Failure::Refused("Discord setup was stopped.".into()))
            }
            result = finish(&paths, sign_in, &input) => result,
        }
    })
}

async fn finish(paths: &Paths, sign_in: bool, input: &setup::Terminal) -> Result<(), Failure> {
    let saved = config::file::snapshot(&paths.config_file).map_err(Failure::Refused)?;
    let bytes = saved.bytes.as_deref().ok_or_else(|| {
        Failure::Refused("Cataly's settings were removed during setup. Select Retry.".into())
    })?;
    let text = std::str::from_utf8(bytes).map_err(|err| Failure::Refused(err.to_string()))?;
    let cfg = config::parse(text).map_err(|err| Failure::Refused(config::describe(&err)))?;
    out::line("Starting Cataly in the background…");
    start_onboarding_hub(paths, cfg.hub.language, &saved.digest())
        .await
        .map_err(Failure::Refused)?;
    if sign_in {
        match register_onboarding_startup(paths, &cfg) {
            Ok(layout) => {
                out::line("Cataly will start when you sign in to Windows.");
                if let Err(error) = super::install::supervise_onboarding_hub(&layout) {
                    out::line(&crate::sys::secrets::mask(&error));
                    frame(
                        'N',
                        "Start at sign-in is enabled. The current hub is not monitored. Sign out and back in to start the installed version with crash recovery.",
                    )?;
                }
            }
            Err(error) => {
                out::line(&crate::sys::secrets::mask(&error));
                frame(
                    'N',
                    "Windows did not enable start at sign-in. You can try again in Cataly Setup.",
                )?;
            }
        }
    }
    let (kind, destination) = match cfg.discord.home() {
        None => {
            return frame(
                'W',
                "Cataly is running. No Discord home channel is configured.",
            );
        }
        #[cfg(feature = "ops")]
        Some(_) => {
            out::line("Checking that the status panel was posted in Discord…");
            ('D', check_panel(paths, &cfg).await)
        }
        #[cfg(not(feature = "ops"))]
        Some(home) => (
            'H',
            cfg.discord
                .guild
                .map(|guild| format!("https://discord.com/channels/{guild}/{home}"))
                .ok_or("No Discord server is configured."),
        ),
    };
    doctor::completion(paths, &cfg, input).await?;
    #[cfg(feature = "voice")]
    check_voice(paths, &cfg).await?;
    match destination {
        Ok(url) => frame(kind, &url),
        Err(reason) => frame(
            'W',
            &crate::sys::secrets::mask(&format!("Cataly is running. {reason}")),
        ),
    }
}

#[cfg(feature = "voice")]
async fn check_voice(paths: &Paths, cfg: &Config) -> Result<(), Failure> {
    use crate::config::voice::VoiceConfig;
    use crate::proto::method;
    use serde_json::json;

    let on = match &cfg.voice {
        VoiceConfig::Off => return Ok(()),
        VoiceConfig::Refused(_) => {
            return frame(
                'N',
                "Voice is disabled. Review the channel and provider in Setup.",
            );
        }
        VoiceConfig::On(on) => on,
    };
    let status = Client::connect(&paths.socket).and_then(|mut client| {
        client.call(
            method::STATUS,
            json!({"area": "voice"}),
            Duration::from_secs(3),
        )
    });
    let provider = on.settings.provider.name();
    let codex = on.settings.provider == cataly_voice::Provider::Codex;
    if codex {
        if !matches!(crate::host::voice::codex_signed_in().await, Ok(true)) {
            return frame(
                'N',
                "Codex voice not confirmed. Install Codex CLI separately and select Codex subscription in Setup to check your login.",
            );
        }
        frame(
            'N',
            "Codex CLI and ChatGPT voice sign-in verified. No test call was placed.",
        )?;
    }
    let ready = status.is_ok_and(|s| {
        s.get("provider").is_some_and(|value| value == provider)
            && s.get("gateway").is_some_and(|value| value == true)
            && s.get("held").is_some_and(serde_json::Value::is_null)
            && s.get("ledger_error").is_none()
            && matches!(
                s.get("state").and_then(serde_json::Value::as_str),
                Some("waiting" | "running")
            )
            && (!codex
                || s.get("codex_auto_join")
                    .is_some_and(|value| value == on.codex_auto_join))
    });
    let notice = if !ready {
        "Voice not confirmed. Check the Discord connection, voice permissions and provider in Setup."
    } else if !codex {
        "Discord voice connected. Provider key loaded locally; no billable API test was made."
    } else if on.codex_auto_join {
        "Discord voice connected. Auto-join is on when you are alone in the selected channel."
    } else {
        "Discord voice connected. Auto-join is off. Use /voice start in Discord."
    };
    frame('N', notice)
}

#[cfg(feature = "ops")]
async fn check_panel(paths: &Paths, cfg: &Config) -> Result<String, String> {
    use crate::config::Destination;
    use crate::jobs::ops::recovery::find_panel;
    use crate::lanes::board::Found;
    use crate::relay::discord::{API, Rest, Snowflake};
    use crate::relay::http::Base;
    use crate::sys::fs::read_private;
    let Some(Destination::Discord { channel }) = cfg
        .ops
        .destination
        .as_deref()
        .and_then(|name| cfg.destination(name))
    else {
        return Err("No Discord status room is configured.".into());
    };
    let path = token_path(cfg, &paths.config_file);
    let token = read_private(&path, 4096)
        .map_err(|err| err.to_string())?
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .filter(|token| !token.trim().is_empty())
        .ok_or("The Discord bot token was not saved or could not be read.")?;
    let base = cfg
        .discord
        .api_base
        .clone()
        .map_or_else(|| Base::parse(API), Ok)?;
    let rest = Rest::new(base, token.trim(), cfg.discord.guild)?;
    let channel = rest.resolve(&channel).await?;
    let room = rest
        .channel(channel)
        .await
        .map_err(|error| error.to_string())?;
    let guild = room
        .get("guild_id")
        .and_then(serde_json::Value::as_str)
        .and_then(Snowflake::parse)
        .ok_or("Discord did not identify the server for the status room.")?;
    let wait = tokio::time::timeout(Duration::from_secs(35), async {
        let mut before = None;
        loop {
            match find_panel(&rest, channel, before).await? {
                Found::Message(message) => {
                    return Ok::<_, String>(format!(
                        "https://discord.com/channels/{guild}/{channel}/{message}"
                    ));
                }
                Found::More(cursor) => {
                    before = Some(Snowflake::parse(&cursor).ok_or("Invalid panel search cursor.")?);
                }
                Found::Absent => {
                    before = None;
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            }
        }
    })
    .await;
    match wait {
        Ok(Ok(url)) => Ok(url),
        Ok(Err(error)) => Err(format!(
            "Could not read the panel ({error}). In #cataly-ops, allow the bot to view the channel and read message history."
        )),
        Err(_) => Err(
            "The panel was not confirmed. In #cataly-ops, allow the bot to view the channel, send messages, and attach files, then choose Retry."
                .into(),
        ),
    }
}
