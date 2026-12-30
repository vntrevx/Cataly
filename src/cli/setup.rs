//! `cataly setup` (COORD-51, COORD-52, IR-09): the whole first run in one command, and every later
//! change of what it manages. It makes Cataly's folders owner-only (0700, files 0600, whatever the
//! umask), runs the Discord steps only the owner can take (the bot token, asked without echo; the
//! invite link, then a wait for the bot to join), offers a voice provider on first interactive
//! setup, and fills in defaults: the application's owner as the owner, `#cataly`, `#cataly-ops`
//! and the forum `#cataly-work` found or created, a chat model, remote approvals on, the home
//! backup to `<gh login>/cataly-home`, the health and pressure jobs, and the user service. It shows
//! one short summary and asks one yes/no before it changes anything; `--yes` answers it in scripts.
//! A default is applied only where the config says nothing yet, so a second run shows what is set
//! and changes nothing; a flag changes its setting on any run.
//!
//! The config file is written without clobbering a hand edit: setup snapshots it (identity and
//! SHA-256), re-checks the snapshot just before an atomic replace (or a create that never
//! overwrites), and reads the file back. Unknown keys and comments are kept: only the managed lines
//! change. `--expect <hash>` makes a scripted edit refuse a file that changed since its preview.

use std::io::BufRead as _;
#[cfg(windows)]
use std::io::IsTerminal as _;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};
#[cfg(windows)]
use tokio::sync::watch;

use super::args::Parsed;
use super::install::block_on;
use super::setup_discord::{self as discord, Discord};
use super::{CALL_TIMEOUT, Failure, out};
use crate::config::file::{self, Snapshot, set_key, set_rendered, snapshot, toml_string};
use crate::config::{self, Config};
use crate::hub::setup_completion;
use crate::omp::transcript::model_selector;
use crate::proto::{Status, method};
use crate::sys::fs::read_private;
use crate::sys::install::Layout;
use crate::sys::paths::Paths;

#[path = "windows_onboarding/prompt.rs"]
pub(super) mod prompt;
use prompt::{Choice, Field, Label, Prompt, RECOMMENDED_CHAT, Title};

/// The settings setup writes straight from their flags: (section, key, flag).
const MANAGED: [(&str, &str, &str); 11] = [
    ("hub", "log_level", "--log-level"),
    ("omp", "path", "--omp"),
    ("discord", "token_file", "--discord-token-file"),
    ("telegram", "token_file", "--telegram-token-file"),
    ("telegram", "owner", "--telegram-owner"),
    ("telegram", "group", "--telegram-group"),
    ("telegram", "topic", "--telegram-topic"),
    ("slack", "token_file", "--slack-token-file"),
    ("slack", "owner", "--slack-owner"),
    ("cataly", "model", "--model"),
    ("cataly", "cwd", "--cwd"),
];
/// The jobs a first run adds, each named after its kind, with their defaults.
const JOBS: [&str; 2] = ["health", "pressure"];
/// How long one question waits for its answer.
const ANSWER_WAIT: Duration = Duration::from_mins(30);

/// Only OMP's subscription logins, never the corresponding API providers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChatAccount {
    ChatGpt,
    Claude,
}

impl ChatAccount {
    pub(super) fn provider(self) -> &'static str {
        match self {
            Self::ChatGpt => "openai-codex",
            Self::Claude => "anthropic",
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::ChatGpt => "ChatGPT",
            Self::Claude => "Claude",
        }
    }
}

/// The owner's terminal. Answers are read on their own thread, so every wait for one is bounded.
pub(super) struct Terminal {
    lines: mpsc::Receiver<String>,
    #[cfg(windows)]
    read: mpsc::Sender<()>,
    #[cfg(windows)]
    wizard: Option<watch::Receiver<bool>>,
}

impl Terminal {
    /// The terminal, when stdin is one and JSON was not asked for; scripts get none.
    fn open(as_json: bool) -> Option<Self> {
        let stdin = std::io::stdin();
        #[cfg(unix)]
        let terminal = rustix::termios::isatty(&stdin);
        #[cfg(windows)]
        let terminal = stdin.is_terminal();
        if as_json || !terminal {
            return None;
        }
        Some(Self::reader(
            #[cfg(windows)]
            false,
        ))
    }

    #[cfg(windows)]
    pub(super) fn wizard() -> Self {
        Self::reader(true)
    }

    /// The GUI stopped waiting and closed its private input pipe.
    #[cfg(windows)]
    pub(super) fn wizard_closed(&self) -> bool {
        self.wizard.as_ref().is_some_and(|closed| *closed.borrow())
    }

    #[cfg(windows)]
    pub(super) async fn wait_for_wizard_close(&self) {
        if let Some(mut closed) = self.wizard.clone() {
            let _ = closed.wait_for(|closed| *closed).await;
        }
    }

    /// Also wake on a line while an OMP browser callback races a manual answer. Never
    /// leave a blocked reader behind to swallow the answer to the next question.
    #[cfg(windows)]
    pub(super) async fn wizard_answer(&self) -> Option<String> {
        let mut input = self.wizard.clone()?;
        loop {
            match self.lines.try_recv() {
                Ok(answer) => return Some(answer),
                Err(mpsc::TryRecvError::Disconnected) => return None,
                Err(mpsc::TryRecvError::Empty) => input.changed().await.ok()?,
            }
        }
    }

    fn reader(#[cfg(windows)] wizard: bool) -> Self {
        let stdin = std::io::stdin();
        let (tx, lines) = mpsc::channel();
        #[cfg(windows)]
        let (read, requests) = mpsc::channel();
        #[cfg(windows)]
        let (notify, closed) = wizard.then(|| watch::channel(false)).unzip();
        std::thread::spawn(move || {
            let input = stdin.lock().lines();
            // A Windows console read must start after the prompt sets its echo mode.
            #[cfg(windows)]
            let input = {
                let mut input = input;
                std::iter::from_fn(move || {
                    if !wizard {
                        requests.recv().ok()?;
                    }
                    input.next()
                })
            };
            for line in input {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
                #[cfg(windows)]
                if let Some(input) = &notify {
                    input.send_replace(false);
                }
            }
            #[cfg(windows)]
            if let Some(input) = notify {
                input.send_replace(true);
            }
        });
        Self {
            lines,
            #[cfg(windows)]
            read,
            #[cfg(windows)]
            wizard: closed,
        }
    }

    /// One answer, trimmed; `None` when stdin closed or no answer came in time.
    pub(super) fn ask(&self, prompt: Prompt<&str>, question: &str) -> Option<String> {
        #[cfg(windows)]
        if self.wizard.is_some() {
            out::wizard_record('Q', &prompt).ok()?;
            return self
                .lines
                .recv_timeout(ANSWER_WAIT)
                .ok()
                .map(|line| line.trim().to_string());
        }
        if matches!(prompt, Prompt::Secret(_)) {
            self.hidden(question)
        } else {
            self.console(question)
        }
    }

    fn console(&self, question: &str) -> Option<String> {
        out::prompt(&format!("{question} "));
        #[cfg(windows)]
        let answer = self
            .read
            .send(())
            .ok()
            .and_then(|()| self.lines.recv_timeout(ANSWER_WAIT).ok());
        #[cfg(unix)]
        let answer = self.lines.recv_timeout(ANSWER_WAIT).ok();
        if answer.is_none() {
            out::line("");
        }
        answer.map(|a| a.trim().to_string())
    }

    pub(super) fn menu<T: serde::Serialize + AsRef<str>>(
        &self,
        title: Title,
        selected: Option<usize>,
        choices: &[Choice<T>],
        question: &str,
    ) -> Option<String> {
        if !out::wizard_active() {
            return self.console(question);
        }
        for choice in choices {
            out::wizard_record('O', choice).ok()?;
        }
        self.ask(Prompt::Menu { title, selected }, question)
            .filter(|reply| choices.iter().any(|choice| choice.1.as_ref() == reply))
    }

    fn confirm_apply(&self, items: &[Item]) -> bool {
        let prompt = apply_prompt(items);
        match self.ask(prompt, "Apply these changes? [Y/n]").as_deref() {
            Some(answer) if out::wizard_active() => answer == "yes",
            Some("") => true,
            Some(a) => matches!(a.to_ascii_lowercase().as_str(), "y" | "yes"),
            None => false,
        }
    }

    /// Without OMP there are no browser logins. Otherwise the Setup version selects
    /// the original ChatGPT-only login menu or the newer two-account menu.
    fn choose_chat(
        &self,
        mut models: Vec<String>,
        saved: Option<&str>,
        default: Option<&str>,
        logins: impl Into<Option<bool>>,
        mut login: impl FnMut(ChatAccount) -> Result<Vec<String>, Failure>,
    ) -> Result<ChatChoice, Failure> {
        let cancelled = || Failure::Refused("Chat setup cancelled.".into());
        let belongs =
            |model: &str, provider: &str| model.split_once('/').is_some_and(|(p, _)| p == provider);
        let logins = logins.into();
        let accounts = logins.unwrap_or(false);
        let mut signed_in = None;
        loop {
            let (title, selected, mut choices) =
                chat_choices(&models, saved, default, accounts, signed_in);
            if logins.is_none() {
                choices.retain(|c| !matches!(c.0, Label::Login | Label::LoginClaude));
            }
            let answer = self
                .menu(title, selected, &choices, "Chat account:")
                .ok_or_else(cancelled)?;
            let Choice(label, _) = choices
                .into_iter()
                .find(|choice| choice.1 == answer)
                .ok_or_else(cancelled)?;
            let account = match label {
                Label::KeepChat(model) => return Ok(ChatChoice::Other(model)),
                Label::DefaultChat(model) => return Ok(ChatChoice::listed(model)),
                Label::PanelOnly => return Ok(ChatChoice::Other(String::new())),
                Label::Manual => {
                    let model = self.choose_model(&[])?;
                    check_agy_model(&models, &model)?;
                    return Ok(ChatChoice::Other(model));
                }
                Label::Provider(provider) => {
                    models.retain(|id| belongs(id, &provider));
                    break;
                }
                Label::Login => ChatAccount::ChatGpt,
                Label::LoginClaude => ChatAccount::Claude,
                _ => return Err(cancelled()),
            };
            models = login(account)?;
            if !models.iter().any(|id| belongs(id, account.provider())) {
                return Err(Failure::Refused(format!(
                    "OMP did not list {} models after sign-in. Choose Retry to check your account.",
                    account.name()
                )));
            }
            if !accounts {
                // Earlier Setup versions expect the model list immediately after login.
                models.retain(|id| belongs(id, account.provider()));
                break;
            }
            signed_in = Some(account);
        }
        let selected = self.choose_model(&models)?;
        if !models.contains(&selected) {
            return Err(Failure::Refused(
                "Choose a model from the selected account.".into(),
            ));
        }
        Ok(ChatChoice::listed(selected))
    }

    fn choose_model(&self, models: &[String]) -> Result<String, Failure> {
        let cancelled = || Failure::Refused("Model selection cancelled.".into());
        if models.is_empty() {
            return self
                .ask(
                    Prompt::Field(Field::ChatModel),
                    "Enter a chat model (provider/id) or leave blank to skip:",
                )
                .ok_or_else(cancelled);
        }
        if out::wizard_active() {
            // Stream the catalog without allocating another list of model names.
            for model in models {
                out::wizard_record('O', &Choice(Label::Model, model))
                    .map_err(|err| Failure::Refused(err.to_string()))?;
            }
            let prompt = Prompt::Menu {
                title: Title::Model,
                selected: recommended_index(models).or_else(|| (models.len() == 1).then_some(0)),
            };
            return self.ask(prompt, "Chat model:").ok_or_else(cancelled);
        }
        // Only a text terminal needs numbered pages.
        let page = 10;
        let mut start = 0;
        loop {
            for (i, model) in models.iter().enumerate().skip(start).take(page) {
                out::line(&format!("{}. {model}", i + 1));
            }
            let prompt = if models.len() <= page {
                "Chat model: number or provider/id. Leave blank for no chat:"
            } else {
                "Chat model: number or provider/id. N/P: next/previous. Blank: no chat."
            };
            let answer = self.console(prompt).ok_or_else(cancelled)?;
            if answer.is_empty() || model_selector(&answer) {
                return Ok(answer);
            }
            if answer.eq_ignore_ascii_case("n") && start + page < models.len() {
                start += page;
            } else if answer.eq_ignore_ascii_case("p") && start > 0 {
                start -= page;
            } else if let Ok(number) = answer.parse::<usize>()
                && let Some(index) = number.checked_sub(1)
                && (start..start + page).contains(&index)
                && let Some(model) = models.get(index)
            {
                return Ok(model.clone());
            } else {
                out::line("Choose a number shown on this page or enter provider/id.");
            }
        }
    }

    /// One answer typed without echo. `None` also when echo cannot be turned off: then nothing is
    /// asked, so a token never shows on the screen.
    #[cfg(unix)]
    fn hidden(&self, question: &str) -> Option<String> {
        use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
        let stdin = std::io::stdin();
        let saved = tcgetattr(&stdin).ok()?;
        let mut quiet = saved.clone();
        quiet.local_modes.remove(LocalModes::ECHO);
        tcsetattr(&stdin, OptionalActions::Now, &quiet).ok()?;
        let answer = self.console(question);
        let _ = tcsetattr(&stdin, OptionalActions::Now, &saved);
        out::line("");
        answer
    }

    #[cfg(windows)]
    fn hidden(&self, question: &str) -> Option<String> {
        use winsafe::HSTD;
        use winsafe::co::{CONSOLE, STD_HANDLE};

        struct Restore(HSTD, CONSOLE);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = self.0.SetConsoleMode(self.1);
            }
        }

        // GetStdHandle borrows the process's stdin; closing it here affects the reader too.
        let stdin = HSTD::GetStdHandle(STD_HANDLE::INPUT).ok()?.leak();
        let mode = stdin.GetConsoleMode().ok()?;
        stdin
            .SetConsoleMode(mode ^ (mode & CONSOLE::ENABLE_ECHO_INPUT))
            .ok()?;
        let restore = Restore(stdin, mode);
        let answer = self.console(question);
        drop(restore);
        out::line("");
        answer
    }
}

/// Manual entry and saved settings never opt work sessions into a new default.
#[derive(Debug, PartialEq, Eq)]
enum ChatChoice {
    Recommended,
    Other(String),
}

impl ChatChoice {
    fn model(&self) -> &str {
        match self {
            Self::Recommended => RECOMMENDED_CHAT,
            Self::Other(model) => model,
        }
    }

    fn listed(model: String) -> Self {
        if model == RECOMMENDED_CHAT {
            Self::Recommended
        } else {
            Self::Other(model)
        }
    }
}

fn recommended_index(models: &[String]) -> Option<usize> {
    models.iter().position(|model| model == RECOMMENDED_CHAT)
}

/// Offer and authorize from the same list. Selecting an account is never implicit.
fn chat_choices(
    models: &[String],
    saved: Option<&str>,
    default: Option<&str>,
    accounts: bool,
    signed_in: Option<ChatAccount>,
) -> (Title, Option<usize>, Vec<Choice<String>>) {
    let mut choices = Vec::new();
    if let Some(model) = saved {
        choices.push(Choice(Label::KeepChat(model.into()), "keep".into()));
    } else {
        // A login may have made the recommendation available or removed a prior default.
        let offered = if signed_in.is_some() && recommended_index(models).is_some() {
            Some(RECOMMENDED_CHAT)
        } else {
            default.filter(|id| models.iter().any(|model| model == id))
        };
        if let Some(model) = offered {
            choices.push(Choice(Label::DefaultChat(model.into()), "default".into()));
        }
    }
    // Keep both subscription providers and sign-ins on the first five-card page.
    // Put the newly connected account first without reordering its catalog.
    let first_provider = choices.len();
    let mut login_at = first_provider;
    let mut providers = std::collections::BTreeSet::new();
    for model in models {
        if let Some((provider, _)) = model.split_once('/')
            && providers.insert(provider)
        {
            let choice = Choice(
                Label::Provider(provider.into()),
                format!("provider:{provider}"),
            );
            if !accounts || matches!(provider, "openai-codex" | "anthropic") {
                let index = if signed_in.map(ChatAccount::provider) == Some(provider) {
                    first_provider
                } else {
                    login_at
                };
                choices.insert(index, choice);
                login_at += 1;
            } else {
                choices.push(choice);
            }
        }
    }
    let title = if choices.is_empty() {
        Title::NoAccounts
    } else {
        Title::Chat
    };
    let selected = (!matches!(choices.first(), Some(Choice(Label::Provider(_), _)))).then_some(0);
    choices.insert(login_at, Choice(Label::Login, "login".into()));
    if accounts {
        choices.insert(
            login_at + 1,
            Choice(Label::LoginClaude, "login:anthropic".into()),
        );
    }
    choices.push(Choice(Label::Manual, "manual".into()));
    if saved.is_none() {
        choices.push(Choice(Label::PanelOnly, "skip".into()));
    }
    (title, selected, choices)
}

/// Why a managed token path, owner, room or Cataly chat value is not valid, if it is not.
fn invalid(section: &str, key: &str, v: &str) -> Option<&'static str> {
    let int = v.parse::<i64>().ok();
    let ok = match (section, key) {
        (_, "token_file") | ("cataly", "cwd") => Path::new(v).is_absolute(),
        ("telegram", "owner") => int.is_some_and(|n| n > 0),
        ("telegram", "group") => int.is_some_and(|n| n < 0),
        ("telegram", "topic") => int.is_some_and(|n| n > 0),
        ("slack", "owner") => v.starts_with(['U', 'W']) && crate::config::relays::slack_id(v),
        ("cataly", "model") => model_selector(v),
        _ => true,
    };
    (!ok).then_some(match (section, key) {
        (_, "token_file") => "expected an absolute path",
        ("telegram", "owner") => "expected the owner's Telegram user ID (a positive number)",
        ("telegram", "group") => "expected the group's Telegram chat ID (a negative number)",
        ("telegram", _) => "expected the forum topic's ID (a positive number)",
        ("slack", "owner") => "expected the owner's Slack member ID, such as U0123ABCD",
        ("cataly", "model") => "expected Cataly's model as provider/id",
        ("cataly", _) => "expected Cataly's working folder as an absolute path",
        _ => "expected app or member",
    })
}

const NEW_FILE: &str = "# Cataly configuration. Check it with `cataly config check`; apply it with\n\
                        # `cataly config reload`. Jobs and destinations go below.\n";

/// Where the effective value of each managed setting comes from.
fn sources(paths: &Paths, text: &str, hub: Option<&Status>, digest: &str) -> Vec<Value> {
    let parsed = config::parse(text).ok();
    let defaults = config::Config::default();
    let effective = match hub {
        Some(s) if s.config_digest.as_deref() == Some(digest) => {
            "this file (the running hub applied it)"
        }
        Some(_) => {
            "this file, once applied: the running hub has a different version (run cataly config reload)"
        }
        None => "this file, when the hub starts (no hub is running)",
    };
    let mut out = Vec::new();
    let config = parsed.unwrap_or(defaults);
    let cataly_section = file::cataly_section(text).unwrap_or("cataly");
    for (section, key, _) in MANAGED {
        let actual_section = if section == "cataly" {
            cataly_section
        } else {
            section
        };
        let from_file = in_file(text, actual_section, key);
        let (value, note) = value_of(paths, &config, section, key);
        out.push(json!({
            "setting": format!("{section}.{key}"),
            "value": value,
            "source": if from_file { effective } else { "built-in default" },
            "note": note,
        }));
    }
    for (name, var, path) in [
        (
            "config file",
            "XDG_CONFIG_HOME",
            paths.config_file.display().to_string(),
        ),
        (
            "state directory",
            "XDG_STATE_HOME",
            paths.state_dir.display().to_string(),
        ),
    ] {
        let source = if std::env::var_os(var).is_some() {
            format!("environment override ({var})")
        } else {
            "default under HOME".to_string()
        };
        out.push(json!({ "setting": name, "value": path, "source": source, "note": null }));
    }
    out
}

/// The effective value of one managed setting and a note on it.
fn value_of(
    paths: &Paths,
    config: &config::Config,
    section: &str,
    key: &str,
) -> (String, Option<String>) {
    match (section, key) {
        ("hub", _) => (config.hub.log_level.as_str().to_string(), None),
        ("omp", _) => {
            let resolved = crate::omp::resolve(&config.omp.path);
            let note = resolved.map_or_else(
                || {
                    format!(
                        "unavailable: '{}' is not an executable file or on PATH",
                        config.omp.path
                    )
                },
                |p| format!("resolves to {}", p.display()),
            );
            (config.omp.path.clone(), Some(note))
        }
        ("telegram" | "slack", _) => relay_value(paths, config, section, key),
        ("cataly", "model") => (
            config
                .lead
                .as_ref()
                .map_or_else(|| "-".to_string(), |l| l.model.clone()),
            Some(if config.lead.is_some() {
                "Cataly uses this model to answer your messages".to_string()
            } else {
                "messages to Cataly wait until [cataly] model is set".to_string()
            }),
        ),
        ("cataly", _) => (
            config
                .lead
                .as_ref()
                .and_then(|l| l.cwd.as_ref())
                .map_or_else(|| "-".to_string(), |c| c.display().to_string()),
            Some(format!(
                "Cataly's working folder for a new conversation; defaults to ~/{}",
                crate::config::session::LEAD_FOLDER
            )),
        ),
        _ => {
            let path = crate::jobs::owner::health::token_path(config, &paths.config_file);
            let note = match read_private(&path, 4096) {
                Ok(Some(_)) => "token present".to_string(),
                Ok(None) => "unavailable: no token in that file yet".to_string(),
                Err(e) => format!("unavailable: {e}"),
            };
            (path.display().to_string(), Some(note))
        }
    }
}

/// [`value_of`] for the Telegram and Slack settings.
fn relay_value(
    paths: &Paths,
    config: &config::Config,
    section: &str,
    key: &str,
) -> (String, Option<String>) {
    match (section, key) {
        (_, "token_file") => {
            let (configured, name) = if section == "telegram" {
                (config.telegram.token_file.as_ref(), "telegram-token")
            } else {
                (config.slack.token_file.as_ref(), "slack-tokens")
            };
            let path = crate::relay::intake::secret_path(configured, &paths.config_file, name);
            let note = match crate::relay::intake::read_secret(&path) {
                Ok(_) => "token present".to_string(),
                Err(e) => format!("unavailable: {e}"),
            };
            (path.display().to_string(), Some(note))
        }
        ("telegram", key) => {
            let value = match key {
                "owner" => config.telegram.owner,
                "group" => config.telegram.group,
                _ => config.telegram.topic,
            };
            let note = (key == "owner").then(|| {
                if config.telegram.intake() {
                    "intake runs".to_string()
                } else {
                    "intake is off until the owner is set".to_string()
                }
            });
            (
                value.map_or_else(|| "-".to_string(), |v| v.to_string()),
                note,
            )
        }
        _ => (
            config
                .slack
                .owner
                .clone()
                .unwrap_or_else(|| "-".to_string()),
            Some(if config.slack.intake() {
                "intake runs; only the owner's messages are admitted unless [slack] allow lists others"
                        .to_string()
            } else {
                "intake is off until the owner is set".to_string()
            }),
        ),
    }
}

/// Checks one managed value given on the command line and writes it into `text`.
fn set_value(
    text: &str,
    (section, key, flag): (&str, &str, &str),
    v: &str,
) -> Result<String, Failure> {
    let v = if key == "token_file" { v } else { v.trim() };
    if key == "log_level" {
        let Some(level) = crate::log::Level::parse(&v.to_ascii_lowercase()) else {
            return Err(Failure::Usage(format!(
                "{flag}: expected error, warn, info or debug"
            )));
        };
        return Ok(set_key(text, section, key, level.as_str()));
    }
    if let Some(why) = invalid(section, key, v) {
        return Err(Failure::Usage(format!("{flag}: {why}")));
    }
    match (section, key) {
        ("cataly", "model") => file::set_lead_model(text, v, file::Thinking::Keep),
        ("cataly", "cwd") => file::set_cataly_cwd(text, v),
        _ => Ok(set_key(text, section, key, v)),
    }
    .map_err(|e| Failure::Refused(format!("{flag}: {e}")))
}

/// `on` or `off` from a flag such as `--approvals`.
pub(super) fn switch(p: &Parsed, flag: &str) -> Result<Option<bool>, Failure> {
    p.value(flag)
        .map(|v| match v.trim().to_ascii_lowercase().as_str() {
            "on" => Ok(true),
            "off" => Ok(false),
            _ => Err(Failure::Usage(format!("{flag}: expected on or off"))),
        })
        .transpose()
}

/// Whether the TOML text sets `key` in `[section]` (a dotted section names nested tables).
pub(super) fn in_file(text: &str, section: &str, key: &str) -> bool {
    let table = toml::from_str::<toml::Table>(text).ok();
    let mut at = table.as_ref();
    for part in section.split('.') {
        at = at.and_then(|t| t.get(part)?.as_table());
    }
    at.and_then(|t| t.get(key)).is_some()
}

/// One line of the summary: what, its value, and whether this run changes it.
pub(super) struct Item {
    what: &'static str,
    value: String,
    change: bool,
}

impl Item {
    pub(super) fn new(what: &'static str, value: impl Into<String>, change: bool) -> Self {
        Self {
            what,
            value: value.into(),
            change,
        }
    }
}

/// What happens to the user service.
enum ServiceStep {
    Keep,
    Enable(Layout),
    Disable(Layout),
}

/// Everything one run decided before it changes anything.
struct Decided {
    text: String,
    discord: Option<Discord>,
    profile: Vec<&'static str>,
    home: Option<super::home::Home>,
    service: ServiceStep,
    items: Vec<Item>,
    voice: Option<super::setup_voice::Pending>,
    greeting: bool,
}

pub(super) fn run(p: &Parsed, paths: &Paths, as_json: bool) -> Result<(), Failure> {
    run_setup(p, paths, as_json, Terminal::open(as_json).as_ref()).map(drop)
}

/// Parses and checks `--backup-repo`.
fn backup_repo(p: &Parsed) -> Result<Option<&str>, Failure> {
    p.value("--backup-repo")
        .map(str::trim)
        .map(|r| {
            crate::jobs::owner::backup::valid_repo(r)
                .then_some(r)
                .ok_or_else(|| Failure::Usage("--backup-repo: expected owner/name".into()))
        })
        .transpose()
}

/// Refuses when `--expect` disagrees with the snapshot taken at the start of setup.
fn check_expect(p: &Parsed, path: &Path, before: &Snapshot) -> Result<(), Failure> {
    let Some(expect) = p.value("--expect").map(str::trim) else {
        return Ok(());
    };
    let digest = before.digest();
    if !expect.eq_ignore_ascii_case(&digest) {
        return Err(Failure::Refused(format!(
            "{} changed since its preview (expected {expect}, found {digest}); your edit is kept, run setup again",
            path.display()
        )));
    }
    Ok(())
}

fn discord_failure((report, next): discord::Stop, as_json: bool) -> Failure {
    if as_json {
        out::json(&json!({ "discord": report }));
    }
    Failure::Refused(next)
}

/// Returns false when the owner declined a pending change.
pub(super) fn run_setup(
    p: &Parsed,
    paths: &Paths,
    as_json: bool,
    term: Option<&Terminal>,
) -> Result<bool, Failure> {
    let flags = discord::Flags::parse(p).map_err(Failure::Usage)?;
    let _ = backup_repo(p)?;
    let (before, text) = load(paths)?;
    check_expect(p, &paths.config_file, &before)?;
    let current = config::parse(&text).map_err(|e| {
        Failure::Refused(format!(
            "{} is not a valid config ({}); fix it first, cataly config check shows why",
            paths.config_file.display(),
            config::describe(&e)
        ))
    })?;
    // The desktop's Connect Discord button is an explicit choice, even if another relay
    // already serves this owner. Normal CLI setup still respects a non-Discord configuration.
    let wizard = out::wizard_active();
    let use_discord = wizard || uses_discord(p, &current)?;
    let config_dir = paths.config_file.parent().unwrap_or(Path::new("/"));
    let secrets = config_dir.join("secrets");
    let folders = [config_dir, &secrets, &paths.state_dir];
    let folder_item = folder_plan(&folders)?;
    let creating = before.bytes.is_none();
    let original = text;
    let text = managed(p, original.clone(), creating)?;
    let edited = (text != original).then(|| edited_settings(p, creating));
    // What the flags asked for, as the hub would read it.
    let planned = config::parse(&text).map_err(|e| {
        Failure::Usage(format!(
            "the result would not be a valid config: {}",
            config::describe(&e)
        ))
    })?;
    if let Some(model) = p.value("--model").map(str::trim)
        && crate::host::agy::is_model(model)
    {
        check_agy_model(&block_on(crate::omp::usage::chat_models(None)), model)?;
    }
    // Resolve desktop prerequisites before asking the owner for Discord credentials.
    let mut items = Vec::new();
    let text = if wizard {
        lead(&planned, text, &mut items, term)?
    } else {
        text
    };
    let discord = if use_discord {
        Some(
            block_on(discord::discover(paths, &planned, term, as_json, &flags))
                .map_err(|stop| discord_failure(stop, as_json))?,
        )
    } else {
        None
    };
    let mut decided = decide(p, paths, &planned, text, discord, term, items)?;
    if let Some(what) = edited {
        decided.items.insert(0, Item::new("config", what, true));
    }
    if let Some(item) = folder_item {
        decided.items.push(item);
    }
    let pending = decided.items.iter().any(|i| i.change);
    if !as_json {
        print_summary(paths, &decided.items, creating, pending);
    }
    let go = pending && (p.flag("--yes") || term.is_some_and(|t| t.confirm_apply(&decided.items)));
    let mut notes = Vec::new();
    if go {
        file::check_unchanged(&paths.config_file, &before).map_err(Failure::Refused)?;
        for dir in folders {
            crate::sys::fs::claim_private_dir(dir).map_err(|e| Failure::Refused(e.to_string()))?;
        }
        apply(
            paths,
            &before,
            &planned,
            &mut decided,
            &mut notes,
            term,
            as_json,
        )?;
    } else if pending && !as_json {
        out::line(if wizard {
            "Settings were not applied."
        } else {
            "Nothing changed. Run `cataly setup --yes` to apply it."
        });
        if decided.discord.as_ref().is_some_and(|d| d.save_token) {
            out::line(
                "The bot token you typed was not saved. Keep it to paste again when you retry.",
            );
        }
    }
    if as_json {
        out::json(&report(paths, &before, go, &decided, &notes));
    } else {
        for n in &notes {
            out::line(n);
        }
    }
    Ok(!pending || go)
}

fn edited_settings(p: &Parsed, creating: bool) -> String {
    if creating {
        return "a new file".into();
    }
    let given: Vec<&str> = MANAGED
        .iter()
        .filter_map(|(_, _, f)| p.value(f).map(|_| *f))
        .collect();
    format!("{} as given", given.join(", "))
}

/// Check ownership before discovery, but leave even directory creation for Apply.
fn folder_plan(folders: &[&Path]) -> Result<Option<Item>, Failure> {
    let mut changes = Vec::new();
    for dir in folders {
        if crate::sys::fs::needs_private_dir(dir).map_err(|e| Failure::Refused(e.to_string()))? {
            changes.push(dir.display().to_string());
        }
    }
    if changes.is_empty() {
        return Ok(None);
    }
    let protection = if cfg!(windows) {
        "owner-only"
    } else {
        "owner-only (0700)"
    };
    Ok(Some(Item::new(
        "folders",
        format!("make {} {protection}", changes.join(", ")),
        true,
    )))
}

/// Discord is set up unless the owner uses only Telegram or Slack, where Discord-only flags
/// are refused rather than implicitly setting up Discord.
fn uses_discord(p: &Parsed, config: &Config) -> Result<bool, Failure> {
    let d = &config.discord;
    let discord = d.owner.is_some()
        || d.guild.is_some()
        || !d.channels.is_empty()
        || p.value("--guild").is_some()
        || p.value("--owner").is_some()
        || p.value("--discord-token-file").is_some();
    let other = config.telegram.owner.is_some()
        || config.slack.owner.is_some()
        || p.value("--telegram-owner").is_some()
        || p.value("--slack-owner").is_some();
    if discord || !other {
        return Ok(true);
    }
    for (flag, given) in [
        ("--approvals", p.value("--approvals").is_some()),
        ("--profile", p.flag("--profile")),
    ] {
        if given {
            return Err(Failure::Usage(format!(
                "{flag} requires Discord; omit it or set up Discord as well with --discord-token-file"
            )));
        }
    }
    Ok(false)
}

/// Every default and flag applied to the config text, and the steps beyond it.
fn decide(
    p: &Parsed,
    paths: &Paths,
    planned: &Config,
    mut text: String,
    discord: Option<Discord>,
    term: Option<&Terminal>,
    mut items: Vec<Item>,
) -> Result<Decided, Failure> {
    let mut profile = Vec::new();
    if let Some(d) = &discord {
        let owner_new =
            planned.discord.owner != Some(d.owner) || planned.discord.guild != Some(d.guild);
        items.push(Item::new(
            "discord",
            format!(
                "bot {} in {}; owner {} ({})",
                d.bot, d.server, d.owner, d.owner_source
            ),
            owner_new,
        ));
        if d.save_token {
            items.push(Item::new("token", "Save the bot token owner-only.", true));
        }
        if d.needs_intent() {
            items.push(Item::new(
                "intent",
                "Turn on the Message Content intent.",
                true,
            ));
        }
        items.push(discord_channels(planned, d));
        let flag = switch(p, "--approvals")?;
        let set = in_file(&text, "discord", "remote_approvals");
        let on = flag.unwrap_or(if set {
            planned.discord.remote_approvals
        } else {
            true
        });
        let change = !set || on != planned.discord.remote_approvals;
        if change {
            text = set_rendered(&text, "discord", "remote_approvals", &on.to_string());
        }
        items.push(Item::new(
            "approvals",
            if on {
                "on: OMP's permission requests get buttons; only your presses count"
            } else {
                "off: permission requests wait for `cataly chat answer`"
            },
            change,
        ));
        let force = p.flag("--profile");
        if planned.discord.profile || force {
            let plan = d.profile_plan(&paths.state_dir, force);
            items.push(Item::new("profile", plan.summary(), !plan.set.is_empty()));
            profile = plan.set;
        }
    }
    let greeting = discord.is_some()
        && !setup_completion::registered(&paths.state_dir).map_err(Failure::Refused)?;
    if greeting {
        items.push(Item::new(
            "greeting",
            "one message in the home channel",
            true,
        ));
    }
    let wizard = out::wizard_active();
    if !wizard {
        text = lead(planned, text, &mut items, None)?;
    }
    let (text, voice) =
        super::setup_voice::decide(p, paths, planned, text, discord.as_ref(), &mut items, term)?;
    items.push(eval_item(planned));
    let (text, home) = if wizard {
        // Opening the desktop wizard never creates a GitHub backup or changes one already set.
        (text, None)
    } else {
        backup(p, paths, planned, text, &mut items)?
    };
    let text = jobs(planned, text, discord.is_some(), &mut items);
    let (text, service) = service(p, planned, text, &mut items)?;
    Ok(Decided {
        text,
        discord,
        profile,
        home,
        service,
        items,
        voice,
        greeting,
    })
}

fn discord_channels(planned: &Config, d: &Discord) -> Item {
    let shown = |name: &str, id: Option<crate::relay::discord::Snowflake>| {
        id.map_or_else(
            || format!("#{name} (to create)"),
            |id| format!("#{name} {id}"),
        )
    };
    let settled = match (d.lead, d.ops) {
        (Some(lead), ops) if (ops.is_some() || !d.ops_set) && d.work.is_some() => {
            discord::config_text(planned, String::new(), d, lead, ops).is_empty()
        }
        _ => false,
    };
    let makes = d.lead.is_none() || (d.ops.is_none() && d.ops_set) || d.work.is_none();
    Item::new(
        "channels",
        format!(
            "{} for Cataly, {} for job notices, {} for work sessions{}",
            shown(discord::LEAD, d.lead),
            if d.ops_set {
                shown(discord::OPS, d.ops)
            } else {
                format!("the configured {} destination", discord::OPS)
            },
            shown(discord::WORK, d.work),
            if makes {
                format!("; new ones go in the {} category", d.category_name())
            } else {
                String::new()
            }
        ),
        !settled,
    )
}

fn check_agy_model(models: &[String], model: &str) -> Result<(), Failure> {
    if crate::host::agy::is_model(model) && crate::omp::usage::unlisted(models, model) {
        return Err(Failure::Usage(format!(
            "--model: Antigravity does not list {model}; check `agy models`."
        )));
    }
    Ok(())
}

/// Read the catalog once. Only an explicit sign-in refreshes it.
fn chat_model(
    path: Option<&Path>,
    saved: Option<&str>,
    wizard: Option<&Terminal>,
) -> Result<Option<ChatChoice>, Failure> {
    let models = block_on(crate::omp::usage::chat_models(path));
    if path.is_none() && models.is_empty() {
        return Ok(None);
    }
    let default = if saved.is_some() {
        None
    } else if recommended_index(&models).is_some() {
        Some(ChatChoice::Recommended)
    } else {
        path.and_then(|omp| block_on(crate::omp::usage::default_model(omp)))
            .map(ChatChoice::Other)
    };
    let Some(input) = wizard else {
        return Ok(default);
    };
    let offered = default.as_ref().map(ChatChoice::model);
    let accounts = path
        .map(|_| cfg!(windows) && std::env::var("CATALY_SETUP_CHAT_LOGIN").as_deref() == Ok("2"));
    let choice = input.choose_chat(models, saved, offered, accounts, |account| {
        #[cfg(windows)]
        if let Some(omp) = path {
            return super::windows_onboarding::login_chat(input, omp, account);
        }
        #[cfg(not(windows))]
        let _ = account;
        Err(Failure::Refused(
            "Browser sign-in needs OMP in Windows Setup.".into(),
        ))
    })?;
    Ok(Some(choice))
}

/// CLI setup keeps its unattended defaults. Desktop setup always asks before using an account.
fn lead(
    planned: &Config,
    mut text: String,
    items: &mut Vec<Item>,
    wizard: Option<&Terminal>,
) -> Result<String, Failure> {
    let setting = &planned.omp.path;
    let omp = crate::omp::resolve(setting).filter(|path| wizard.is_none() || path.is_absolute());
    #[cfg(windows)]
    let omp = match wizard {
        Some(input) => super::windows_onboarding::prepare_omp(input, setting, omp)?,
        None => omp.filter(|path| super::trusted_omp(path)),
    };
    if wizard.is_some() {
        if let Some(path) = &omp {
            if Path::new(setting) != path {
                let path = path.display().to_string();
                text = file::set_omp_path(&text, &path).map_err(Failure::Refused)?;
                items.push(Item::new("omp", format!("OMP: {path}"), true));
            }
        } else {
            items.push(Item::new("omp", "OMP setup skipped.", false));
        }
    }
    let saved = planned.lead.as_ref().map(|lead| lead.model.as_str());
    if (wizard.is_some() || saved.is_none())
        && let Some(choice) = chat_model(omp.as_deref(), saved, wizard)?
        && !choice.model().is_empty()
        && Some(choice.model()) != saved
    {
        text = set_value(&text, ("cataly", "model", "--model"), choice.model())?;
        match choice {
            ChatChoice::Recommended => {
                items.push(Item::new("Cataly", RECOMMENDED_CHAT, true));
                if saved.is_none() && planned.lanes.model.is_none() {
                    text =
                        file::set_work_model(&text, RECOMMENDED_CHAT).map_err(Failure::Refused)?;
                    items.push(Item::new("work", RECOMMENDED_CHAT, true));
                }
            }
            ChatChoice::Other(model) => {
                let shown = if wizard.is_some() {
                    model
                } else {
                    format!("{model} (OMP's default model)")
                };
                items.push(Item::new("Cataly", shown, true));
            }
        }
    } else if let Some(model) = saved {
        items.push(Item::new("Cataly", model, false));
    } else if wizard.is_some() {
        items.push(Item::new(
            "Cataly",
            "Chat is off. Messages will wait for a chat model.",
            false,
        ));
    } else {
        items.push(Item::new(
            "Cataly",
            "none: OMP names no default model; messages wait until `cataly setup --model provider/id`",
            false,
        ));
    }
    Ok(text)
}

/// Browser and computer use (OMP's `eval`, `[cataly] eval` and `[work] eval`): what setup shows.
fn eval_item(planned: &Config) -> Item {
    use crate::omp::tools::Eval;
    let shown = |eval| match eval {
        Eval::Omp => "follows OMP settings",
        Eval::On => "on",
        Eval::Ask => "on, each run needs your approval",
        Eval::Deny => "off",
    };
    let lead = planned.lead.as_ref().map_or_default(|l| l.eval);
    let state = match (lead, planned.lanes.eval) {
        (Eval::Deny, Eval::Deny) => {
            "off; `eval = \"on\"` under [cataly] or [work] turns it on".to_owned()
        }
        (lead, work) if lead == work => shown(lead).to_owned(),
        (lead, work) => format!("Cataly {}; work sessions {}", shown(lead), shown(work)),
    };
    Item::new("eval", format!("browser/computer use: {state}"), false)
}

/// The home backup: kept as configured, switched off or on by `--backup`, or planned with `gh`.
/// Turned off before it existed, it is remembered as `[setup] backup = false`, so a plain re-run
/// does not offer it again; `--backup on` (or `--backup-repo`) plans it and clears the mark.
fn backup(
    p: &Parsed,
    paths: &Paths,
    planned: &Config,
    mut text: String,
    items: &mut Vec<Item>,
) -> Result<(String, Option<super::home::Home>), Failure> {
    let flag = switch(p, "--backup")?;
    let repo = backup_repo(p)?;
    let section = format!("jobs.{}", super::home::JOB);
    let job = planned.jobs.get(super::home::JOB);
    match (job, flag, repo) {
        (Some(j), Some(false), _) if j.enabled => {
            text = set_rendered(&text, &section, "enabled", "false");
            items.push(Item::new("backup", "off (job home switched off)", true));
        }
        (None, Some(false), _) if planned.setup.backup => {
            text = set_rendered(&text, "setup", "backup", "false");
            items.push(Item::new("backup", "off (remembered)", true));
        }
        (_, Some(false), _) => items.push(Item::new("backup", "off", false)),
        (Some(j), Some(true), None) if !j.enabled => {
            text = set_rendered(&text, &section, "enabled", "true");
            items.push(Item::new("backup", "on (job home switched on)", true));
        }
        (Some(j), _, None) => items.push(Item::new(
            "backup",
            if j.enabled {
                "on (job home)"
            } else {
                "off (job home is switched off)"
            },
            false,
        )),
        (None, None, None) if !planned.setup.backup => items.push(Item::new(
            "backup",
            "off (you turned it off; `cataly setup --backup on` turns it on)",
            false,
        )),
        (_, asked, repo) => match block_on(super::home::plan(repo, paths)) {
            Ok(h) => {
                if !planned.setup.backup {
                    text = set_rendered(&text, "setup", "backup", "true");
                }
                text = h.config(&text);
                items.push(Item::new("backup", h.summary(), true));
                return Ok((text, Some(h)));
            }
            Err(e) if asked == Some(true) || repo.is_some() => return Err(Failure::Refused(e)),
            Err(e) => items.push(Item::new(
                "backup",
                format!("off: {e}; later `cataly setup --backup on`"),
                false,
            )),
        },
    }
    Ok((text, None))
}

/// The health and pressure jobs, added when no job of that kind exists and the name is free.
fn jobs(planned: &Config, mut text: String, notices: bool, items: &mut Vec<Item>) -> String {
    let mut added = false;
    let mut blocked = false;
    let mut details = Vec::new();
    for kind in JOBS {
        if !planned.jobs.values().any(|j| j.kind() == kind) {
            if let Some(job) = planned.jobs.get(kind) {
                details.push(format!(
                    "{kind} not added: name {kind} is used by a {} job",
                    job.kind()
                ));
                blocked = true;
                continue;
            }
            let section = format!("jobs.{kind}");
            text = set_key(&text, &section, "kind", kind);
            if notices {
                let ops = toml_string(discord::OPS);
                text = set_rendered(&text, &section, "destinations", &format!("[{ops}]"));
            }
            added = true;
        }
        details.push(format!("{kind} with its defaults"));
    }
    items.push(Item::new(
        "jobs",
        if blocked {
            details.join("; ")
        } else {
            format!("{} with their defaults", JOBS.join(", "))
        },
        added,
    ));
    text
}

/// The user service: kept, enabled (with `[omp] path` pinned, since the service's PATH is not the
/// shell's) or, with `--service off`, removed.
fn service(
    p: &Parsed,
    planned: &Config,
    mut text: String,
    items: &mut Vec<Item>,
) -> Result<(String, ServiceStep), Failure> {
    let flag = switch(p, "--service")?;
    let layout = Layout::of_running().map_err(Failure::Refused)?;
    let exists = super::install::has_service(&layout).map_err(Failure::Refused)?;
    let installed = layout.installed();
    let manager = if cfg!(windows) {
        "Windows sign-in startup"
    } else if cfg!(target_os = "macos") {
        "launchd agent"
    } else {
        "systemd user service"
    };
    // An explicit off is remembered, so a plain re-run does not turn the service back on.
    let record = flag.is_some_and(|on| on != planned.setup.service);
    if let Some(on) = flag.filter(|_| record) {
        text = set_rendered(&text, "setup", "service", &on.to_string());
    }
    let step = match (flag, exists, installed) {
        (Some(false), true, _) => {
            items.push(Item::new(
                "service",
                format!("off ({manager} to remove)"),
                true,
            ));
            ServiceStep::Disable(layout)
        }
        (Some(false), false, _) => {
            let value = if record { "off (remembered)" } else { "off" };
            items.push(Item::new("service", value, record));
            ServiceStep::Keep
        }
        (_, true, _) => {
            items.push(Item::new("service", format!("on ({manager})"), record));
            ServiceStep::Keep
        }
        (None, false, _) if cfg!(windows) => {
            items.push(Item::new(
                "service",
                "off: use `cataly hub` to start it now or `cataly setup --service on` \
                 to start it at sign-in",
                false,
            ));
            ServiceStep::Keep
        }
        (None, false, true) if !planned.setup.service => {
            items.push(Item::new(
                "service",
                "off (you turned it off; `cataly setup --service on` turns it on)",
                false,
            ));
            ServiceStep::Keep
        }
        (_, false, true) => {
            #[cfg(unix)]
            crate::sys::service::check_enable(&layout).map_err(Failure::Refused)?;
            if let Some(omp) = crate::omp::resolve(&planned.omp.path)
                && !Path::new(&planned.omp.path).is_absolute()
            {
                text = file::set_omp_path(&text, &omp.display().to_string())
                    .map_err(Failure::Refused)?;
            }
            items.push(Item::new(
                "service",
                format!("{manager}, to enable and start"),
                true,
            ));
            ServiceStep::Enable(layout)
        }
        (Some(true), false, false) => {
            let what = if cfg!(windows) {
                manager
            } else {
                "the service"
            };
            return Err(Failure::Refused(format!(
                "install Cataly first; {what} runs the installed command"
            )));
        }
        (None, false, false) => {
            items.push(Item::new(
                "service",
                "off: this cataly is not an installed release; install it with install.sh, npm or \
                 Bun, then `cataly setup`",
                false,
            ));
            ServiceStep::Keep
        }
    };
    Ok((text, step))
}

fn apply_prompt(items: &[Item]) -> Prompt<&'static str> {
    Prompt::Apply {
        yes: "yes",
        no: "no",
        sets_work_model: items.iter().any(|i| i.what == "work" && i.change),
    }
}

/// The one short summary.
fn print_summary(paths: &Paths, items: &[Item], creating: bool, pending: bool) {
    if out::wizard_active() {
        for item in items {
            match item.what {
                "Cataly" if item.change => out::line(&format!("Chat model: {}", item.value)),
                "work" if item.change => {
                    out::line(&format!(
                        "Default model for new work sessions: {}",
                        item.value
                    ));
                }
                "discord" | "token" | "intent" | "channels" | "omp" | "Cataly" | "voice"
                | "voice cost" | "voice access" | "folders" => out::line(&item.value),
                _ => {}
            }
        }
        out::line(if pending {
            "Continue to save your settings and start Cataly in the background."
        } else {
            "Your settings are up to date."
        });
        return;
    }
    let state = if creating { " (new)" } else { "" };
    out::line(&format!(
        "Cataly setup: {}{state}",
        paths.config_file.display()
    ));
    for i in items {
        let mark = if i.change { "+" } else { " " };
        out::line(&format!("{mark} {:<10} {}", i.what, i.value));
    }
    if pending {
        out::line("+ marks what this run changes.");
    } else {
        out::line("Everything is set; nothing to change.");
    }
    out::line(
        "Change later with cataly setup --model provider/id, --approvals off, --backup off, \
         --service off, --voice on|off, --profile, or by editing the file.",
    );
}

/// Carries out what was decided, then records successful Discord setup and reloads a running hub.
fn apply(
    paths: &Paths,
    before: &Snapshot,
    planned: &Config,
    decided: &mut Decided,
    notes: &mut Vec<String>,
    term: Option<&Terminal>,
    as_json: bool,
) -> Result<(), Failure> {
    let mut text = std::mem::take(&mut decided.text);
    let mut access_changed = false;
    if let Some(d) = &mut decided.discord {
        access_changed = d.save_token || d.needs_intent();
        block_on(d.apply_access(term, notes)).map_err(|stop| discord_failure(stop, as_json))?;
        let (lead, ops) = block_on(d.create_missing()).map_err(Failure::Refused)?;
        if let Err(e) = block_on(d.create_work(planned.hub.language)) {
            notes.push(format!(
                "#{} not made ({e}); work sessions open threads on your messages until a later \
                 `cataly setup` makes it",
                discord::WORK
            ));
        }
        text = discord::config_text(planned, text, d, lead, ops);
        if let Some(v) = &decided.voice {
            text = super::setup_voice::apply(v, d, text).map_err(Failure::Refused)?;
        }
        if !decided.profile.is_empty() {
            match block_on(d.set_profile(&paths.state_dir, &decided.profile)) {
                Ok(()) => notes.push(format!("bot {} set", decided.profile.join(" and "))),
                Err(e) => notes.push(format!(
                    "bot profile not set ({e}); `cataly setup --profile` tries again"
                )),
            }
        }
    }
    if let Some(h) = &decided.home {
        block_on(h.apply()).map_err(Failure::Refused)?;
    }
    config::parse(&text).map_err(|e| {
        Failure::Refused(format!(
            "the result would not be a valid config: {}",
            config::describe(&e)
        ))
    })?;
    let changed = before.bytes.as_deref() != Some(text.as_bytes());
    if changed {
        file::publish(&paths.config_file, before, text.as_bytes()).map_err(Failure::Refused)?;
        notes.push(format!("written: {}", paths.config_file.display()));
    }
    match &decided.service {
        ServiceStep::Enable(layout) => {
            let config = config::parse(&text).unwrap_or_default();
            let (file, more) = block_on(super::install::enable_service(layout, paths, &config))
                .map_err(Failure::Refused)?;
            notes.push(format!("service written to {} and started", file.display()));
            notes.extend(more.into_iter().map(|n| format!("  {n}")));
        }
        ServiceStep::Disable(layout) => {
            if let Some(file) = block_on(super::install::disable_service(layout, paths))
                .map_err(Failure::Refused)?
            {
                notes.push(format!("service stopped and {} removed", file.display()));
            }
        }
        ServiceStep::Keep => {}
    }
    if decided.greeting {
        setup_completion::register(&paths.state_dir).map_err(Failure::Refused)?;
    }
    if (changed || access_changed || decided.greeting)
        && let Ok(mut hub) = super::client::Client::connect(&paths.socket)
    {
        match hub.call(method::CONFIG_RELOAD, json!({}), CALL_TIMEOUT) {
            Ok(_) => notes.push("the running hub applied it".into()),
            Err(e) => notes.push(format!(
                "the running hub did not apply it ({e}); run `cataly config reload`"
            )),
        }
    }
    decided.text = text;
    Ok(())
}

/// The `--json` report.
fn report(
    paths: &Paths,
    before: &Snapshot,
    applied: bool,
    decided: &Decided,
    notes: &[String],
) -> Value {
    let text = &decided.text;
    let after = config::sha256_hex(text.as_bytes());
    let action = if before.bytes.is_none() {
        "create"
    } else if after == before.digest() {
        "keep"
    } else {
        "update"
    };
    let hub = super::client::Client::connect(&paths.socket)
        .ok()
        .and_then(|mut c| c.call(method::STATUS, json!({}), CALL_TIMEOUT).ok())
        .and_then(|v| serde_json::from_value::<Status>(v).ok());
    let summary: Vec<Value> = decided
        .items
        .iter()
        .map(|i| json!({ "item": i.what, "value": i.value, "change": i.change }))
        .collect();
    json!({
        "file": paths.config_file.display().to_string(),
        "action": action,
        "applied": applied,
        "before": before.digest(),
        "after": after,
        "valid": config::parse(text)
            .map_or_else(|e| Value::String(config::describe(&e)), |_| Value::Bool(true)),
        "summary": summary,
        "discord": decided.discord.as_ref().map(|d| d.found.report(None)),
        "backup": decided.home.as_ref().map(super::home::Home::report),
        "sources": sources(paths, text, hub.as_ref(), &after),
        "notes": notes,
    })
}

/// The snapshot of the config file and its text (a new file's header when there is none).
pub(super) fn load(paths: &Paths) -> Result<(Snapshot, String), Failure> {
    let path = &paths.config_file;
    let before = snapshot(path).map_err(Failure::Refused)?;
    let text = match &before.bytes {
        Some(b) => String::from_utf8(b.clone())
            .map_err(|_| Failure::Refused(format!("{} is not UTF-8", path.display())))?,
        None => NEW_FILE.to_string(),
    };
    Ok((before, text))
}

/// Writes one setting, already rendered as TOML, outside a setup run (`cataly service enable` pins
/// `[omp] path` and sets `[setup] service` back to `true`), under the same snapshot, validity,
/// atomic-write and read-back rules.
pub(super) fn write_one(
    paths: &Paths,
    section: &str,
    key: &str,
    rendered: &str,
) -> Result<(), String> {
    file::edit(&paths.config_file, NEW_FILE, |text| {
        Ok(set_rendered(text, section, key, rendered))
    })
    .map(drop)
}

/// Persists Cataly's configured model with the same validation as `setup --model`.
pub(crate) fn set_model(paths: &Paths, model: &str) -> Result<(), String> {
    file::edit(&paths.config_file, NEW_FILE, |text| {
        set_value(text, ("cataly", "model", "--model"), model).map_err(|f| match f {
            Failure::Usage(m) | Failure::Refused(m) | Failure::Status(_, m) => m,
            Failure::Client(e) => e.to_string(),
        })
    })
    .map(drop)
}

/// Sets the managed settings the flags name (a new file gets the ones OMP and the hub need).
pub(super) fn managed(p: &Parsed, mut text: String, creating: bool) -> Result<String, Failure> {
    for (section, key, flag) in MANAGED {
        let value = match (p.value(flag), creating, section) {
            (Some(v), _, _) => Some(v.to_string()),
            // A new file gets the managed settings OMP and the hub need, with their defaults.
            (None, true, "hub") => Some("info".to_string()),
            (None, true, "omp") => Some("omp".to_string()),
            _ => None,
        };
        if let Some(v) = value {
            text = set_value(&text, (section, key, flag), &v)?;
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_file_with_a_setting_is_valid() {
        assert!(config::parse(&set_key(NEW_FILE, "hub", "log_level", "info")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn wizard_uses_the_number_shown_in_the_omp_catalog() {
        let mut models: Vec<_> = [
            "gpt-5.6-luna",
            "gpt-6-astra",
            "gpt-6-luna",
            "gpt-6-sol",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6.3-astra",
        ]
        .iter()
        .map(|id| format!("openai-codex/{id}"))
        .collect();
        assert_eq!(recommended_index(&models), Some(7));
        let pick = |models: &[String], answers: &[&str]| {
            let (send, lines) = mpsc::channel();
            for answer in answers {
                send.send((*answer).to_owned()).unwrap();
            }
            drop(send);
            Terminal { lines }.choose_model(models).ok()
        };
        assert_eq!(
            pick(&models, &["0", "10", "9"]).as_deref(),
            Some("openai-codex/gpt-6.3-astra")
        );
        assert_eq!(pick(&models, &[""]).as_deref(), Some(""));
        assert_eq!(pick(&models, &["other/id"]).as_deref(), Some("other/id"));
        models.extend(["p/ten".into(), "p/eleven".into()]);
        assert_eq!(
            pick(&models, &["11", "n", "11"]).as_deref(),
            Some("p/eleven")
        );
        assert_eq!(pick(&models, &["N", "P", "10"]).as_deref(), Some("p/ten"));
    }

    #[cfg(unix)]
    #[test]
    fn wizard_requires_an_explicit_chat_choice_and_validates_manual_models() {
        let choose = |text: &str, answers: &[&str]| {
            let (send, lines) = mpsc::channel();
            for answer in answers {
                send.send(answer.to_string()).unwrap();
            }
            drop(send);
            let planned = config::parse(text).unwrap();
            lead(
                &planned,
                text.into(),
                &mut Vec::new(),
                Some(&Terminal { lines }),
            )
        };
        // An executable with no modelRoles output, independent of the developer's profile.
        let exe = crate::omp::resolve("true").unwrap();
        let text = file::set_omp_path("", exe.to_str().unwrap()).unwrap();
        assert!(matches!(choose(&text, &[]), Err(Failure::Refused(_))));
        assert!(matches!(
            choose(&text, &["manual", "alias"]),
            Err(Failure::Usage(_))
        ));
        assert_eq!(choose(&text, &["skip"]).ok().as_ref(), Some(&text));
        let chosen = choose(&text, &["manual", "fake/primary"]).ok().unwrap();
        assert_eq!(
            config::parse(&chosen).unwrap().lead.unwrap().model,
            "fake/primary"
        );
        assert_eq!(choose(&chosen, &["keep"]).ok(), Some(chosen));
    }

    #[test]
    fn wizard_previews_work_only_when_the_plan_changes_it() {
        let mut items = vec![Item::new("Cataly", RECOMMENDED_CHAT, true)];
        let previews_work = |items: &[Item]| {
            matches!(
                apply_prompt(items),
                Prompt::Apply {
                    sets_work_model: true,
                    ..
                }
            )
        };
        assert!(!previews_work(&items));
        items.push(Item::new("work", RECOMMENDED_CHAT, true));
        assert!(previews_work(&items));
    }

    #[test]
    fn wizard_offers_only_applicable_account_actions() {
        let models = ["a/one", "a/two", "b/one"].map(String::from);
        let offered = |saved, default| {
            let (title, selected, choices) = chat_choices(&models, saved, default, false, None);
            assert!(matches!(title, Title::Chat));
            (
                selected,
                choices
                    .into_iter()
                    .map(|choice| choice.1)
                    .collect::<Vec<_>>(),
            )
        };
        let (selected, choices) = offered(Some("custom/saved"), Some("a/one"));
        assert_eq!(selected, Some(0));
        assert_eq!(
            choices,
            ["keep", "provider:a", "provider:b", "login", "manual"]
        );
        let (selected, choices) = offered(None, Some("a/two"));
        assert_eq!(selected, Some(0));
        assert_eq!(
            choices,
            [
                "default",
                "provider:a",
                "provider:b",
                "login",
                "manual",
                "skip"
            ]
        );
        let (selected, choices) = offered(None, Some("a/missing"));
        assert_eq!(selected, None);
        assert_eq!(
            choices,
            ["provider:a", "provider:b", "login", "manual", "skip"]
        );
        let (title, selected, choices) = chat_choices(&[], None, None, false, None);
        assert!(matches!(title, Title::NoAccounts));
        assert_eq!(selected, Some(0));
        let [
            Choice(Label::Login, _),
            Choice(Label::Manual, _),
            Choice(skip, reply),
        ] = choices.as_slice()
        else {
            panic!("expected sign-in, manual entry and a way to leave chat off");
        };
        assert_eq!(reply, "skip");
        assert!(matches!(skip, Label::PanelOnly));
    }

    #[test]
    fn both_sign_ins_and_subscription_providers_fit_the_first_page() {
        let (title, _, fresh) = chat_choices(&[], None, None, true, None);
        assert!(matches!(title, Title::NoAccounts));
        assert!(matches!(fresh[0].0, Label::Login));
        assert!(matches!(fresh[1].0, Label::LoginClaude));
        assert_eq!(fresh[1].1, "login:anthropic");

        let models = [
            "a/one",
            "anthropic-api/one",
            "openai/one",
            RECOMMENDED_CHAT,
            "anthropic/chat",
            "anthropic/other",
        ]
        .map(String::from);
        let (title, selected, choices) = chat_choices(
            &models,
            Some("a/one"),
            None,
            true,
            Some(ChatAccount::Claude),
        );
        assert!(matches!(title, Title::Chat));
        assert_eq!(selected, Some(0));
        assert_eq!(
            choices.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(),
            [
                "keep",
                "provider:anthropic",
                "provider:openai-codex",
                "login",
                "login:anthropic",
                "provider:a",
                "provider:anthropic-api",
                "provider:openai",
                "manual",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_profile_can_sign_in_to_claude_alone() {
        let (send, lines) = mpsc::channel();
        for answer in ["login:anthropic", "provider:anthropic", "1"] {
            send.send(answer.into()).unwrap();
        }
        drop(send);
        let result = Terminal { lines }.choose_chat(Vec::new(), None, None, true, |account| {
            assert_eq!(account, ChatAccount::Claude);
            Ok(vec!["anthropic/chat".into()])
        });
        assert_eq!(
            result.ok(),
            Some(ChatChoice::Other("anthropic/chat".into()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn wizard_never_silently_uses_a_default_or_another_providers_model() {
        let choose = |answers: &[&str], default| {
            let (send, lines) = mpsc::channel();
            for answer in answers {
                send.send(answer.to_string()).unwrap();
            }
            drop(send);
            Terminal { lines }.choose_chat(
                vec!["anthropic/one".into(), "openai-codex/two".into()],
                None,
                Some(default),
                false,
                |account| {
                    assert_eq!(account, ChatAccount::ChatGpt);
                    assert_eq!(answers.first(), Some(&"login"));
                    Ok(vec![
                        "another/one".into(),
                        "openai-codex/new".into(),
                        RECOMMENDED_CHAT.into(),
                    ])
                },
            )
        };
        let id = "anthropic/one";
        assert!(choose(&[], id).is_err());
        assert!(choose(&["default"], "stale/missing").is_err());
        let other = |model: &str| Some(ChatChoice::Other(model.into()));
        assert_eq!(choose(&["default"], id).ok(), other(id));
        assert_eq!(choose(&["skip"], id).ok(), other(""));
        assert_eq!(
            choose(&["provider:openai-codex", "1"], id).ok(),
            other("openai-codex/two")
        );
        assert!(choose(&["provider:openai"], id).is_err());
        assert!(choose(&["login:anthropic"], id).is_err());
        assert_eq!(choose(&["login", "1"], id).ok(), other("openai-codex/new"));
        assert!(choose(&["login"], id).is_err());
        assert_eq!(
            choose(&["login", "2"], id).ok(),
            Some(ChatChoice::Recommended)
        );
        assert_eq!(
            choose(&["manual", RECOMMENDED_CHAT], id).ok(),
            other(RECOMMENDED_CHAT)
        );
    }

    #[cfg(unix)]
    #[test]
    fn account_selection_refreshes_after_each_login_and_rejects_stale_models() {
        let choose = |answers: &[&str], refreshed: &[&str]| {
            let (send, lines) = mpsc::channel();
            for answer in answers {
                send.send(answer.to_string()).unwrap();
            }
            drop(send);
            let mut expected = [ChatAccount::ChatGpt, ChatAccount::Claude].into_iter();
            Terminal { lines }.choose_chat(
                Vec::new(),
                None,
                Some("openai-codex/old"),
                true,
                |account| {
                    assert_eq!(expected.next(), Some(account));
                    Ok(match account {
                        ChatAccount::ChatGpt => vec!["openai-codex/old".into()],
                        ChatAccount::Claude => refreshed.iter().map(ToString::to_string).collect(),
                    })
                },
            )
        };
        let models = ["openai-codex/new", "anthropic/chat", "anthropic-api/other"];
        for (provider, id) in [
            ("provider:anthropic", "anthropic/chat"),
            ("provider:openai-codex", "openai-codex/new"),
        ] {
            assert_eq!(
                choose(&["login", "login:anthropic", provider, "1"], &models).ok(),
                Some(ChatChoice::Other(id.into()))
            );
        }
        for answer in ["openai-codex/new", "anthropic-api/other", "anthropic/old"] {
            assert!(
                choose(
                    &["login", "login:anthropic", "provider:anthropic", answer],
                    &models
                )
                .is_err()
            );
        }
        assert!(choose(&["login", "login:anthropic", "default"], &models).is_err());
        assert_eq!(
            choose(
                &["login", "login:anthropic", "default"],
                &["anthropic/chat", RECOMMENDED_CHAT]
            )
            .ok(),
            Some(ChatChoice::Recommended)
        );
        assert!(
            choose(
                &["login", "login:anthropic", "skip"],
                &["anthropic-api/other"]
            )
            .is_err()
        );
    }

    #[test]
    fn cli_flags_and_values_trim_and_case_fold() {
        let parse_setup = |args: &[&str]| {
            let mut words = vec!["setup".to_string()];
            words.extend(args.iter().map(|s| (*s).to_string()));
            match crate::cli::args::parse(words).unwrap() {
                crate::cli::args::Invocation::Run(p) => p,
                crate::cli::args::Invocation::Help(_) => panic!("expected Run"),
            }
        };

        let log_cfg = set_value(NEW_FILE, ("hub", "log_level", "--log-level"), " WARN ")
            .ok()
            .unwrap();
        assert_eq!(
            config::parse(&log_cfg).unwrap().hub.log_level,
            crate::log::Level::Warn
        );

        let root = crate::sys::fs::tests::scratch("setup-expect");
        let token = root.join("cataly token ");
        let tok_cfg = set_value(
            NEW_FILE,
            ("discord", "token_file", "--discord-token-file"),
            token.to_str().unwrap(),
        )
        .ok()
        .unwrap();
        assert_eq!(
            config::parse(&tok_cfg).unwrap().discord.token_file,
            Some(token)
        );

        assert_eq!(
            switch(&parse_setup(&["--approvals", " ON "]), "--approvals").ok(),
            Some(Some(true))
        );
        assert_eq!(
            switch(&parse_setup(&["--approvals", " Off "]), "--approvals").ok(),
            Some(Some(false))
        );
        assert_eq!(
            backup_repo(&parse_setup(&["--backup-repo", " owner/repo "])).ok(),
            Some(Some("owner/repo"))
        );

        let path = root.join("config.toml");
        let before = snapshot(&path).unwrap();
        assert!(check_expect(&parse_setup(&["--expect", " NONE "]), &path, &before).is_ok());
        crate::sys::fs::create_atomic(&path, log_cfg.as_bytes()).unwrap();
        let written = snapshot(&path).unwrap();
        let padded_upper = format!(" {} ", written.digest().to_ascii_uppercase());
        assert!(check_expect(&parse_setup(&["--expect", &padded_upper]), &path, &written).is_ok());
    }
}
