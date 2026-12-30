//! Work-session actions on owner proof cards and the optional live ops panel.

use serde_json::json;

use super::{Intake, Language, Press, Runtime, log};
use crate::jobs::ops::work::Action;
use crate::sys::secrets;

impl<T: Runtime> Intake<T> {
    pub(super) async fn work_press(&self, press: &Press, action: Action<'_>, lang: Language) {
        if let Err(error) = self
            .rest
            .callback(press, crate::relay::discord::private_response(None))
            .await
        {
            log::info("work action not acknowledged", &[("error", &error)]);
            return;
        }
        let authorized = press.by_owner(
            self.application,
            &self.jobs.ctx().config.borrow().discord.owners(),
        );
        let data = if authorized {
            match action {
                Action::Stop { run, key } => {
                    let result = self.lanes.stop(key, Some(run), "owner pressed Stop").await;
                    self.jobs.wake_ops_panel();
                    self.lanes.approvals.notify_one();
                    let text = match result {
                    Ok(outcome) if outcome == "already stopped" => match lang {
                        Language::Korean => "이미 끝난 작업 세션입니다.".into(),
                        Language::English => "This work session has already ended.".into(),
                    },
                    Ok(outcome) if outcome == crate::lanes::bots::STOPPED => match lang {
                        Language::Korean => "봇에게 맡긴 요청을 멈췄습니다. 그 스레드에 쓰면 이어서 진행합니다.".into(),
                        Language::English => "The bot's request was stopped. Write in its thread to go on.".into(),
                    },
                    Ok(_) => match lang {
                        Language::Korean => "작업을 중지했습니다. 대화와 파일은 보관했으며, reopen으로 이어갈 수 있습니다.".into(),
                        Language::English => "Work stopped. The conversation and files are kept for reopen.".into(),
                    },
                    Err(why) => secrets::mask(&why).into_owned(),
                };
                    json!({"content": text})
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
