//! Native choices carry a protocol answer, independent of the translated label.

pub(super) type Menu = Vec<(String, String)>;

pub(super) const PAGE_SIZE: usize = 5;

pub(super) fn page_range(len: usize, page: usize) -> std::ops::Range<usize> {
    let last_page = len.saturating_sub(1) / PAGE_SIZE;
    let start = page.min(last_page) * PAGE_SIZE;
    start..start.saturating_add(PAGE_SIZE).min(len)
}

pub(super) fn chat_menu(prompt: &str, providers: &[String], korean: bool) -> Menu {
    let accounts = prompt.strip_prefix("Chat accounts: ");
    let prompt = accounts.unwrap_or(prompt);
    let mut menu = Menu::with_capacity(providers.len() + 4 + usize::from(accounts.is_some()));
    if let Some(saved) = prompt.strip_prefix("Current chat: ") {
        let label = if korean {
            "현재 모델 유지"
        } else {
            "Keep current model"
        };
        menu.push((format!("{label}\n{saved}"), "keep".into()));
    } else if let Some(default) = prompt.strip_prefix("OMP chat: ").filter(|s| !s.is_empty()) {
        let label = if korean {
            "OMP 기본 모델 그대로 쓰기"
        } else {
            "Use my OMP default"
        };
        menu.push((format!("{label}\n{default}"), "default".into()));
    }
    // On a large profile keep both browser logins and both corresponding model
    // pickers on the first page, even when the saved/default card is present.
    let providers = providers
        .iter()
        .filter_map(|model| model.split_once('/').map(|(provider, _)| provider));
    let first =
        |provider: &&str| accounts.is_none() || matches!(*provider, "openai-codex" | "anthropic");
    for provider in providers.clone().filter(first) {
        menu.push(provider_card(provider, korean));
    }
    let login = if korean {
        "ChatGPT 로그인\n브라우저에서 ChatGPT 계정으로 로그인하세요."
    } else {
        "Sign in to ChatGPT\nOpen your browser to sign in with your ChatGPT account."
    };
    menu.push((login.into(), "login".into()));
    if accounts.is_some() {
        let login = if korean {
            "Claude 로그인\n브라우저에서 Claude 계정으로 로그인하세요."
        } else {
            "Sign in to Claude\nOpen your browser to sign in with your Claude account."
        };
        menu.push((login.into(), "login:anthropic".into()));
        for provider in providers.filter(|provider| !first(provider)) {
            menu.push(provider_card(provider, korean));
        }
    }
    for (en, ko, reply) in [
        (
            "Enter a model name\nAdvanced: type the full provider/model name.",
            "모델 이름 직접 입력\n고급: 서비스/모델 형식으로 전체 이름을 입력하세요.",
            "manual",
        ),
        (
            "Discord panel only\nSet up the panel without turning on chat.",
            "Discord 상황판만 연결\n채팅은 켜지 않고 상황판만 설정해요.",
            "skip",
        ),
    ] {
        if reply != "skip" || !prompt.starts_with("Current chat:") {
            menu.push(((if korean { ko } else { en }).into(), reply.into()));
        }
    }
    menu
}

fn provider_card(provider: &str, korean: bool) -> (String, String) {
    let name = match provider {
        "openai-codex" => "ChatGPT (OpenAI Codex)",
        "anthropic" => "Claude (Anthropic)",
        "openai" => "OpenAI API",
        "anthropic-api" => "Anthropic API",
        other => other,
    };
    let hint = match (korean, provider) {
        (true, "openai" | "anthropic-api") => {
            "OMP에 연결한 계정으로 모델 선택 · 별도 요금이 발생할 수 있어요"
        }
        (false, "openai" | "anthropic-api") => {
            "Pick a model for the account linked to OMP. Extra charges may apply."
        }
        (true, _) => "OMP에 연결한 계정으로 사용할 모델을 고르세요",
        (false, _) => "Choose a model for the account linked to OMP.",
    };
    (format!("{name}\n{hint}"), format!("provider:{provider}"))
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
    fn second_page_selection_tracks_the_optional_default() {
        let providers = ["a/1", "b/2", "c/3", "d/4", "e/5", "f/6"].map(String::from);
        for korean in [true, false] {
            let options = chat_menu("OMP chat: a/1", &providers, korean);
            let second = &options[page_range(options.len(), 1)];
            assert_eq!(second[0].1, "provider:e");
            assert_eq!(second[2].1, "login");
            let options = chat_menu("OMP chat: ", &providers, korean);
            let second = &options[page_range(options.len(), 1)];
            assert_eq!(second[0].1, "provider:f");
            assert_eq!(second[1].1, "login");
            assert_eq!(second[3].1, "skip");
        }
    }

    #[test]
    fn both_sign_ins_and_connected_accounts_fit_the_first_page() {
        let providers = [
            "a/1",
            "anthropic-api/2",
            "openai/3",
            "d/4",
            "e/5",
            "anthropic/6",
            "openai-codex/7",
        ]
        .map(String::from);
        for korean in [true, false] {
            let fresh = chat_menu("Chat accounts: OMP chat: ", &[], korean);
            assert_eq!(fresh[0].1, "login");
            assert_eq!(fresh[1].1, "login:anthropic");
            assert_eq!(fresh[2].1, "manual");
            assert_eq!(fresh[3].1, "skip");
            let saved = chat_menu("Chat accounts: Current chat: a/1", &providers, korean);
            let first = &saved[page_range(saved.len(), 0)];
            assert_eq!(first[0].1, "keep");
            assert_eq!(first[1].1, "provider:anthropic");
            assert_eq!(first[2].1, "provider:openai-codex");
            assert_eq!(first[3].1, "login");
            assert_eq!(first[4].1, "login:anthropic");
            assert!(saved.iter().any(|(_, reply)| reply == "provider:openai"));
            assert!(!saved.iter().any(|(_, reply)| reply == "skip"));
            let legacy = chat_menu("OMP chat: a/1", &providers, korean);
            assert!(!legacy.iter().any(|(_, reply)| reply == "login:anthropic"));
        }
    }

    #[test]
    fn account_cards_distinguish_api_charges_from_browser_login() {
        let providers = [
            "anthropic/one",
            "anthropic-api/two",
            "openai-codex/three",
            "openai/four",
        ]
        .map(String::from);
        for (korean, warning) in [(true, "별도 요금"), (false, "Extra charges")] {
            let options = chat_menu("OMP chat: anthropic/one", &providers, korean);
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
            assert_eq!(options.last().unwrap().1, "skip");
            let empty = chat_menu("OMP chat: ", &[], korean);
            assert_eq!(empty.first().unwrap().1, "login");
            let saved = chat_menu("Current chat: custom/id", &[], korean);
            assert_eq!(saved[0].1, "keep");
            assert!(saved[0].0.ends_with("\ncustom/id"));
            assert!(!saved.iter().any(|(_, value)| value == "skip"));
        }
    }
}
