//! Names and texts of the bots' rooms, as the owner and the bots read them.

use super::peer;
use crate::config::Language;
use crate::lanes::attach::File;
use crate::relay::discord::bots::NAME_MAX;

/// A longer answer comes as a file, with its start in the thread (characters).
const LONG: usize = 6_000;
const LONG_SHOWN: usize = 1_500;
/// The longest title made from the owner's words (characters).
const TITLE: usize = 60;

/// A bot the owner has not named goes by its Bot Hub name: `gemini-agent` is "Gemini Agent".
pub(super) fn plain_name(bot: &str) -> String {
    let words: Vec<String> = bot
        .split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut letters = w.chars();
            letters.next().map_or_else(String::new, |first| {
                first.to_uppercase().collect::<String>() + letters.as_str()
            })
        })
        .collect();
    words.join(" ")
}

/// Whether `word` calls a bot by this name, as he wrote it or as Discord writes its channel, and in
/// Korean also as one calls out to it ("민지야").
pub(super) fn calls(word: &str, name: &str) -> bool {
    let plain = |s: &str| s.trim().to_lowercase().replace('-', " ");
    let name = plain(name);
    !name.is_empty()
        && plain(word)
            .strip_prefix(&name)
            .is_some_and(|rest| matches!(rest, "" | "야" | "아"))
}

/// Splits "REM17, look at this" after the name; `None` without words to follow it.
pub(super) fn address(text: &str) -> Option<(&str, &str)> {
    let (name, words) = text.split_once([',', ':', '，', '：'])?;
    let words = words.trim_start();
    (!words.is_empty() && !name.contains('\n') && name.chars().count() <= NAME_MAX)
        .then_some((name, words))
}

/// What the bots' category is called until the owner renames it.
pub(super) fn category_name(language: Language) -> &'static str {
    match language {
        Language::Korean => "봇허브",
        Language::English => "Bot Hub",
    }
}

/// What Discord shows on top of a bot's channel. It leaves out the bot's name, which can change.
pub(super) fn channel_topic(language: Language) -> &'static str {
    match language {
        Language::Korean => {
            "이 봇이 맡은 작업이 스레드로 모입니다. 여기에 글을 쓰면 봇이 새 스레드에서 답합니다. 채널 이름을 바꾸면 봇 이름도 바뀝니다."
        }
        Language::English => {
            "This bot's work, one thread per task. Write here and it answers in a new thread. Rename \
             the channel to rename the bot."
        }
    }
}

/// The start of the owner's words, as the title of the thread they open.
pub(super) fn title_of(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut title: String = line.chars().take(TITLE).collect();
    if line.chars().count() > TITLE {
        title.push('…');
    }
    Some(title)
}

pub(super) fn clip(text: &str, bytes: usize) -> String {
    const CUT: &str = " (cut)";
    if text.len() <= bytes {
        return text.to_string();
    }
    let Some(space) = bytes.checked_sub(CUT.len()) else {
        return String::new();
    };
    let end = text.floor_char_boundary(space);
    format!("{}{CUT}", text.get(..end).unwrap_or_default())
}

/// Bot Hub takes no longer request.
pub(super) fn fits(text: &str) -> Result<(), String> {
    let most = peer::REQUEST_BYTES;
    if text.contains('\0') {
        return Err("Bot Hub cannot receive a NUL character".into());
    }
    if text.len() > most {
        return Err(format!(
            "Bot Hub takes requests of up to {most} bytes and this one has {}; send it in parts",
            text.len()
        ));
    }
    Ok(())
}

/// A bot's answer as the thread shows it, with how long it took; a long one as a file.
pub(super) fn answer(bot: &str, text: &str, seconds: i64) -> (String, Option<File>) {
    let took = if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {}s", seconds / 60, seconds % 60)
    };
    let foot = format!("-# {bot} · {took}");
    if text.chars().count() <= LONG {
        return (format!("{text}\n{foot}"), None);
    }
    let mut start: String = text.chars().take(LONG_SHOWN).collect();
    start.push('…');
    if start.matches("```").count() % 2 == 1 {
        start.push_str("\n```");
    }
    let file = File {
        name: "answer.md".into(),
        mime: "text/markdown",
        bytes: text.as_bytes().to_vec(),
    };
    (format!("{start}\n{foot}"), Some(file))
}

/// Cataly's word in the thread that a bot gave no answer.
pub(super) fn no_answer(name: &str, bot: &str, code: &str, language: Language) -> String {
    let why = trouble(code, bot, language);
    match language {
        Language::Korean => format!("{name}에게서 답을 받지 못했습니다. {why}\n-# {code}"),
        Language::English => format!("No answer from {name}. {why}\n-# {code}"),
    }
}

/// Cataly's word in the thread that `[outgoing]` keeps a bot's answer out of it.
pub(super) fn held_back(name: &str, language: Language) -> String {
    match language {
        Language::Korean => format!(
            "{name}의 답에 `[outgoing]`에서 막아 둔 말이 있어 여기에 올리지 않았습니다. 카탈리에게 물어보면 내용을 알려 드립니다."
        ),
        Language::English => format!(
            "{name}'s answer has something that `[outgoing]` blocks, so it is not shown here. Ask \
             Cataly what it says."
        ),
    }
}

/// Bot Hub cannot tell whether the request reached one of the bot's accounts and holds that account.
/// The bot itself goes on, so nobody has to lift anything.
pub(super) const UNCONFIRMED: &str = "uncertain_account";

/// Neither another account nor the next bot should take over this request.
pub(super) fn stops_request(code: &str) -> bool {
    matches!(
        code,
        "quota_exhausted" | "login_required" | "modu_login_required"
    )
}

/// Only the owner lifts these, in Bot Hub or in the bot's own app.
pub(super) fn needs_owner(code: &str) -> bool {
    if stops_request(code) {
        return true;
    }
    matches!(
        code,
        "uncertain"
            | "route_paused"
            | "accounts_paused"
            | "accounts_unavailable"
            | "account_hold_unnamed"
            | "upstream_account_paused"
            | "gemini_gateway_auth"
            | "modu_gateway_auth"
            | "wrong_provider"
            | "unknown_account"
            | "gemini_pool_requires_account"
            | "modu_pool_requires_account"
            | "gemini_agent_not_configured"
            | "gemini_agent_billing_disabled"
            | "provider_preflight"
            | "dots_not_active"
            | "dots_needs_attention"
            | "duet_credit_source_unverified"
            | "duet_consent_unbound"
            | "peer_key_unavailable"
            | "invalid_host"
            | "peer_denied"
            | "unauthorized"
    )
}

/// Why a bot gave no answer, and what the owner can do about it.
fn trouble(code: &str, bot: &str, language: Language) -> String {
    let (korean, english) = held(code, bot).unwrap_or_else(|| {
        let (korean, english) = failed(code);
        (korean.into(), english.into())
    });
    match language {
        Language::Korean => korean,
        Language::English => english,
    }
}

/// What Bot Hub holds the bot or its accounts for, with the command that lifts it.
fn held(code: &str, bot: &str) -> Option<(String, String)> {
    let resume = format!("`python3 -B bothub.py resume {bot}`");
    Some(match code {
        "quota_exhausted" => (
            "사용 한도를 다 써서 요청을 중단했습니다. 한도가 돌아오면 다시 요청해 주세요.".into(),
            "The bot ran out of quota. This request stopped. Ask again when quota returns.".into(),
        ),
        "login_required" | "modu_login_required" => (
            "로그인이 풀려 이번 요청을 중단했습니다. 다시 로그인한 뒤 새로 요청해 주세요.".into(),
            "This request stopped because the bot is signed out. Sign in, then ask again.".into(),
        ),
        "uncertain" => (
            format!(
                "요청이 전달됐는지 확인되지 않았습니다. 봇의 앱에 답이 와 있을 수 있습니다. 확인한 뒤 봇허브에서 {resume} 명령을 실행해 주세요."
            ),
            format!(
                "It is unclear whether the request arrived. The answer may be in the bot's own app. \
                 Check there, then run {resume} in Bot Hub."
            ),
        ),
        "route_paused" => (
            format!("봇허브에 멈춰 있습니다. 이유를 확인한 뒤 {resume} 명령으로 풀어 주세요."),
            format!("Bot Hub has it on hold. Check why, then lift the hold with {resume}."),
        ),
        "accounts_paused" => (
            format!(
                "봇허브에서 이 봇의 계정이 모두 멈춰 있습니다. `python3 -B bothub.py status`로 이유를 확인한 뒤 `python3 -B bothub.py resume {bot} --account 계정이름` 명령으로 풀어 주세요."
            ),
            format!(
                "Bot Hub holds every account of this bot. Check why with `python3 -B bothub.py status`, then \
                 lift a hold with `python3 -B bothub.py resume {bot} --account NAME`."
            ),
        ),
        _ => return None,
    })
}

/// What else went wrong.
fn failed(code: &str) -> (&'static str, &'static str) {
    match code {
        UNCONFIRMED => (
            "요청이 전달됐는지 확인되지 않았습니다. 봇의 앱에 답이 와 있을 수 있습니다. 다시 부탁해도 됩니다.",
            "It is unclear whether the request arrived. The answer may be in the bot's own app. You can ask again.",
        ),
        "accounts_unavailable" => (
            "이 봇의 계정이나 연결된 기기를 지금 쓸 수 없습니다. 봇허브에서 `python3 -B bothub.py doctor`로 확인해 주세요.",
            "None of this bot's accounts or devices can be used now. Check `python3 -B bothub.py doctor` in Bot Hub.",
        ),
        "provider_preflight" | "dots_not_active" => (
            "봇 쪽 프로그램이 꺼져 있어서 요청이 가지 않았습니다. 켠 뒤 다시 보내 주세요.",
            "The bot's own program is not running, so nothing was sent. Start it, then send this again.",
        ),
        "dots_needs_attention" => (
            "봇이 질문을 남기고 멈췄습니다. 서브닷 허브에서 답해 주세요.",
            "The bot stopped with a question. Answer it in the sub-dots hub.",
        ),
        "duet_credit_source_unverified" | "duet_consent_unbound" => (
            "요금 사용 승인이 없습니다. Duetomation에서 승인해 주세요.",
            "Its plan use is not approved. Approve it in Duetomation.",
        ),
        "peer_key_unavailable" => (
            "카탈리의 봇허브 피어 키를 읽지 못했습니다. 등록과 key_file 경로, 소유자 전용 권한을 확인해 주세요.",
            "Cataly cannot read its Bot Hub peer key. Check registration, the key_file path and owner-only permissions.",
        ),
        "invalid_host" => (
            "봇허브가 이 주소를 거절했습니다. [cataly.bothub]의 url은 봇허브 피어 포트와 같은 번호의 127.0.0.1이거나 --public-host로 지정한 주소여야 합니다.",
            "Bot Hub refused this address. The url in [cataly.bothub] must be 127.0.0.1 with Bot Hub's own peer port, or the name given to --public-host.",
        ),
        "peer_denied" | "unauthorized" => (
            "봇허브에 카탈리가 이 봇을 쓰도록 등록돼 있지 않습니다. 등록을 확인해 주세요.",
            "Bot Hub has not granted this bot to Cataly. Check the registration there.",
        ),
        "gemini_gateway_auth" | "modu_gateway_auth" | "wrong_provider" => (
            "봇허브에 설정된 서비스의 포트와 키 파일을 확인해 주세요.",
            "Check the service port and key file in Bot Hub.",
        ),
        "unknown_account"
        | "gemini_pool_requires_account"
        | "modu_pool_requires_account"
        | "account_hold_unnamed"
        | "upstream_account_paused" => (
            "봇허브에 등록한 계정과 서비스에서 사용할 수 있는 계정을 확인해 주세요.",
            "Check the accounts configured in Bot Hub and any holds at the provider.",
        ),
        "gemini_agent_not_configured" | "gemini_agent_billing_disabled" => (
            "Gemination 에이전트 설정과 유료 실행 허용 여부를 확인해 주세요.",
            "Check the Gemination agent settings and whether paid runs are allowed.",
        ),
        "gemini_cooldown" | "modu_cooldown" => (
            "서비스의 대기 시간이 끝나면 다시 요청해 주세요.",
            "Try again after the provider's cooldown ends.",
        ),
        "not_configured" => (
            "봇허브 설정에서 꺼져 있는 봇입니다.",
            "This bot is switched off in Bot Hub's config.",
        ),
        "expired" => (
            "하루 안에 차례가 오지 않아 요청이 만료됐습니다.",
            "Its turn did not come within a day, so the request expired.",
        ),
        _ => (
            "봇허브가 알린 이유는 아래와 같습니다.",
            "Bot Hub gives the reason below.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_read_as_the_owner_and_discord_write_them() {
        assert_eq!(plain_name("muse"), "Muse");
        assert_eq!(plain_name("gemini-agent"), "Gemini Agent");
        assert_eq!(title_of("\n  첫 줄\n둘째 줄").as_deref(), Some("첫 줄"));
        assert_eq!(title_of("  \n"), None);
        assert_eq!(title_of(&"가".repeat(61)).unwrap().chars().count(), 61);
    }

    #[test]
    fn a_bot_answers_to_its_name_and_not_to_part_of_a_word() {
        assert!(calls("rem17", "REM17"));
        assert!(calls("민지야", "민지"));
        assert!(calls("모두의-ai", "모두의 AI"));
        assert!(calls("Gemini Agent", "gemini-agent"));
        assert!(!calls("민지는", "민지"));
        assert!(!calls("museum", "Muse"));
        assert!(!calls("", ""));
        assert_eq!(address("REM17, 봐줘"), Some(("REM17", "봐줘")));
        assert_eq!(address("REM17,"), None);
        assert_eq!(address("첫 줄\n둘째, 줄"), None);
    }

    #[test]
    fn a_long_answer_is_a_file_with_its_start_in_the_thread() {
        let (shown, file) = answer("muse", "짧은 답", 133);
        assert_eq!(shown, "짧은 답\n-# muse · 2m 13s");
        assert!(file.is_none());
        let long = format!("```\n{}\n```", "가".repeat(LONG));
        let (shown, file) = answer("muse", &long, 5);
        assert_eq!(shown.matches("```").count(), 2, "the cut fence is closed");
        assert!(shown.chars().count() < 2_000);
        assert_eq!(file.unwrap().bytes, long.as_bytes());
    }

    /// Whatever brings the owner in tells him why and what to do.
    #[test]
    fn every_trouble_the_owner_is_called_for_says_more_than_that_it_failed() {
        let other = trouble("something_new", "muse", Language::Korean);
        for code in [
            "quota_exhausted",
            "login_required",
            "uncertain",
            "route_paused",
            "accounts_paused",
            "accounts_unavailable",
            "provider_preflight",
            "dots_not_active",
            "dots_needs_attention",
            "duet_consent_unbound",
            "invalid_host",
            "peer_denied",
            "unauthorized",
        ] {
            assert!(needs_owner(code), "{code}");
            assert_ne!(trouble(code, "muse", Language::Korean), other, "{code}");
        }
        for code in ["expired", "empty_answer", "not_configured", UNCONFIRMED] {
            assert!(!needs_owner(code), "{code}");
        }
    }
}
