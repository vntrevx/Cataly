//! Decode the verified CLI's questions before they reach the native controls. A held
//! upgrade must still be able to change OMP with the installed 0.2.31/32 CLI.

use crate::choices::{decode_choice, decode_prompt};
use crate::prompt::{Choice, Credential, Field, Label, Prompt, Title};

#[derive(Default)]
pub(super) struct Questions {
    structured: Option<bool>,
    models: Vec<String>,
    asked_token: bool,
}

const INVALID: &str = "Cataly returned an invalid setup question.";

impl Questions {
    /// O/Q and M/P/S are separate protocols, not fallbacks for malformed records.
    /// Stream options as before; only legacy M needs the next P to identify its menu.
    pub(super) fn decode(
        &mut self,
        kind: &str,
        text: &str,
        mut offer: impl FnMut(Choice<String>),
    ) -> Result<Option<Prompt<String>>, &'static str> {
        let structured = matches!(kind, "O" | "Q");
        if *self.structured.get_or_insert(structured) != structured {
            return Err(INVALID);
        }
        match kind {
            "O" => offer(decode_choice(text).ok_or(INVALID)?),
            "Q" => return decode_prompt(text).map(Some).ok_or(INVALID),
            _ if text.chars().any(char::is_control) => return Err(INVALID),
            "M" if model_id(text) => self.models.push(text.to_owned()),
            "P" => return self.plain(text, offer).map(Some).ok_or(INVALID),
            "S" if self.models.is_empty() => {
                let key = match text {
                    "Paste your Discord bot token:" | "Bot token (not shown):" => {
                        Credential::DiscordToken {
                            rejected: std::mem::replace(&mut self.asked_token, true),
                        }
                    }
                    "Paste your openai voice API key. Blank: skip voice changes." => {
                        Credential::OpenAiKey
                    }
                    "Paste your gemini voice API key. Blank: skip voice changes." => {
                        Credential::GeminiKey
                    }
                    _ => return Err(INVALID),
                };
                return Ok(Some(Prompt::Secret(key)));
            }
            _ => return Err(INVALID),
        }
        Ok(None)
    }

    fn plain(
        &mut self,
        text: &str,
        mut offer: impl FnMut(Choice<String>),
    ) -> Option<Prompt<String>> {
        if text == "Chat model: number or provider/id. Leave blank for panel only:" {
            let selected = (self.models.len() == 1).then_some(0);
            if self.models.is_empty() {
                return None;
            }
            for model in self.models.drain(..) {
                offer(Choice(Label::Model, model));
            }
            return Some(Prompt::Menu {
                title: Title::Model,
                selected,
            });
        }
        let saved = text.strip_prefix("Current chat: ");
        if let Some(model) = saved.or_else(|| text.strip_prefix("OMP chat: ")) {
            let mut title = Title::Chat;
            let mut selected = Some(0);
            if !model.is_empty() {
                if !model_id(model) {
                    return None;
                }
                offer(if saved.is_some() {
                    Choice(Label::KeepChat(model.into()), "keep".into())
                } else {
                    Choice(Label::DefaultChat(model.into()), "default".into())
                });
            } else if saved.is_some() {
                return None;
            } else if self.models.is_empty() {
                title = Title::NoAccounts;
            } else {
                selected = None;
            }
            // The old CLI sends one representative model per provider, not a catalog.
            for model in self.models.drain(..) {
                let (provider, _) = model.split_once('/')?;
                offer(Choice(
                    Label::Provider(provider.into()),
                    format!("provider:{provider}"),
                ));
            }
            offer(Choice(Label::Login, "login".into()));
            offer(Choice(Label::Manual, "manual".into()));
            if saved.is_none() {
                offer(Choice(Label::PanelOnly, "skip".into()));
            }
            return Some(Prompt::Menu { title, selected });
        }
        if !self.models.is_empty() {
            return None;
        }
        legacy_input(text, |label, value| offer(Choice(label, value.into())))
    }
}

fn model_id(text: &str) -> bool {
    text.split_once('/')
        .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty())
        && !text.chars().any(char::is_whitespace)
}

fn legacy_input(text: &str, mut add: impl FnMut(Label<String>, &str)) -> Option<Prompt<String>> {
    let menu = |title| Prompt::Menu {
        title,
        selected: Some(0),
    };
    Some(match text {
        s if s.starts_with("Repair OMP?")
            || s.starts_with("Install OMP?")
            || s.starts_with("Use local OMP?") =>
        {
            add(Label::UseOmp, "yes");
            add(Label::SkipOmp, "skip");
            menu(if s.starts_with("Use local OMP?") {
                Title::LocalOmp
            } else {
                Title::DownloadOmp
            })
        }
        s if s.starts_with("Start chat?") => {
            add(Label::Start, "start");
            add(Label::LeaveOff, "skip");
            Prompt::Menu {
                title: Title::StartChat,
                selected: None,
            }
        }
        s if s.starts_with("Discord voice:") => {
            add(Label::KeepVoice, "");
            add(Label::Codex, "Codex");
            add(Label::OpenAi, "OpenAI");
            add(Label::Gemini, "Gemini");
            add(Label::Off, "Off");
            menu(Title::Voice)
        }
        s if s.starts_with("Codex auto-join:") => {
            add(Label::KeepJoin, "");
            add(Label::Automatic, "on");
            add(Label::ManualJoin, "off");
            menu(Title::AutoJoin)
        }
        "Apply these changes? [Y/n]" => Prompt::Apply {
            yes: "y".into(),
            no: "n".into(),
            sets_work_model: false,
        },
        "Select Continue after saving the change in Discord." | "Press Enter once it is on:" => {
            Prompt::MessageContent(String::new())
        }
        s if s.starts_with("Codex CLI required:") => Prompt::CodexRequired {
            retry: "retry".into(),
            skip: "skip".into(),
        },
        s if s.starts_with("Codex sign-in:") => Prompt::CodexSignIn(String::new()),
        "Enter a chat model (provider/id) or leave blank to skip:" => {
            Prompt::Field(Field::ChatModel)
        }
        "Voice channel name or ID. Blank: use the saved channel or choose automatically." => {
            Prompt::Field(Field::VoiceChannel)
        }
        "Daily call limit in minutes (1-1440). Blank: keep current or default." => {
            Prompt::Field(Field::DailyMinutes)
        }
        "Daily spending limit in USD. Blank: keep current or default." => {
            Prompt::Field(Field::DailySpending)
        }
        "Your Discord user ID (Discord settings, Advanced, Developer Mode on; then right-click your name, Copy User ID):" => {
            Prompt::Field(Field::DiscordOwner)
        }
        s if s
            .strip_prefix("Which one is yours? [1-")
            .and_then(|range| range.strip_suffix(']'))
            .is_some_and(|end| end.parse::<usize>().is_ok()) =>
        {
            Prompt::Field(Field::DiscordServer)
        }
        _ => return None,
    })
}

pub(super) enum Completion {
    Panel(String),
    Home(String),
    Unconfirmed(String),
}

pub(super) struct Link<'a> {
    pub(super) url: &'a str,
    pub(super) heading: &'static str,
    pub(super) button: &'static str,
}

impl Completion {
    pub(super) fn parse(kind: &str, text: &str) -> Option<Self> {
        if kind == "W" && !text.trim().is_empty() {
            return Some(Self::Unconfirmed(text.into()));
        }
        let mut parts = text
            .strip_prefix("https://discord.com/channels/")?
            .split('/');
        let id = |p: &str| !p.is_empty() && p.bytes().all(|byte| byte.is_ascii_digit());
        if !id(parts.next()?) || !id(parts.next()?) {
            return None;
        }
        match (kind, parts.next()) {
            ("H", None) => Some(Self::Home(text.into())),
            ("D", Some(message)) if id(message) && parts.next().is_none() => {
                Some(Self::Panel(text.into()))
            }
            _ => None,
        }
    }

    pub(super) fn link(&self, korean: bool) -> Option<Link<'_>> {
        let (url, heading, button) = match (self, korean) {
            (Self::Panel(url), false) => (url, "Discord panel connected", "Open Discord Panel"),
            (Self::Panel(url), true) => (url, "Discord 상황판이 연결됐어요", "Discord 상황판 열기"),
            (Self::Home(url), false) => (
                url,
                "Discord home channel configured",
                "Open Discord Home Channel",
            ),
            (Self::Home(url), true) => (url, "Discord 대화방을 설정했어요", "Discord 대화방 열기"),
            (Self::Unconfirmed(_), _) => return None,
        };
        Some(Link {
            url,
            heading,
            button,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_upgrade_can_repair_omp_keep_the_saved_model_and_apply() -> Result<(), &'static str> {
        let mut questions = Questions::default();
        let mut record = |kind: &str, text: &str| {
            let mut replies = Vec::new();
            let prompt = questions.decode(kind, text, |choice| replies.push(choice.1))?;
            Ok::<_, &'static str>((prompt, replies))
        };
        let (prompt, options) = record(
            "P",
            "Repair OMP? Cannot verify OMP. Download and verify OMP 19.6.0 (331 MB) for Cataly without replacing your OMP?",
        )?;
        assert!(matches!(
            prompt,
            Some(Prompt::Menu {
                title: Title::DownloadOmp,
                selected: Some(0)
            })
        ));
        assert_eq!(options, ["yes", "skip"]);
        record("M", "account/alternate")?;
        let (_, options) = record("P", "Current chat: account/saved")?;
        assert_eq!(options, ["keep", "provider:account", "login", "manual"]);
        let (_, options) = record(
            "P",
            "Discord voice: 1 OpenAI API, 2 Gemini API, 3 Codex subscription, 0 off. Blank: keep current setting (off if new).",
        )?;
        assert_eq!(options, ["", "Codex", "OpenAI", "Gemini", "Off"]);
        assert!(matches!(
            record("P", "Apply these changes? [Y/n]")?.0,
            Some(Prompt::Apply { yes, no, .. }) if yes == "y" && no == "n"
        ));
        let (prompt, options) = record(
            "P",
            "Start chat? 3 waiting. Resuming may process queued messages and use your account.",
        )?;
        assert!(matches!(
            prompt,
            Some(Prompt::Menu {
                title: Title::StartChat,
                selected: None
            })
        ));
        assert_eq!(options, ["start", "skip"]);
        Ok(())
    }

    #[test]
    fn legacy_provider_examples_do_not_leak_into_model_choices() -> Result<(), &'static str> {
        let mut questions = Questions::default();
        let mut replies = Vec::new();
        let mut offer = |choice: Choice<String>| replies.push(choice.1);
        questions.decode("M", "a/one", &mut offer)?;
        questions.decode("M", "b/two", &mut offer)?;
        questions.decode("P", "OMP chat: b/other", &mut offer)?;
        assert_eq!(
            replies,
            [
                "default",
                "provider:a",
                "provider:b",
                "login",
                "manual",
                "skip"
            ]
        );
        replies.clear();
        let mut offer = |choice: Choice<String>| replies.push(choice.1);
        questions.decode("M", "b/selected", &mut offer)?;
        let prompt = questions.decode(
            "P",
            "Chat model: number or provider/id. Leave blank for panel only:",
            offer,
        )?;
        assert!(matches!(
            prompt,
            Some(Prompt::Menu {
                title: Title::Model,
                selected: Some(0)
            })
        ));
        assert_eq!(replies, ["b/selected"]);
        Ok(())
    }

    #[test]
    fn legacy_secrets_require_hidden_fields_and_cannot_mix_with_json() -> Result<(), &'static str> {
        let token = "Paste your Discord bot token:";
        let key = "Paste your openai voice API key. Blank: skip voice changes.";
        let mut questions = Questions::default();
        let mut decode = |kind, text| questions.decode(kind, text, |_| {});
        for rejected in [false, true] {
            assert!(matches!(
                decode("S", token)?,
                Some(Prompt::Secret(Credential::DiscordToken { rejected: actual })) if actual == rejected
            ));
        }
        assert!(matches!(
            decode("S", key)?,
            Some(Prompt::Secret(Credential::OpenAiKey))
        ));
        assert!(decode("Q", r#"{"Field":"ChatModel"}"#).is_err());
        for (kind, text) in [
            ("P", token),
            ("P", key),
            ("S", "Apply these changes? [Y/n]"),
            ("M", "account/model\nstart"),
            ("P", "Current chat: a/b\tstart"),
            ("Q", "Apply these changes? [Y/n]"),
        ] {
            assert!(Questions::default().decode(kind, text, |_| {}).is_err());
        }
        let mut typed = Questions::default();
        assert!(matches!(
            typed.decode("Q", r#"{"Apply":{"yes":"accept","no":"decline"}}"#, |_| {})?,
            Some(Prompt::Apply { yes, no, sets_work_model: false }) if yes == "accept" && no == "decline"
        ));
        assert!(typed.decode("S", token, |_| {}).is_err());
        Ok(())
    }

    #[test]
    fn home_and_panel_links_require_distinct_discord_destinations() -> Result<(), &'static str> {
        let home = "https://discord.com/channels/123/456";
        let panel = "https://discord.com/channels/123/456/789";
        let channel = Completion::parse("H", home).ok_or("missing channel")?;
        let message = Completion::parse("D", panel).ok_or("missing message")?;
        for (korean, word) in [(false, "panel"), (true, "상황판")] {
            let link = channel.link(korean).ok_or("missing home link")?;
            assert_eq!(link.url, home);
            assert!(!link.heading.contains(word));
            assert!(!link.button.to_lowercase().contains(word));
            let link = message.link(korean).ok_or("missing panel link")?;
            assert_eq!(link.url, panel);
            assert!(link.heading.contains(word));
            assert!(link.button.to_lowercase().contains(word));
        }
        assert!(Completion::parse("D", home).is_none());
        assert!(Completion::parse("H", panel).is_none());
        let warning = Completion::parse("W", home).ok_or("missing warning")?;
        assert!(warning.link(false).is_none());
        assert!(matches!(warning, Completion::Unconfirmed(reason) if reason == home));
        for url in [
            "http://discord.com/channels/123/456",
            "https://discord.com@evil.test/channels/123/456",
            "https://discord.com/channels/123/456?x=y",
            "https://discord.com/channels/123/456/",
            "https://discord.com/channels/123/456/789/012",
            "https://discord.com/channels/123/456/not-a-message",
        ] {
            assert!(Completion::parse("D", url).is_none());
            assert!(Completion::parse("H", url).is_none());
        }
        Ok(())
    }
}
