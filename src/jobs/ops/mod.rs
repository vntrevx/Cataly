//! Operations shared by CLI status, owner-directed category changes and the optional live panel.

pub(crate) mod category;
#[cfg(feature = "ops")]
pub(crate) mod media;
#[cfg(feature = "ops")]
pub(crate) mod panel;
#[cfg(feature = "ops")]
pub(crate) mod recovery;
#[cfg(feature = "ops")]
pub(crate) mod render;
pub(crate) mod status;
#[cfg(any(feature = "ops", feature = "voice"))]
pub(crate) mod voice;
pub(crate) mod work;

use std::sync::Arc;
use std::time::Duration;

use self::status::People;
use super::{Ctx, Jobs};
use crate::config::{Config, Language, file};
use crate::host::{Control, Runtime, lead::Lead};
use crate::lanes::BoxFut;
use crate::relay::discord::Snowflake;

/// Failed runs or ticks in a row that make a job alert; a transient tick failure is reported from
/// this count too.
pub(crate) const JOB_FAILURES: i64 = 2;

/// The scheduled quota job and the panel share the hub's live session facts.
pub(crate) type PeopleFn = Arc<dyn Fn() -> BoxFut<'static, People> + Send + Sync>;

impl Ctx {
    pub(crate) fn set_people(&self, people: PeopleFn) {
        let _ = self.people.set(people);
        #[cfg(feature = "ops")]
        self.ops.wake.notify_one();
    }

    /// Whether the hub rests ([`People::resting`]); not before the hub wired its people.
    pub(crate) async fn resting(&self) -> bool {
        match self.people.get() {
            Some(people) => people().await.resting(),
            None => false,
        }
    }
}

/// A disk edit can revoke the panel's authority before the hub reloads it.
fn same_model_panel(config: &Config, disk: &Config) -> bool {
    disk.discord.owner == config.discord.owner
        && disk.discord.allow == config.discord.allow
        && disk.discord.guild == config.discord.guild
        && disk.ops.destination == config.ops.destination
        && config
            .ops
            .destination
            .as_deref()
            .is_none_or(|name| disk.destination(name) == config.destination(name))
}

impl Jobs {
    /// Apply a confirmed switch to the selected lead and its start settings. The CLI also
    /// completes interrupted switches, even when this build has no live panel.
    pub(crate) async fn change_panel_lead<R: Runtime>(
        &self,
        lead: &Lead<R>,
        handle: &str,
        session_id: &str,
        selector: &str,
        authorized: impl Fn() -> bool + Send + Sync,
    ) -> Result<String, String> {
        let _edit = self
            .ctx
            .config_edit
            .try_lock()
            .map_err(|_| "busy: a configuration change is in progress")?;
        let config = self.ctx.config();
        let session = lead.live()?;
        let check = || -> Result<(), String> {
            if !authorized() {
                return Err(refusal(config.hub.language).into());
            }
            let snapshot = session.snapshot();
            if snapshot.handle != handle
                || snapshot.session_id.as_deref() != Some(session_id)
                || !Arc::ptr_eq(&session, &lead.live()?)
            {
                return Err("Cataly session changed".into());
            }
            Ok(())
        };
        check()?;
        // Recovery retains the original write scope, even when selected on the panel.
        let observed = session
            .persist_model(selector)?
            .then(|| {
                config
                    .lead
                    .as_ref()
                    .ok_or("the hub has no [cataly] settings")
            })
            .transpose()?;
        let target = crate::host::model::ChangeTarget {
            session_id,
            authorized: &authorized,
        };
        let resolved = session.set_model_for(selector, Some(target)).await?;
        check()?;
        let model = resolved.model();
        let selected = match resolved.requested.as_deref() {
            Some(level) => format!("{model}:{level}"),
            None => model.clone(),
        };
        let Some(observed) = observed else {
            return Ok(selected);
        };
        let mut expected = observed.clone();
        expected.model = model;
        expected.thinking = resolved.requested;

        file::edit(&self.ctx.config_file, "", |text| {
            let current = crate::config::parse(text)
                .map_err(|e| format!("invalid current config ({})", crate::config::describe(&e)))?;
            let on_disk = current
                .lead
                .as_ref()
                .ok_or("Cataly's settings were removed from the config")?;
            if !same_model_panel(&config, &current)
                || on_disk != observed
                || self.ctx.config().lead.as_ref() != Some(observed)
            {
                return Err("Cataly's settings changed during the model switch".into());
            }
            let thinking = expected
                .thinking
                .as_deref()
                .map_or(file::Thinking::Clear, file::Thinking::Set);
            file::set_lead_model(text, &expected.model, thinking)
        })
        .map_err(|e| {
            format!("Cataly's live model changed to {selected}. Saving its settings failed ({e}).")
        })?;

        self.reload().await.map_err(|e| {
            format!(
                "Cataly's live model changed to {selected}. Its settings were saved, but reload failed ({e})."
            )
        })?;
        let disk = crate::config::load_required(&self.ctx.config_file).map_err(|errors| {
            format!(
                "Cataly's live model changed to {selected}. Could not verify its saved settings ({}).",
                crate::config::describe(&errors)
            )
        })?;
        check()?;
        if !same_model_panel(&config, &disk)
            || disk.lead.as_ref() != Some(&expected)
            || self.ctx.config().lead.as_ref() != Some(&expected)
        {
            return Err(format!(
                "Cataly's live model changed to {selected}. Its settings changed before the update applied."
            ));
        }
        if let Some(change) = &resolved.change {
            session.finish_model(change).await?;
        }
        Ok(selected)
    }
    /// Checks that the bot may view and read the history of every channel: one bounded call
    /// each, side by side, all within [`READABLE_WITHIN`] so the picker is answered in time. The
    /// first channel that fails is named with the permission it lacks.
    async fn readable(&self, config: &Config, channels: &[Snowflake]) -> Result<(), String> {
        if channels.is_empty() {
            return Ok(());
        }
        let lang = config.hub.language;
        let rest = self.ctx.discord(config)?;
        let mut checks = tokio::task::JoinSet::new();
        for channel in channels {
            let (rest, channel) = (Arc::clone(&rest), *channel);
            checks.spawn(async move { (channel, rest.readable(channel).await) });
        }
        let mut answers = Vec::with_capacity(channels.len());
        let all = tokio::time::timeout(READABLE_WITHIN, async {
            while let Some(done) = checks.join_next().await {
                if let Ok(answer) = done {
                    answers.push(answer);
                }
            }
        })
        .await;
        for channel in channels {
            let why = match answers.iter().find(|(c, _)| c == channel) {
                Some((_, Ok(()))) => continue,
                Some((_, Err(e))) => match (e.missing_permission(), lang) {
                    (Some(need), Language::Korean) => {
                        format!("봇이 <#{channel}> 채널을 읽을 수 없어요. {need} 권한이 필요해요.")
                    }
                    (Some(need), Language::English) => {
                        format!("the bot cannot read <#{channel}>: it needs {need} there.")
                    }
                    (None, Language::Korean) => {
                        format!("<#{channel}> 채널을 확인하지 못했어요 ({e}).")
                    }
                    (None, Language::English) => {
                        format!("<#{channel}> could not be checked ({e}).")
                    }
                },
                None if all.is_err() => match lang {
                    Language::Korean => {
                        format!("Discord가 <#{channel}> 확인에 제때 답하지 않았어요.")
                    }
                    Language::English => format!("Discord did not confirm <#{channel}> in time."),
                },
                None => match lang {
                    Language::Korean => format!("<#{channel}> 채널을 확인하지 못했어요."),
                    Language::English => format!("<#{channel}> could not be checked."),
                },
            };
            return Err(why);
        }
        Ok(())
    }
}

/// How long the readability check of newly picked channels may take: Discord wants the picker
/// answered within 3 s.
const READABLE_WITHIN: Duration = Duration::from_secs(2);

/// The refusal for anyone but the owner, in the owner's language.
pub(crate) fn refusal(lang: Language) -> &'static str {
    match lang {
        Language::Korean => "이 버튼은 주인님만 누를 수 있어요.",
        Language::English => "Only Master can use these buttons.",
    }
}
