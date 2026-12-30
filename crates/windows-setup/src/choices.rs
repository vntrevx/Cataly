//! Native choices carry a protocol answer, independent of the translated label.

use crate::prompt::{Choice, Label, Prompt, RECOMMENDED_CHAT};

pub(super) type Menu = Vec<(String, String)>;

pub(super) const PAGE_SIZE: usize = 5;

pub(super) fn page_range(len: usize, page: usize) -> std::ops::Range<usize> {
    let last_page = len.saturating_sub(1) / PAGE_SIZE;
    let start = page.min(last_page) * PAGE_SIZE;
    start..start.saturating_add(PAGE_SIZE).min(len)
}

pub(super) fn decode_choice(text: &str) -> Option<Choice<String>> {
    let choice = serde_json::from_str::<Choice<String>>(text).ok()?;
    if choice
        .1
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    match &choice.0 {
        Label::Model if !choice.1.contains('/') => None,
        Label::Provider(name) | Label::KeepChat(name) | Label::DefaultChat(name)
            if name.chars().any(char::is_control) =>
        {
            None
        }
        _ => Some(choice),
    }
}

pub(super) fn decode_prompt(text: &str) -> Option<Prompt<String>> {
    let prompt = serde_json::from_str::<Prompt<String>>(text).ok()?;
    let valid = |value: &str| !value.chars().any(char::is_control);
    let ok = match &prompt {
        Prompt::Apply { yes, no, .. } => valid(yes) && valid(no),
        Prompt::CodexRequired { retry, skip } => valid(retry) && valid(skip),
        Prompt::CodexSignIn(value)
        | Prompt::ClaudeComplete(value)
        | Prompt::MessageContent(value) => valid(value),
        Prompt::Menu { .. } | Prompt::Field(_) | Prompt::Secret(_) | Prompt::ClaudeCode => true,
    };
    ok.then_some(prompt)
}

fn provider_card(provider: &str, korean: bool) -> String {
    let name = match provider {
        "agy" => "Google Antigravity",
        "openai-codex" => "ChatGPT (OpenAI Codex)",
        "anthropic" => "Claude (Anthropic)",
        "openai" => "OpenAI API",
        "anthropic-api" => "Anthropic API",
        other => other,
    };
    let hint = match (korean, provider) {
        (true, "agy") => "agy login으로 연결한 Google 계정에서 모델을 고르세요",
        (false, "agy") => "Choose a model for the Google account signed in with agy login.",
        (true, "openai" | "anthropic-api") => {
            "OMP에 연결한 계정으로 모델 선택 · 별도 요금이 발생할 수 있어요"
        }
        (false, "openai" | "anthropic-api") => {
            "Pick a model for the account linked to OMP. Extra charges may apply."
        }
        (true, _) => "OMP에 연결한 계정으로 사용할 모델을 고르세요",
        (false, _) => "Choose a model for the account linked to OMP.",
    };
    format!("{name}\n{hint}")
}

pub(super) fn localize(Choice(label, value): Choice<String>, korean: bool) -> (String, String) {
    let tr = |en: &'static str, ko: &'static str| if korean { ko } else { en };
    let text = match label {
        Label::KeepChat(model) => {
            format!("{}\n{model}", tr("Keep current model", "현재 모델 유지"))
        }
        Label::DefaultChat(model) if model == RECOMMENDED_CHAT => {
            format!("{}\n{model}", tr("Recommended by Cataly", "Cataly 추천"))
        }
        Label::DefaultChat(model) => format!(
            "{}\n{model}",
            tr("Use my OMP default", "OMP 기본 모델 그대로 쓰기")
        ),
        Label::Provider(name) => provider_card(&name, korean),
        Label::Model => value.split_once('/').map_or_else(
            || value.clone(),
            |(provider, name)| {
                if value == RECOMMENDED_CHAT {
                    format!("{name} ({})\n{provider}", tr("recommended", "추천"))
                } else {
                    format!("{name}\n{provider}")
                }
            },
        ),
        Label::Login => tr(
            "Sign in to ChatGPT\nOpen your browser to sign in with your ChatGPT account.",
            "ChatGPT 로그인\n브라우저에서 ChatGPT 계정으로 로그인하세요.",
        )
        .into(),
        Label::LoginClaude => tr(
            "Sign in to Claude\nOpen your browser to sign in with your Claude (Anthropic) account.",
            "Claude 로그인\n브라우저에서 Claude(Anthropic) 계정으로 로그인하세요.",
        )
        .into(),
        Label::Manual => tr(
            "Enter a model name\nAdvanced: type the full provider/model name.",
            "모델 이름 직접 입력\n고급: 서비스/모델 형식으로 전체 이름을 입력하세요.",
        )
        .into(),
        Label::PanelOnly => tr(
            "Discord panel only\nSet up the panel without turning on chat.",
            "Discord 상황판만 연결\n채팅은 켜지 않고 상황판만 설정해요.",
        )
        .into(),
        Label::UseOmp => tr("Set up OMP for chat", "채팅에 쓸 OMP 준비하기").into(),
        Label::SkipOmp => tr(
            "Skip OMP setup\nContinue with Discord. Signed-in Antigravity models remain available.",
            "OMP 설정 건너뛰기\nDiscord 연결을 계속합니다. 로그인한 Antigravity 모델은 사용할 수 있어요.",
        )
        .into(),
        Label::Start => tr("Start chat now", "지금 채팅 시작").into(),
        Label::LeaveOff => tr("Leave chat off", "채팅을 켜지 않기").into(),
        Label::KeepVoice => tr(
            "Keep current setting (off if new)",
            "그대로 두기 (처음이면 음성 끄기)",
        )
        .into(),
        Label::Codex => tr("Codex subscription", "Codex 구독").into(),
        Label::OpenAi => "OpenAI API".into(),
        Label::Gemini => "Gemini API".into(),
        Label::Off => tr("Off", "음성 끄기").into(),
        Label::KeepJoin => tr(
            "Keep current setting (manual if new)",
            "그대로 두기 (처음이면 수동)",
        )
        .into(),
        Label::Automatic => tr(
            "Automatically join me for conversation",
            "자동으로 통화 시작",
        )
        .into(),
        Label::ManualJoin => tr("Manual only: /voice start", "직접 시작: /voice start").into(),
    };
    (text, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_clamp_to_the_last_nonempty_page() {
        assert_eq!(page_range(0, 1), 0..0);
        assert_eq!(page_range(5, 1), 0..5);
        assert_eq!(page_range(6, 0), 0..5);
        assert_eq!(page_range(6, 1), 5..6);
        assert_eq!(page_range(10, usize::MAX), 5..10);
        assert_eq!(page_range(11, 2), 10..11);
    }

    #[test]
    fn page_selection_uses_only_supplied_values_in_either_language() {
        let records = [
            Choice(Label::KeepChat("custom/id"), "current"),
            Choice(Label::Provider("a"), "first"),
            Choice(Label::Provider("b"), "second"),
            Choice(Label::Provider("c"), "third"),
            Choice(Label::Provider("d"), "fourth"),
            Choice(Label::Provider("e"), "fifth"),
            Choice(Label::Manual, "enter"),
        ];
        for korean in [true, false] {
            let options: Menu = records
                .iter()
                .map(|record| {
                    let text = serde_json::to_string(record).unwrap();
                    localize(decode_choice(&text).unwrap(), korean)
                })
                .collect();
            assert!(options[0].0.ends_with("\ncustom/id"));
            assert_eq!(options[0].1, "current");
            let second = &options[page_range(options.len(), 1)];
            assert_eq!(second[0].1, "fifth");
            assert_eq!(second[1].1, "enter");
            assert_eq!(second.len(), 2);
        }
    }

    #[test]
    fn malformed_options_cannot_submit_multiple_answers() {
        for record in [
            Choice(Label::Model, "invalid"),
            Choice(Label::Model, "a/b\tc"),
            Choice(Label::Provider("a"), "one\nstart"),
        ] {
            assert!(decode_choice(&serde_json::to_string(&record).unwrap()).is_none());
        }
        assert!(decode_prompt(r#"{"CodexSignIn":"\nstart"}"#).is_none());
        assert!(decode_prompt("Current chat: fake/primary").is_none());
    }

    #[test]
    fn recommendation_distinguishes_codex_from_the_api_in_both_menus() {
        for (korean, hint) in [(true, "추천"), (false, "recommended")] {
            let shortcut = Choice(
                Label::DefaultChat(RECOMMENDED_CHAT.into()),
                "default".into(),
            );
            let (label, reply) = localize(shortcut, korean);
            assert!(label.to_lowercase().contains(hint));
            assert!(label.ends_with(RECOMMENDED_CHAT));
            assert_eq!(reply, "default");
            for model in [RECOMMENDED_CHAT, "openai/gpt-6.2-sol"] {
                let (label, reply) = localize(Choice(Label::Model, model.into()), korean);
                assert_eq!(label.contains(hint), model == RECOMMENDED_CHAT);
                assert_eq!(reply, model);
            }
        }
    }

    #[test]
    fn both_sign_ins_and_connected_accounts_fit_the_first_page() -> Result<(), &'static str> {
        let chat_menu = |prompt: &str, providers: &[&str], korean| {
            let mut questions = crate::protocol::Questions::default();
            let mut menu = Menu::new();
            let mut add = |choice| menu.push(localize(choice, korean));
            for model in providers {
                questions.decode("M", model, &mut add)?;
            }
            questions.decode("P", prompt, add)?;
            Ok::<_, &'static str>(menu)
        };
        let providers = [
            "a/1",
            "anthropic-api/2",
            "openai/3",
            "d/4",
            "e/5",
            "anthropic/6",
            "openai-codex/7",
        ];
        for korean in [true, false] {
            let fresh = chat_menu("Chat accounts: OMP chat: ", &[], korean)?;
            assert_eq!(fresh[0].1, "login");
            assert_eq!(fresh[1].1, "login:anthropic");
            assert_eq!(fresh[2].1, "manual");
            assert_eq!(fresh[3].1, "skip");
            let saved = chat_menu("Chat accounts: Current chat: a/1", &providers, korean)?;
            let first = &saved[page_range(saved.len(), 0)];
            assert_eq!(first[0].1, "keep");
            assert_eq!(first[1].1, "provider:anthropic");
            assert_eq!(first[2].1, "provider:openai-codex");
            assert_eq!(first[3].1, "login");
            assert_eq!(first[4].1, "login:anthropic");
            assert!(saved.iter().any(|(_, reply)| reply == "provider:openai"));
            assert!(!saved.iter().any(|(_, reply)| reply == "skip"));
            let legacy = chat_menu("OMP chat: a/1", &providers, korean)?;
            assert!(!legacy.iter().any(|(_, reply)| reply == "login:anthropic"));
            let second = &legacy[page_range(legacy.len(), 1)];
            assert_eq!(second[0].1, "provider:e");
            assert_eq!(second[3].1, "login");
            let no_default = chat_menu("OMP chat: ", &providers, korean)?;
            let second = &no_default[page_range(no_default.len(), 1)];
            assert_eq!(second[0].1, "provider:anthropic");
            assert_eq!(second[2].1, "login");
            assert_eq!(second[4].1, "skip");
        }
        Ok(())
    }

    #[test]
    fn account_cards_distinguish_api_charges_from_browser_login() {
        for (korean, warning) in [(true, "별도 요금"), (false, "Extra charges")] {
            let options = [
                Choice(Label::DefaultChat("anthropic/one".into()), "default".into()),
                Choice(
                    Label::Provider("anthropic".into()),
                    "provider:anthropic".into(),
                ),
                Choice(
                    Label::Provider("openai-codex".into()),
                    "provider:openai-codex".into(),
                ),
                Choice(
                    Label::Provider("anthropic-api".into()),
                    "provider:anthropic-api".into(),
                ),
                Choice(Label::Provider("openai".into()), "provider:openai".into()),
                Choice(Label::Login, "login".into()),
                decode_choice(r#"["LoginClaude","login:anthropic"]"#).unwrap(),
            ]
            .map(|choice| localize(choice, korean));
            let card = |reply: &str| {
                options
                    .iter()
                    .find(|(_, value)| value == reply)
                    .unwrap()
                    .0
                    .split_once('\n')
                    .unwrap()
            };
            assert_eq!(card("default").1, "anthropic/one");
            assert_eq!(card("provider:anthropic").0, "Claude (Anthropic)");
            assert_eq!(card("provider:openai-codex").0, "ChatGPT (OpenAI Codex)");
            for reply in ["provider:anthropic-api", "provider:openai"] {
                let (title, hint) = card(reply);
                assert!(title.ends_with(" API"));
                assert!(hint.contains(warning));
            }
            assert!(!card("login").1.contains(warning));
            let (title, hint) = card("login:anthropic");
            let login = if korean {
                "Claude 로그인"
            } else {
                "Sign in to Claude"
            };
            assert_eq!(title, login);
            assert!(hint.contains("Anthropic"));
            assert!(!hint.contains(warning));
        }
    }
}
