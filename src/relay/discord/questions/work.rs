//! Work-session actions on owner proof cards and the optional live ops panel.

use serde_json::json;

use super::{DISCORD_LIMIT, Intake, Language, Press, Runtime, log};
use crate::host::startup::Cleanup;
use crate::hub::work_watches;
use crate::jobs::ops::work::Action;
use crate::proto::PrView;
use crate::sys::secrets;

fn stop_receipt(
    lang: Language,
    cleanup: Cleanup,
    watches: Option<(bool, bool)>,
    follows: Option<&[PrView]>,
    key: &str,
) -> String {
    let ko = lang == Language::Korean;
    let mut text = match (cleanup, ko) {
        (Cleanup::Unknown, true) => {
            "작업을 닫고 파일을 보관했습니다. 프로세스 종료는 확인하지 못했습니다."
        }
        (Cleanup::Unknown, false) => "Work closed and files kept. Process exit is unconfirmed.",
        (Cleanup::NotSpawned, true) => {
            "작업을 중지했습니다. 마지막 실행은 시작되지 않았고 파일은 보관했습니다."
        }
        (Cleanup::NotSpawned, false) => {
            "Work stopped. The last attempt never started. Files were kept."
        }
        (_, true) => {
            "작업을 중지했습니다. 대화와 파일은 보관했으며, reopen으로 이어갈 수 있습니다."
        }
        (_, false) => "Work stopped. The conversation and files are kept for reopen.",
    }
    .to_owned();
    // WorkEnded retires registrations asynchronously. Removal alone is not child exit proof.
    text.push_str(match (watches, ko) {
        (Some((false, false)), _) => "",
        (None, true) => "\n연결된 감시 상태를 확인하지 못했습니다.",
        (None, false) => "\nCould not verify linked watches.",
        (Some((true, false)), true) => {
            "\n활성 감시 등록은 남아 있지 않습니다. 명령 종료는 확인되지 않았습니다."
        }
        (Some((true, false)), false) => {
            "\nNo active linked watches remain registered. Command exit is unconfirmed."
        }
        (Some(_), true) => "\n연결된 감시 정리가 아직 끝나지 않았습니다.",
        (Some(_), false) => "\nLinked watch cleanup is still pending.",
    });
    // A follow belongs to a work key, not a run. Only name current registrations.
    if let Some(follows) = follows {
        let mut separator = if ko {
            "\nPR 추적 등록 유지: "
        } else {
            "\nPR tracking kept: "
        };
        for follow in follows
            .iter()
            .filter(|p| p.lane.as_deref() == Some(key) && p.state != "merged")
        {
            // PR references are ASCII. Don't advertise a truncated ID as a different PR.
            if text.len() + separator.len() + follow.pr.len() + 5 > DISCORD_LIMIT {
                text.push_str(" …");
                break;
            }
            text.push_str(separator);
            text.push_str(&follow.pr);
            separator = ", ";
        }
    } else {
        text.push_str(if ko {
            "\nPR 추적 상태를 확인하지 못했습니다."
        } else {
            "\nCould not verify PR tracking."
        });
    }
    secrets::mask(&text).into_owned()
}

impl<T: Runtime> Intake<T> {
    async fn stop_work(&self, key: &str, run: &str, lang: Language, press: &Press) -> String {
        let stop = self.jobs.ctx().ops.stops.observe(key, run);
        let before = work_watches(self.jobs.ctx(), key, run).await;
        if !press.by_owner(
            self.application,
            &self.jobs.ctx().config.borrow().discord.owners(),
        ) {
            return crate::jobs::ops::refusal(lang).into();
        }
        let result = self.lanes.stop(key, Some(run), "owner pressed Stop").await;
        self.jobs.wake_ops_panel();
        self.lanes.approvals.notify_one();
        match result {
            Err(why) => return secrets::mask(&why).into_owned(),
            Ok(outcome) if outcome == "already stopped" => {
                return match lang {
                    Language::Korean => "이미 끝난 작업 세션입니다.".into(),
                    Language::English => "This work session has already ended.".into(),
                };
            }
            Ok(outcome) if outcome == crate::lanes::bots::STOPPED => {
                return match lang {
                    Language::Korean => {
                        "봇에게 맡긴 요청을 멈췄습니다. 그 스레드에 쓰면 이어서 진행합니다.".into()
                    }
                    Language::English => {
                        "The bot's request was stopped. Write in its thread to go on.".into()
                    }
                };
            }
            Ok(_) => {}
        }
        let follows = self.jobs.pr_list().await.ok();
        let after = work_watches(self.jobs.ctx(), key, run).await;
        let Some(cleanup) = self.lanes.parked_cleanup(key, run).await else {
            return match lang {
                Language::Korean => {
                    "이 실행을 중지했습니다. 현재 연결 상태는 확인하지 못했습니다.".into()
                }
                Language::English => {
                    "Stopped that run. Its current links could not be verified.".into()
                }
            };
        };
        let watches = before
            .zip(after)
            .map(|(was, now)| (was != 0 || stop.saw_registration(), now != 0));
        stop_receipt(lang, cleanup, watches, follows.as_deref(), key)
    }

    pub(super) async fn work_press(&self, press: &Press, action: Action<'_>, lang: Language) {
        if let Err(error) = self
            .rest
            .callback(press, crate::relay::discord::private_response(None))
            .await
        {
            log::info("work action not acknowledged", &[("error", &error)]);
            return;
        }
        let authorized = || {
            press.by_owner(
                self.application,
                &self.jobs.ctx().config.borrow().discord.owners(),
            )
        };
        let data = if authorized() {
            match action {
                Action::Stop { run, key } => {
                    let receipt = self.stop_work(key, run, lang, press).await;
                    // A config reload can revoke the owner while the writer is stopping.
                    if authorized() {
                        json!({"content": receipt})
                    } else {
                        json!({"content": crate::jobs::ops::refusal(lang)})
                    }
                }
                Action::Page(offset) => {
                    let counts = self.lanes.ops_counts().await;
                    match counts.work_error {
                        Some(why) => json!({"content": secrets::mask(&why)}),
                        None => crate::jobs::ops::render::work::page(&counts.work, offset, lang),
                    }
                }
                Action::InvalidStop => json!({"content": match lang {
                    Language::Korean => "이 중지 버튼은 유효하지 않습니다.",
                    Language::English => "This stop button is invalid.",
                }}),
                Action::InvalidPage => json!({"content": match lang {
                    Language::Korean => "이 작업 세션 페이지는 유효하지 않습니다.",
                    Language::English => "This work-session page is invalid.",
                }}),
            }
        } else {
            json!({"content": crate::jobs::ops::refusal(lang)})
        };
        if let Err(error) = self
            .rest
            .edit_original(self.application, &press.token, data)
            .await
        {
            log::warn("work action result not posted", &[("error", &error)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watch_registration_is_not_an_exit_receipt() {
        let reply = |lang, cleanup, watches| stop_receipt(lang, cleanup, watches, Some(&[]), "one");
        let pending = reply(Language::English, Cleanup::LocalReaped, Some((true, true)));
        assert!(pending.contains("cleanup is still pending"));
        let removed = reply(
            Language::English,
            Cleanup::WorkerReaped,
            Some((true, false)),
        );
        assert!(removed.contains("Command exit is unconfirmed"));
        let unknown = reply(Language::Korean, Cleanup::Unknown, None);
        assert!(unknown.contains("프로세스 종료는 확인하지 못했습니다"));
        assert!(unknown.contains("감시 상태를 확인하지 못했습니다"));
        let idle = reply(Language::Korean, Cleanup::NotSpawned, Some((false, false)));
        assert!(idle.contains("시작되지 않았"));
        assert!(!idle.contains("감시"));
    }
}
