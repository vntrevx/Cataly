//! Assignment controls use the Models room check, plus the configured guild and config snapshot.

use super::{Arc, Config, Intake, Language, Press, Runtime, line, secrets, ui};
use crate::relay::discord::{nonce, private_response};
use ui::desk::{Action, Control};

pub(super) fn retry(lang: Language) -> &'static str {
    match lang {
        Language::Korean => "현재 설정된 상황판 채널에서 ‘담당자’를 다시 눌러 주세요.",
        Language::English => "Reopen Assignments in the currently configured ops channel.",
    }
}

impl<T: Runtime> Intake<T> {
    pub(super) async fn desk_press(
        &self,
        press: &Press,
        suffix: &str,
        config: &Arc<Config>,
        lang: Language,
    ) {
        // Bind every follow-up (including modal submission) to the version the owner saw.
        let digest = config.source_digest.as_deref().unwrap_or_default();
        let stamp = nonce(&format!("{}:{digest}", config.applied_ms), 0);
        let current = || Arc::ptr_eq(config, &self.jobs.ctx().config.borrow());
        let retry = retry(lang);
        if !current() {
            return self.refuse(press, retry).await;
        }
        let action = match ui::desk::parse(suffix, &stamp, &press.values, &press.inputs) {
            Some(Control::Modal(id)) => {
                return self.reply(press, ui::desk::modal(&stamp, id, lang)).await;
            }
            Some(Control::Deferred(Action::Set(id, None))) if config.answer_work(id).is_none() => {
                return self.refuse(press, retry).await;
            }
            Some(Control::Deferred(action)) => action,
            None => return self.refuse(press, retry).await,
        };
        let deferred = private_response(None);
        if !self.model_reply(press, deferred, retry).await {
            return;
        }
        let result = async {
            if !current() {
                return Err(retry.to_string());
            }
            let (id, model) = match action {
                Action::Page(category, page) => {
                    let desks = self.jobs.category_desks(&self.lanes).await?;
                    let data = if let Some(id) = category {
                        let desk = desks.iter().find(|d| d.id == id).ok_or(retry)?;
                        let models = if desk.watched > 0 {
                            self.jobs.desk_models().await
                        } else {
                            Vec::new()
                        };
                        ui::desk::choices(desk, &models, page, &stamp, lang)
                    } else {
                        ui::desk::categories(&desks, page, &stamp, lang)
                    };
                    return current().then_some(data).ok_or_else(|| retry.into());
                }
                Action::Pick(id, value) => {
                    let selected = self
                        .jobs
                        .desk_models()
                        .await
                        .into_iter()
                        .find(|m| ui::desk::model_value(m) == value)
                        .ok_or(retry)?;
                    (id, Some(selected))
                }
                Action::Set(id, model) => {
                    if let Some(selector) = model {
                        super::check_selector(selector, lang)?;
                    }
                    (id, model.map(str::to_owned))
                }
            };
            let text = self
                .jobs
                .set_desk(&self.lanes, config, id, model.as_deref(), None)
                .await?;
            Ok(line(&text))
        }
        .await;
        let data = result.unwrap_or_else(|why| line(&secrets::mask(&why)));
        self.edit_model_result(press, data).await;
    }
}
