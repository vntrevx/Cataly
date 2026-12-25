//! The owner command shared by relays' text and native command transports.

use crate::config::Language;
use crate::store::Store;
use crate::store::lead::{LeadDone, LeadWrite};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Set(bool),
    Status,
    Help,
    OwnerOnly,
    OutsideWatch,
}

impl Command {
    pub(super) fn message(text: &str, bot_name: Option<&str>) -> Option<Self> {
        let text = text.trim_start();
        let (head, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let addressed = head == "/superkit"
            || head
                .strip_prefix("/superkit@")
                .zip(bot_name)
                .is_some_and(|(to, bot)| to.eq_ignore_ascii_case(bot));
        if !addressed {
            return None;
        }
        // Only a standalone control bypasses the conversation.
        match Self::arguments(args) {
            Self::Help if !args.trim().is_empty() => None,
            command => Some(command),
        }
    }

    pub(super) fn arguments(text: &str) -> Self {
        match text.trim() {
            "on" => Self::Set(true),
            "off" => Self::Set(false),
            "status" => Self::Status,
            _ => Self::Help,
        }
    }

    /// Native commands reply on their platform's interaction, not through the text outbox.
    pub(super) async fn native(
        self,
        store: &Store,
        language: Language,
        write: impl FnOnce(bool) -> LeadWrite,
    ) -> Result<String, String> {
        if let Self::Set(enabled) = self {
            match store
                .lead(write(enabled))
                .await
                .map_err(|e| e.to_string())?
            {
                LeadDone::Done => {}
                LeadDone::Refused(why) => return Ok(why),
                LeadDone::Count(_) => {
                    return Err("the store did not confirm the Superkit setting".into());
                }
            }
        }
        self.notice(store, language).await.map(String::from)
    }

    /// Only a status request reads the policy. A change acknowledges its own committed value.
    pub(crate) async fn notice(
        self,
        store: &Store,
        language: Language,
    ) -> Result<&'static str, String> {
        let english = language == Language::English;
        let on = match self {
            Self::Set(on) => on,
            Self::Status => crate::omp::superkit::enabled(store).await?,
            Self::Help if english => return Ok("Usage: /superkit on|off|status"),
            Self::Help => return Ok("사용법: /superkit on|off|status"),
            Self::OwnerOnly if english => return Ok("Only the owner can use /superkit."),
            Self::OwnerOnly => return Ok("소유자만 /superkit을 사용할 수 있습니다."),
            Self::OutsideWatch if english => return Ok("Use /superkit in a watched Discord room."),
            Self::OutsideWatch => return Ok("감시 중인 Discord 채널에서 /superkit을 사용하세요."),
        };
        Ok(match (language, on) {
            (Language::English, true) => {
                "Managed Superkit is on. New or restarted sessions load it once it is installed. Running sessions are unchanged."
            }
            (Language::English, false) => {
                "Managed Superkit is off for new or restarted sessions. Running sessions and extensions you installed separately are unchanged."
            }
            (Language::Korean, true) => {
                "관리형 Superkit이 켜져 있습니다. 설치가 끝나면 새로 시작하거나 다시 여는 세션에서 사용합니다. 실행 중인 세션은 그대로 둡니다."
            }
            (Language::Korean, false) => {
                "관리형 Superkit이 꺼져 있습니다. 새로 시작하거나 다시 여는 세션에 적용됩니다. 실행 중인 세션과 별도로 설치한 확장은 그대로 둡니다."
            }
        })
    }
}
