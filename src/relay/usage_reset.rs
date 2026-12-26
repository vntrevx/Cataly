//! Direct owner control, including when the lead cannot start another model turn.

use std::fmt::Write as _;

use serde_json::Value;
use tokio::sync::Mutex;

use crate::config::{Config, Language};
use crate::hub::owner;
use crate::omp;
use crate::store::{Store, lead::OwnerAdmission};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Scheduled {
    Set {
        target: String,
        at: String,
        resume: Option<String>,
    },
    List,
    Cancel(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Command {
    List,
    Use(String),
    Scheduled(Scheduled),
    Help,
}

impl Command {
    pub(super) fn message(text: &str, bot_name: Option<&str>) -> Option<Self> {
        let text = text.trim();
        let head = text.split_whitespace().next()?;
        let name = match head.split_once('@') {
            Some((name, to)) if bot_name.is_some_and(|bot| to.eq_ignore_ascii_case(bot)) => name,
            Some(_) => return None,
            None => head,
        };
        // Telegram's bot command names allow underscores but not hyphens.
        let addressed = name == "/usage-reset" || (bot_name.is_some() && name == "/usage_reset");
        if !addressed {
            return None;
        }
        let args = text.strip_prefix(head)?;
        let command = Self::arguments(args);
        // Keep malformed controls local, including incomplete schedules. A report
        // can be as short as one word and can mention numbers in the description.
        if command == Self::Help
            && !args.split_whitespace().take(2).any(|word| {
                matches!(word, "schedules" | "cancel" | "at" | "resume")
                    || word.contains(['/', '@'])
                    || word.starts_with('-')
                    || word.parse::<u64>().is_ok()
            })
        {
            return None;
        }
        Some(command)
    }

    pub(super) fn arguments(text: &str) -> Self {
        if text.contains(['\r', '\n']) {
            return Self::Help;
        }
        let mut args = text.split_whitespace();
        match (args.next(), args.next(), args.next()) {
            (None, None, None) => Self::List,
            (Some("schedules"), None, None) => Self::Scheduled(Scheduled::List),
            (Some("cancel"), Some(id), None) => Self::Scheduled(Scheduled::Cancel(id.into())),
            (account, Some("1"), None) => Self::options(account, Some(1)),
            (Some(account), Some("1"), Some("at")) => {
                let Some(at) = args.next() else {
                    return Self::Help;
                };
                let resume = match (args.next(), args.next(), args.next()) {
                    (None, None, None) => None,
                    (Some("resume"), Some(to), None)
                        if to == "chat"
                            || to.strip_prefix("work:").is_some_and(|k| !k.is_empty()) =>
                    {
                        Some(to.into())
                    }
                    _ => return Self::Help,
                };
                // The hub validates the instant or delay against the scheduling clock.
                let Ok(target) = owner::reset_target(account) else {
                    return Self::Help;
                };
                Self::Scheduled(Scheduled::Set {
                    target,
                    at: at.into(),
                    resume,
                })
            }
            _ => Self::Help,
        }
    }

    pub(super) fn options(account: Option<&str>, count: Option<i64>) -> Self {
        match (account, count) {
            (None, None) => Self::List,
            (Some(raw), Some(1)) => owner::reset_target(raw).map_or(Self::Help, Self::Use),
            _ => Self::Help,
        }
    }

    pub(super) fn requires_fresh(&self) -> bool {
        matches!(
            self,
            Self::Use(_) | Self::Scheduled(Scheduled::Set { .. } | Scheduled::Cancel(_))
        )
    }

    pub(super) async fn execute(
        self,
        store: &Store,
        gate: &Mutex<()>,
        config: &Config,
        source: OwnerAdmission,
    ) -> String {
        let english = config.hub.language == Language::English;
        let help = if english {
            "/usage-reset lists saved resets. To use one: /usage-reset <provider/id> 1\n\
             Schedule: /usage-reset <provider/id> 1 at <time with offset or delay> [resume chat|work:<key>]\n\
             /usage-reset schedules · /usage-reset cancel <id>"
        } else {
            "/usage-reset 조회 · 1장 사용: /usage-reset <제공사/번호> 1\n\
             예약: /usage-reset <제공사/번호> 1 at <시차 포함 시각 또는 대기 시간> [resume chat|work:<키>]\n\
             예약 조회: /usage-reset schedules · 취소: /usage-reset cancel <id>"
        };
        let target = match self {
            Self::List => None,
            Self::Use(target) => Some(target),
            Self::Help | Self::Scheduled(_) => return help.into(),
        };
        let unavailable = if english {
            "Could not read saved resets. Nothing spent."
        } else {
            "리셋권을 조회하지 못했습니다. 사용하지 않았습니다."
        };
        let Some(omp) = omp::resolve(&config.omp.path) else {
            return unavailable.into();
        };
        let Ok(rows) = omp::usage::reset_accounts(&omp, owner::CHILD_WAIT).await else {
            return unavailable.into();
        };
        // Unlike the lead's private tool output, a chat reply must never include account
        // names, addresses, organization data, provider errors or raw command output.
        let mut accounts = rows.iter().filter_map(account_counts);
        let Some(target) = target else {
            let mut reply = String::from(help);
            for (id, saved, usable) in accounts {
                if reply.len() > 1_700 {
                    reply.push_str("\n…");
                    break;
                }
                if english {
                    let _ = write!(reply, "\n{id}: {saved} saved, {usable} usable");
                } else {
                    let _ = write!(reply, "\n{id}: 보유 {saved}장, 사용 가능 {usable}장");
                }
            }
            if reply.len() == help.len() {
                reply.push_str(if english {
                    "\nNo saved reset accounts found."
                } else {
                    "\n조회된 리셋권 계정이 없습니다."
                });
            }
            return reply;
        };
        if !accounts.any(|(id, saved, usable)| id == target && saved > 0 && usable > 0) {
            return if english {
                format!("No usable reset for {target}. Nothing spent.")
            } else {
                format!("{target}에 사용 가능한 리셋권이 없습니다. 사용하지 않았습니다.")
            };
        }
        match owner::spend_reset(store, gate, &omp, source, target.clone()).await {
            Ok(_) if english => format!("{target}: OMP confirmed 1 reset."),
            Ok(_) => format!("{target}: OMP가 리셋권 1장 사용을 확인했습니다."),
            Err(_) if english => format!(
                "{target}: reset not confirmed. Check /usage-reset before any further action. Do not repeat the request."
            ),
            Err(_) => format!(
                "{target}: 리셋권 사용이 확인되지 않았습니다. 같은 요청을 반복하지 말고 /usage-reset 으로 잔여 수량을 확인하세요."
            ),
        }
    }
}

fn account_counts(row: &Value) -> Option<(String, u64, u64)> {
    let provider = row.get("provider")?.as_str()?;
    let id = row.get("credentialId")?.as_u64()?;
    let target = owner::reset_target(&format!("{provider}/{id}")).ok()?;
    let saved = row
        .get("availableCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let usable = row
        .get("redeemableCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some((target, saved, usable))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_reset_reports_are_not_malformed_spend_commands() {
        for text in [
            "/usage-reset shows wrong count; investigate screenshot",
            "/usage-reset shows account 2 twice",
            "/usage-reset 안돼",
            "/usage_reset@MyBot 2번 계정이 이상해",
            "/usage_reset@MyBot 잔여 수량이 이상합니다. 확인해 주세요.",
        ] {
            assert_eq!(Command::message(text, Some("mybot")), None);
        }
        for text in [
            "/usage-reset codex/2 1 extra",
            "/usage-reset\ncodex/2 1",
            "/usage-reset codex/2\n1",
            "/usage-reset active 1 please",
            "/usage-reset PRO@example.invalid one please",
        ] {
            assert_eq!(Command::message(text, None), Some(Command::Help), "{text}");
        }
    }

    #[test]
    fn usage_reset_schedules_keep_the_exact_time_and_resume_destination() {
        for (args, at, resume) in [
            ("1h30m", "1h30m", None),
            ("20m resume chat", "20m", Some("chat")),
            (
                "2026-12-27T05:00:00+09:00 resume work:alpha",
                "2026-12-27T05:00:00+09:00",
                Some("work:alpha"),
            ),
        ] {
            let text = format!("/usage_reset@MyBot codex/02 1 at {args}");
            let command = Command::message(&text, Some("mybot")).unwrap();
            assert_eq!(
                command,
                Command::Scheduled(Scheduled::Set {
                    target: "openai-codex/2".into(),
                    at: at.into(),
                    resume: resume.map(String::from),
                })
            );
            assert!(command.requires_fresh());
        }
        let list = Command::message("/usage-reset schedules", None).unwrap();
        assert_eq!(list, Command::Scheduled(Scheduled::List));
        assert!(!list.requires_fresh());
        let id = "reset-0123456789abcdef";
        let cancel = Command::message(&format!("/usage-reset cancel {id}"), None).unwrap();
        assert_eq!(cancel, Command::Scheduled(Scheduled::Cancel(id.into())));
        assert!(cancel.requires_fresh());
    }

    #[test]
    fn malformed_usage_reset_schedules_stay_local_and_never_spend() {
        for args in [
            "schedules now",
            "cancel",
            "cancel reset-0123456789abcdef extra",
            "at 5m",
            "active 1 at 5m",
            "codex/2 at 5m",
            "codex/2 2 at 5m",
            "codex/2 1 at",
            "codex/2 1\nat 5m",
            "codex/2 1 5m",
            "codex/2 1 at 5m chat",
            "codex/2 1 at 5m resume",
            "codex/2 1 at 5m resume work:",
            "codex/2 1 at 5m resume other",
            "codex/2 1 at 5m resume chat extra",
        ] {
            let text = format!("/usage-reset {args}");
            assert_eq!(Command::message(&text, None), Some(Command::Help), "{text}");
        }
    }

    #[test]
    fn usage_reset_needs_one_account_and_an_explicit_single_use() {
        assert_eq!(Command::message("/usage-reset", None), Some(Command::List));
        assert_eq!(Command::options(None, None), Command::List);
        let target = Command::Use("openai-codex/2".into());
        assert_eq!(Command::options(Some("codex/02"), Some(1)), target);
        assert_eq!(
            Command::message("/usage_reset@MyBot codex/2 1", Some("mybot")),
            Some(target)
        );
        for args in [
            "codex/2",
            "all 1",
            "active 1",
            "codex/2 0",
            "codex/2 2",
            "codex/2 1 no",
            "codex/2 1\n/usage-reset codex/3 1",
        ] {
            assert_eq!(Command::arguments(args), Command::Help, "{args}");
        }
        assert_eq!(Command::options(Some("codex/2"), None), Command::Help);
        assert_eq!(Command::options(None, Some(1)), Command::Help);
        assert_eq!(
            Command::message("/usage_reset@other codex/2 1", Some("mybot")),
            None
        );
        assert_eq!(
            Command::message("Example: /usage-reset codex/2 1", None),
            None
        );
    }
}
