use crate::prompt::{Credential, Field};

type CopyPair = (&'static str, &'static str);

pub(super) fn credential(kind: Credential, korean: bool) -> CopyPair {
    let (en, ko) = match kind {
        Credential::DiscordToken { .. } => (
            (
                "Paste your Discord bot token",
                "Already have a token? Paste it below without sharing it.\nReset Token stops any bot using the old token.",
            ),
            (
                "Discord 봇 토큰 붙여넣기",
                "이미 토큰이 있다면 아래에 붙여 넣으세요. 비밀번호처럼 보관해 주세요.\nReset Token을 누르면 이전 토큰으로 쓰던 봇은 작동을 멈춰요.",
            ),
        ),
        Credential::OpenAiKey => voice_key("Paste your OpenAI API key", "OpenAI API 키 붙여넣기"),
        Credential::GeminiKey => voice_key("Paste your Gemini API key", "Gemini API 키 붙여넣기"),
    };
    if korean { ko } else { en }
}

pub(super) fn apply(sets_work_model: bool, korean: bool) -> CopyPair {
    if korean {
        (
            "저장할 설정을 확인하세요",
            if sets_work_model {
                "저장하면 Cataly가 실행돼요.\n채팅과 새 작업 세션은 선택한 모델과 계정을 사용해요."
            } else {
                "저장하면 Cataly가 실행돼요. 채팅은 선택한 계정의 사용량을 써요."
            },
        )
    } else {
        (
            "Review your settings",
            if sets_work_model {
                "Saving starts Cataly in the background.\nChat and new work sessions use your chosen model and account."
            } else {
                "Saving starts Cataly in the background. Chat uses your chosen account."
            },
        )
    }
}

pub(super) fn field(kind: Field, korean: bool) -> CopyPair {
    let (en, ko) = match kind {
        Field::VoiceChannel => (
            (
                "Which Discord voice channel?",
                "Enter the channel name or ID. Leave blank to use the saved channel\nor let Cataly choose one if none is saved.",
            ),
            (
                "Discord 음성 채널 선택",
                "채널 이름이나 ID를 입력하세요. 비워 두면 저장된 채널을 쓰고,\n저장된 채널이 없으면 자동으로 선택해요.",
            ),
        ),
        Field::DailyMinutes => (
            (
                "Daily call time limit",
                "Enter the total minutes allowed per day (1–1,440).\nLeave blank to keep your current limit or use the default.",
            ),
            (
                "하루 통화 시간 제한",
                "하루에 통화할 수 있는 시간을 분 단위로 입력하세요(1~1440).\n비워 두면 기존 한도나 기본값을 사용해요.",
            ),
        ),
        Field::DailySpending => (
            (
                "Daily voice spending limit",
                "Enter the most you want to spend per day on calls in US dollars.\nLeave blank to keep your current limit or use the default.",
            ),
            (
                "하루 통화 비용 한도",
                "하루 통화 비용 한도를 미국 달러 단위로 입력하세요.\n비워 두면 기존 한도나 기본값을 사용해요.",
            ),
        ),
        Field::ChatModel => (
            (
                "Enter a chat model",
                "Enter the full model name shown in OMP as provider/id.\nLeave blank to skip chat setup.",
            ),
            (
                "채팅 모델 입력",
                "OMP에 표시된 전체 모델 이름을 제공자/모델ID 형식으로 입력하세요.\n비워 두면 채팅 설정을 건너뛰어요.",
            ),
        ),
        Field::DiscordServer => (
            (
                "Which Discord server is yours?",
                "Enter the number next to your server in the list, not the server ID.",
            ),
            (
                "내 Discord 서버 선택",
                "서버 ID가 아니라 목록에서 내 서버 이름 앞에 있는 번호를 입력하세요.",
            ),
        ),
        Field::DiscordOwner => (
            (
                "Paste your Discord user ID",
                "In Discord, turn on Developer Mode in User Settings → Advanced.\nRight-click your name, select Copy User ID, then paste it here.",
            ),
            (
                "Discord 사용자 ID 붙여넣기",
                "Discord 사용자 설정 → 고급에서 개발자 모드를 켜세요.\n내 이름을 우클릭해 사용자 ID를 복사한 뒤 여기에 붙여넣으세요.",
            ),
        ),
    };
    if korean { ko } else { en }
}

fn voice_key(english: &'static str, korean: &'static str) -> (CopyPair, CopyPair) {
    (
        (
            english,
            "Use an API key, not your Discord bot token. Calls are billed to this key.\nLeave blank to skip all voice changes.",
        ),
        (
            korean,
            "Discord 봇 토큰이 아닌 API 키를 쓰세요. 통화료가 청구돼요.\n비워 두면 음성 설정을 변경하지 않아요.",
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{choices::decode_prompt, prompt::Prompt};

    #[test]
    fn apply_distinguishes_chat_from_new_work_sessions_in_both_languages() {
        for (korean, chat, work) in [(true, "채팅", "새 작업"), (false, "Chat", "new work")] {
            for sets_work_model in [false, true] {
                let (_, hint) = apply(sets_work_model, korean);
                assert!(hint.contains(chat));
                assert_eq!(hint.contains(work), sets_work_model);
            }
        }
    }

    #[test]
    fn credentials_never_decode_as_visible_fields_or_other_secrets() {
        for name in ["OpenAiKey", "GeminiKey", "DiscordToken"] {
            assert!(decode_prompt(&format!(r#"{{"Field":"{name}"}}"#)).is_none());
        }
        assert!(decode_prompt(r#"{"Secret":"OtherKey"}"#).is_none());
        for korean in [true, false] {
            for (secret, name) in [
                (Credential::OpenAiKey, "OpenAI"),
                (Credential::GeminiKey, "Gemini"),
                (Credential::DiscordToken { rejected: true }, "Discord"),
            ] {
                let text = serde_json::to_string(&Prompt::<&str>::Secret(secret)).unwrap();
                assert!(
                    matches!(decode_prompt(&text), Some(Prompt::Secret(key)) if credential(key, korean).0.contains(name))
                );
            }
            assert!(field(Field::DiscordServer, korean).0.contains("Discord"));
        }
    }
}
