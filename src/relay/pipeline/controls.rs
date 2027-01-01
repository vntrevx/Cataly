//! Local owner commands are claimed before their effects, separately from ordinary requests.

use std::sync::Arc;
use std::time::Instant;

use super::{Core, Step};
use crate::config::Language;
use crate::host::Runtime;
use crate::host::inbox;
use crate::log;
use crate::relay::stop::{self, Aim, Refusal};
use crate::relay::superkit::Command;
use crate::relay::usage_reset::Command as UsageReset;
use crate::relay::{Inbound, PartOutcome};
use crate::store::lead::{LeadWrite, OwnerAdmission, SuperkitSource};
use crate::store::relay::{QueueRow, RelayDone, RelayWrite, STOP_TARGET, SUPERKIT_TARGET};
use crate::sys::{now_ms, secrets};

impl<T: Runtime> Core<T> {
    /// The message has passed the relay's owner gate (Slack also admits allowlisted senders).
    pub(in crate::relay) async fn superkit(
        self: &Arc<Self>,
        row: &QueueRow,
        inbound: &Inbound,
    ) -> Result<Option<Step>, String> {
        if inbound.edited || !inbound.attachments.is_empty() {
            return Ok(None);
        }
        let Some(command) = inbound
            .control_text()
            .and_then(|text| Command::message(text, self.relay.bot_username()))
        else {
            return Ok(None);
        };
        // Slack admits allowlisted participants to converse, not to change host settings.
        let command = if inbound.authenticated_owner {
            command
        } else {
            Command::OwnerOnly
        };
        self.superkit_message(row, inbound, command).await?;
        Ok(Some(Step::Done))
    }

    fn owner_control_text(inbound: &Inbound) -> Option<&str> {
        if inbound.authenticated_owner && !inbound.edited {
            inbound.control_text()
        } else {
            None
        }
    }

    /// Whether the message is only one of `[cataly] stop_words`, with no file and not an edit of an
    /// earlier message: a stop, not a request.
    pub(in crate::relay) fn stop_word(&self, inbound: &Inbound) -> bool {
        let Some(text) = Self::owner_control_text(inbound) else {
            return false;
        };
        inbound.attachments.is_empty()
            && self
                .config
                .borrow()
                .lead
                .as_ref()
                .is_some_and(|l| l.is_stop_word(text))
    }

    async fn claim_control(
        &self,
        row: &QueueRow,
        inbound: &Inbound,
        target: &str,
    ) -> Result<(), String> {
        self.store
            .relay(RelayWrite::Handed {
                relay: self.name.into(),
                room: row.room.clone(),
                message: row.message.clone(),
                seq: row.seq,
                target: target.into(),
                request_id: self.request_id(&row.room, &row.message),
                digest: inbox::digest("relay", &inbound.stable),
                words: None,
            })
            .await
            .map_err(|e| e.to_string())?;
        self.finish(&row.room, &row.message, Some("delivered"))
            .await
    }

    /// Claim the local control before starting OMP. The local hand-off marker also blocks
    /// Slack redeliveries and makes a restart between these writes finish without executing.
    pub(super) async fn usage_reset_message(
        self: &Arc<Self>,
        row: &QueueRow,
        inbound: &Inbound,
        command: UsageReset,
    ) -> Result<(), String> {
        self.claim_control(row, inbound, SUPERKIT_TARGET).await?;
        let standalone = inbound.plain
            && !inbound.edited
            && inbound.control_text().is_some()
            && inbound.reply_to.is_none()
            && inbound.attachments.is_empty()
            && inbound.data.is_empty();
        let me = Arc::clone(self);
        let (room, message) = (row.room.clone(), row.message.clone());
        let (sent_ms, owner) = (inbound.sent_ms, inbound.authenticated_owner);
        crate::sys::spawn_detached(async move {
            let text = if standalone {
                me.usage_reset_reply(command, &room, &message, sent_ms, owner)
                    .await
            } else {
                match me.config.borrow().hub.language {
                    Language::English => {
                        "No reset: /usage-reset requires an original, standalone text message."
                    }
                    Language::Korean => {
                        "리셋권을 사용하지 않았습니다. /usage-reset은 새 텍스트 메시지로만 보낼 수 있습니다."
                    }
                }
                .into()
            };
            me.control_reply(&room, &message, "usage-reset", &text)
                .await;
        });
        Ok(())
    }

    pub(in crate::relay) async fn usage_reset_reply(
        &self,
        command: UsageReset,
        room: &str,
        message: &str,
        sent_ms: Option<i64>,
        owner: bool,
    ) -> String {
        let config = Arc::clone(&self.config.borrow());
        if !owner {
            return match config.hub.language {
                Language::English => "Only the owner can use /usage-reset.",
                Language::Korean => "소유자만 /usage-reset을 사용할 수 있습니다.",
            }
            .into();
        }
        if command.requires_fresh() && !stop::fresh(sent_ms, now_ms()) {
            return match config.hub.language {
                Language::English => "No reset: the request is too old or has no send time.",
                Language::Korean => {
                    "요청이 너무 오래되었거나 전송 시각이 없어 초기화하지 않았습니다."
                }
            }
            .into();
        }
        let source = OwnerAdmission {
            identity: format!("omp.reset:{}:{room}/{message}", self.name),
            // Freshness was checked on the platform clock. Admission and binding
            // creation use the hub clock (Telegram timestamps omit milliseconds).
            admitted_ms: now_ms(),
        };
        let reply = if let UsageReset::Scheduled(action) = command {
            crate::hub::resets::manage(
                &self.store,
                &config,
                &self.lead,
                &self.lanes,
                self.name,
                source,
                action,
            )
            .await
            .unwrap_or_else(|why| why)
        } else {
            command
                .execute(&self.store, &self.lead.reset_in_progress, &config, source)
                .await
        };
        // These local replies bypass the ordinary answer outbox on all three relays.
        match crate::sys::secrets::mask(&reply) {
            std::borrow::Cow::Borrowed(_) => reply,
            std::borrow::Cow::Owned(masked) => masked,
        }
    }

    pub(in crate::relay) fn superkit_language(&self) -> Language {
        self.config.borrow().hub.language
    }

    /// Uses the same owner admission for text and native commands. An interaction uses an ID
    /// assigned by its platform, never an identity taken from the text of the command.
    pub(in crate::relay) async fn superkit_reply(
        &self,
        command: Command,
        room: &str,
        message: &str,
        sent_ms: i64,
    ) -> String {
        command
            .native(&self.store, self.superkit_language(), |enabled| {
                LeadWrite::Superkit {
                    source: self.superkit_source(room, message),
                    sent_ms,
                    enabled,
                }
            })
            .await
            .unwrap_or_else(|why| secrets::mask(&why).into_owned())
    }

    fn superkit_source(&self, room: &str, message: &str) -> SuperkitSource {
        SuperkitSource {
            relay: self.name.into(),
            room: room.into(),
            message: message.into(),
        }
    }

    async fn superkit_message(
        self: &Arc<Self>,
        row: &QueueRow,
        inbound: &Inbound,
        command: Command,
    ) -> Result<(), String> {
        let language = self.superkit_language();
        let render = |text: &str| -> Result<Vec<_>, String> {
            let source = format!("{}~superkit", row.message);
            Ok(self
                .relay
                .parts(text)?
                .into_iter()
                .enumerate()
                .map(|(i, part)| (self.relay.nonce(&row.room, &source, i), part.text))
                .collect())
        };
        let accepted = render(command.notice(&self.store, language).await?);
        let (setting, refused) = if let Command::Set(enabled) = command {
            let text = match language {
                Language::English => {
                    "Superkit was not changed: that request was already used, was no longer fresh, or was superseded by a newer setting change."
                }
                Language::Korean => {
                    "이미 처리되었거나, 너무 오래되었거나, 더 최근 설정 요청이 있어 Superkit을 변경하지 않았습니다."
                }
            };
            let sent = inbound.sent_ms.unwrap_or(row.created_ms);
            (Some((enabled, sent)), render(text))
        } else {
            (None, Ok(Vec::new()))
        };
        // The receipt, one-use identity, setting, and queue advancement commit together.
        let done = self
            .store
            .relay(RelayWrite::SuperkitCommand {
                source: self.superkit_source(&row.room, &row.message),
                seq: row.seq,
                request_id: self.request_id(&row.room, &row.message),
                digest: inbox::digest("relay", &inbound.stable),
                setting,
                accepted,
                refused,
            })
            .await
            .map_err(|e| e.to_string())?;
        if let RelayDone::ControlUnpostable(why) = done {
            log::warn(
                "control receipt refused by rendering; dropped",
                &[
                    ("relay", &self.name),
                    ("room", &row.room),
                    ("message", &row.message),
                    ("reason", &why),
                ],
            );
        }
        #[cfg(debug_assertions)]
        crate::sys::fault::point("superkit_receipt_committed_stop");
        Ok(())
    }

    /// Bound Discord's sending time by the time we received the stop, even if its clock runs ahead.
    pub(super) fn fresh_stop(
        row: &QueueRow,
        inbound: &Inbound,
        read_at: Option<Instant>,
    ) -> Option<i64> {
        let now = now_ms();
        let had_ms = read_at.map_or(row.created_ms, |at| {
            now - i64::try_from(at.elapsed().as_millis()).unwrap_or(i64::MAX)
        });
        let sent = inbound.sent_ms.map(|sent| sent.min(had_ms));
        sent.filter(|_| stop::fresh(sent, now))
    }

    /// A stop word stops the current turn of the room's session (the work session whose thread it
    /// is, else Cataly) instead of reaching it, and the reply says what came of it. Its record goes
    /// first, so it is taken once however often it is delivered, and a restart never applies it
    /// again. It acts only when [`stop::fresh`] (sent within a minute) and only on a turn already
    /// running when it was sent ([`stop::meant`]): a stop sent long ago, a turn that started after
    /// it or one that ended meanwhile is not stopped. The interrupt and the reply run beside the
    /// round.
    pub(super) async fn stop(
        self: &Arc<Self>,
        row: &QueueRow,
        inbound: &Inbound,
        read_at: Option<Instant>,
    ) -> Result<Step, String> {
        self.claim_control(row, inbound, STOP_TARGET).await?;
        let aim = match Self::fresh_stop(row, inbound, read_at) {
            None => Aim::None(None, Refusal::Late),
            Some(sent) => match self.lanes.owner(self.name, &row.room).await {
                Err(why) => Aim::None(
                    None,
                    Refusal::Session(format!("this room's work session could not be read: {why}")),
                ),
                Ok(Some(Err(why))) => Aim::None(None, Refusal::Session(why)),
                Ok(Some(Ok(key))) => match stop::meant(self.lanes.running_turn(&key), sent) {
                    Ok(turn) => Aim::Work(key, turn),
                    Err(why) => Aim::None(Some(key), why),
                },
                // A room its category hands to a work session (`answer_work`) stops that session.
                Ok(None) => match self.answer_work_for(&row.room).await {
                    Err(why) => Aim::None(None, Refusal::Session(why)),
                    Ok(Some(key)) => match stop::meant(self.lanes.running_turn(&key), sent) {
                        Ok(turn) => Aim::Work(key, turn),
                        Err(why) => Aim::None(Some(key), why),
                    },
                    Ok(None) => match stop::meant(self.lead.running_turn(), sent) {
                        Ok(turn) => Aim::Lead(turn),
                        Err(why) => Aim::None(None, why),
                    },
                },
            },
        };
        let me = Arc::clone(self);
        let (room, message) = (row.room.clone(), row.message.clone());
        crate::sys::spawn_detached(async move {
            let english = me.config.borrow().hub.language == crate::config::Language::English;
            let (what, outcome) = match aim {
                Aim::Lead(turn) => (None, stop::outcome(me.lead.interrupt_turn(turn).await)),
                Aim::Work(key, turn) => {
                    let done = stop::outcome(me.lanes.interrupt_turn(&key, turn).await);
                    (Some(key), done)
                }
                Aim::None(what, why) => (what, Err(why)),
            };
            log::info(
                "stop word",
                &[
                    ("relay", &me.name),
                    ("room", &room),
                    ("work", &what.as_deref().unwrap_or("Cataly")),
                    (
                        "outcome",
                        &match &outcome {
                            Ok(()) => "stopped".to_string(),
                            Err(e) => e.why(),
                        },
                    ),
                ],
            );
            let text = stop::reply(what.as_deref(), &outcome, english);
            me.control_reply(&room, &message, "stop", &text).await;
        });
        Ok(Step::Done)
    }

    /// A short local command reply, independent of the lead's outbox and the current turn.
    pub(super) async fn control_reply(&self, room: &str, message: &str, command: &str, text: &str) {
        let parts = match self.relay.parts(text) {
            Ok(parts) => parts,
            Err(why) => {
                log::warn(
                    "control reply refused",
                    &[
                        ("relay", &self.name),
                        ("command", &command),
                        ("error", &why),
                    ],
                );
                return;
            }
        };
        let Some(first) = parts.first() else { return };
        let nonce = self.relay.nonce(room, &format!("{message}~{command}"), 0);
        self.guidance.posted(room, None, now_ms());
        match self
            .relay
            .post(room, Some(message), &first.text, &nonce)
            .await
        {
            PartOutcome::Posted { .. } | PartOutcome::SourceGone => {}
            outcome => log::warn(
                "control reply not posted",
                &[
                    ("relay", &self.name),
                    ("command", &command),
                    ("outcome", &format!("{outcome:?}")),
                ],
            ),
        }
    }
}
