//! Signed installation's private Windows Setup protocol. Configuration still runs through `setup`;
//! the GUI is an input/display surface, not a second owner-authorization or Discord implementation.

use std::ffi::{OsStr, OsString};
use std::process::ExitCode;
use std::time::Duration;

use super::args::{Invocation, parse};
use super::install::{block_on, register_onboarding_startup, start_onboarding_hub};
use super::{Failure, exit, out, owner_only, setup};
use crate::config::{self, Config, Destination};
use crate::jobs::{ops::recovery::find_panel, owner::health::token_path};
use crate::lanes::board::Found;
use crate::relay::discord::{API, Rest, Snowflake};
use crate::relay::http::Base;
use crate::sys::{fs::read_private, paths::Paths};

pub(super) fn entry(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let sign_in = match args.next() {
        None => false,
        Some(flag) if flag == OsStr::new("--start-at-sign-in") && args.next().is_none() => true,
        _ => return ExitCode::from(exit::USAGE),
    };
    out::enable_wizard();
    match run(sign_in) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let message = match error {
                Failure::Usage(message)
                | Failure::Refused(message)
                | Failure::Status(_, message) => message,
                Failure::Client(error) => error.to_string(),
            };
            out::error_line(&crate::sys::secrets::mask(&message));
            ExitCode::from(exit::FAILED)
        }
    }
}

fn frame(kind: char, text: &str) -> Result<(), Failure> {
    out::wizard_frame(kind, text)
        .map_err(|err| Failure::Refused(format!("The setup window was disconnected: {err}")))
}

fn run(sign_in: bool) -> Result<(), Failure> {
    let paths = Paths::from_env().map_err(|err| Failure::Refused(err.to_string()))?;
    owner_only(&paths)?;
    let words = ["setup".to_string()];
    let Invocation::Run(parsed) = parse(&words).map_err(Failure::Usage)? else {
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
            result = finish(&paths, sign_in) => result,
        }
    })
}

async fn finish(paths: &Paths, sign_in: bool) -> Result<(), Failure> {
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
            Ok(()) => out::line("Cataly will start when you sign in to Windows."),
            Err(error) => {
                out::line(&crate::sys::secrets::mask(&error));
                frame(
                    'N',
                    "Windows did not enable start at sign-in. You can try again in Cataly Setup.",
                )?;
            }
        }
    }
    if cfg.lead.is_none() {
        frame(
            'N',
            "To chat with Cataly, set up OMP and choose its default model.",
        )?;
    }
    if cfg.discord.home().is_none() {
        return frame(
            'W',
            "Cataly is running. No Discord home channel is configured.",
        );
    }
    out::line("Checking that the status panel was posted in Discord…");
    match check_panel(paths, &cfg).await {
        Ok(url) => frame('D', &url),
        Err(reason) => frame(
            'W',
            &crate::sys::secrets::mask(&format!("Cataly is running. {reason}")),
        ),
    }
}

async fn check_panel(paths: &Paths, cfg: &Config) -> Result<String, String> {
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
