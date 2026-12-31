//! Assignment controls use the Models room check, plus the configured guild and config snapshot.

use super::{Arc, Config, Intake, Language, Press, Runtime, Snowflake, Value, line, secrets, ui};
use crate::relay::discord::{nonce, private_response};
use ui::desk::{Action, Control};

pub(super) fn retry(lang: Language) -> &'static str {
    match lang {
        Language::Korean => {
            "상황판 채널이나 설정된 서버의 감시 채널에서 ‘담당자’를 다시 열어 주세요."
        }
        Language::English => {
            "Reopen Assignments in the ops channel or a watched channel of the configured server."
        }
    }
}

/// Binds a card to the config version the owner saw.
fn stamp(config: &Config) -> String {
    let digest = config.source_digest.as_deref().unwrap_or_default();
    nonce(&format!("{}:{digest}", config.applied_ms), 0)
}

impl<T: Runtime> Intake<T> {
    /// The first page of categories, for `/board assignments` sent from `guild`.
    pub(in crate::relay::discord) async fn assignments_page(
        &self,
        guild: Option<Snowflake>,
        lang: Language,
    ) -> Value {
        let config = Arc::clone(&self.jobs.ctx().config.borrow());
        if guild.is_none() || guild != config.discord.guild {
            return line(retry(lang));
        }
        match self.jobs.category_desks(&self.lanes).await {
            Ok(desks) => ui::desk::categories(&desks, 0, &stamp(&config), lang),
            Err(why) => line(&secrets::mask(&why)),
        }
    }

    pub(super) async fn desk_press(
        &self,
        press: &Press,
        suffix: &str,
        config: &Arc<Config>,
        lang: Language,
        authorized: impl Fn() -> bool + Send + Sync,
    ) {
        // Bind every follow-up (including modal submission) to the version the owner saw.
        let stamp = stamp(config);
        // A followed thread can leave scope without a config reload.
        let current = || authorized() && Arc::ptr_eq(config, &self.jobs.ctx().config.borrow());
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
                    if !current() {
                        return Err(retry.to_string());
                    }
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
