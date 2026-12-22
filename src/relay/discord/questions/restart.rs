//! A fresh conversation after a refusal. The owner decides what to send again. The offer
//! carries only routing information, never a request or the provider's error. Even without
//! buttons it is a question, so its instructions go away when the offer ends.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{Card, Intake, Kind, Language, NAME, Press, Runtime, Snowflake, State, buttons, nonce};
use crate::host::inbox::LEAD;
use crate::host::lead::filtered::FilterCut;
use crate::log;
use crate::store::StoreError;

struct Words {
    head: &'static str,
    button: &'static str,
    by_button: &'static str,
    by_commands: &'static str,
    review: &'static str,
    started: &'static str,
    failed: &'static str,
    refused: &'static str,
}

fn words(language: Language) -> Words {
    match language {
        Language::Korean => Words {
            head: "**모델 제공사의 거절이나 콘텐츠 필터로 Cataly의 답변이 중단되었습니다.**",
            button: "새 세션으로 재시작",
            by_button: "아래 버튼을 누르면 현재 대화를 닫고 새 세션을 시작합니다.",
            by_commands: "새 세션을 시작하려면 허브가 있는 컴퓨터에서 `cataly chat stop`을 실행하고 \
                          대화가 종료되면 `cataly chat start --fresh`를 실행하세요.",
            review: "지난 대화 파일은 보관하고 이전 요청은 다시 보내지 않습니다. 이미 완료된 작업을 \
                     확인한 뒤 필요한 요청만 새 메시지로 보내 주세요.",
            started: "새 세션으로 다시 시작했습니다.",
            failed: "새 세션을 시작하지 못해 이 제안을 닫았습니다. 이전 요청은 다시 보내지 않았습니다. \
                     허브에서 대화 상태를 확인해 주세요.",
            refused: "재시작하지 않았습니다. 진행 중인 작업이 있거나 대화가 고정되어 있는지 \
                      허브에서 확인해 주세요.",
        },
        Language::English => Words {
            head: "**The provider refused the request or its content filter stopped Cataly's reply.**",
            button: "Restart in a new session",
            by_button: "The button below closes this conversation and starts a new session.",
            by_commands: "On the hub's computer, run `cataly chat stop`. Once the conversation \
                          stops, run `cataly chat start --fresh`.",
            review: "The old conversation file is kept. Previous requests are not resent. Check \
                     what work is already complete, then send only what you still need as new messages.",
            started: "Restarted in a new session.",
            failed: "Closed: the new session did not start. Previous requests were not resent. \
                     Check the chat status on the hub.",
            refused: "Did not restart. Check the hub for work in progress or a pinned conversation.",
        },
    }
}

pub(super) fn withdrawn(language: Language) -> &'static str {
    match language {
        Language::Korean => "이 재시작 제안은 더 이상 유효하지 않아 닫았습니다.",
        Language::English => "Closed: this restart offer is no longer current.",
    }
}

impl<T: Runtime> Intake<T> {
    pub(super) fn can_offer_restart(&self) -> bool {
        self.jobs
            .ctx()
            .config
            .borrow()
            .lead
            .as_ref()
            .is_some_and(|lead| lead.session_id.is_none())
    }

    /// Rewatch can change the scope in place; other config changes retire this intake.
    pub(super) fn watches_restart(&self, channel: Snowflake) -> bool {
        if !self.watches_command_room(channel, false) {
            return false;
        }
        let active = self.jobs.ctx().config.borrow();
        active.lead.is_some() && active.discord == *self.settings()
    }

    pub(super) fn current_restart(&self, offer: &str, channel: Snowflake) -> bool {
        self.lead.filter_cut().is_some_and(|cut| cut.id == offer) && self.watches_restart(channel)
    }

    /// Only a successful lookup with no Discord source permits the home route.
    async fn restart_room(&self, cut: Arc<FilterCut>) -> Result<Option<Snowflake>, StoreError> {
        if cut.deliveries.is_empty() {
            return Ok(self.settings().home());
        }
        // Early wake can deliver a refusal before the relay commits the source handoff.
        drop(self.lead.handoffs.write().await);
        let room = self
            .store
            .read(move |r| r.room_of_deliveries(NAME, LEAD, &cut.handle, &cut.deliveries))
            .await?;
        Ok(match room {
            Some(room) => Snowflake::parse(&room),
            None => self.settings().home(),
        })
    }

    pub(super) async fn post_restart(&self, cut: Arc<FilterCut>, dialog: String) {
        let channel = match self.restart_room(Arc::clone(&cut)).await {
            Ok(Some(channel)) if self.current_restart(&cut.id, channel) => channel,
            Ok(_) => {
                self.cards.lock().skipped.insert(dialog);
                return;
            }
            Err(e) => {
                log::warn("restart offer room not read", &[("error", &e)]);
                return;
            }
        };
        if !self.can_offer_restart() {
            return;
        }
        let create = json!({
            "content": "…",
            "nonce": nonce(&format!("{}:{dialog}", self.bot), 0),
        });
        let posted = match self.rest.create(channel, create).await {
            Ok(posted) => posted,
            Err(e) => {
                // The next round tries again under the same nonce.
                log::warn("restart offer not posted", &[("error", &e)]);
                return;
            }
        };
        let Some(message) = posted
            .get("id")
            .and_then(Value::as_str)
            .and_then(Snowflake::parse)
        else {
            log::warn("restart offer posted without an ID", &[]);
            self.cards.lock().skipped.insert(dialog);
            return;
        };
        let w = words(self.language);
        let (action, stamp, choices) = if self.buttons {
            (
                w.by_button,
                crate::host::random_hex(6),
                vec![w.button.into()],
            )
        } else {
            (w.by_commands, String::new(), Vec::new())
        };
        let components = self
            .buttons
            .then(|| buttons(&stamp, &choices, None, true, ""));
        let card = Card {
            dialog: dialog.clone(),
            channel,
            message,
            kind: Kind::Restart {
                offer: cut.id.clone(),
            },
            choices,
            body: format!("{}\n{action}\n{}", w.head, w.review),
            stamp,
            state: State::Open,
            items: None,
            draft: Vec::new(),
            extra: Vec::new(),
            target: None,
        };
        if !self.publish_card(card, components).await {
            self.cards.lock().skipped.insert(dialog);
        } else if !self.current_restart(&cut.id, channel)
            && let Some(card) = self.cards.remove_open(&dialog, message)
        {
            self.close_superseded(&card).await;
        }
    }

    /// The host checks the offer, pin and session under its lifecycle lock. Recheck this
    /// intake's authority there too: a delayed press may outlive the owner, room or card.
    pub(super) async fn take_restart(&self, card: &Card, offer: &str, press: &Press) {
        let authorized = || {
            press.by_owner(self.application, &self.owners)
                && self.watches_restart(press.channel)
                && self.cards.lock().open.get(&card.dialog).is_some_and(|c| {
                    c.state == State::Taking
                        && c.channel == press.channel
                        && c.message == press.message
                        && c.stamp == card.stamp
                })
        };
        let w = words(self.language);
        let result = self.lead.restart_fresh(offer, &authorized).await;
        if result.is_err() && !authorized() {
            if self.cards.remove(&card.dialog).is_some() {
                self.close_superseded(card).await;
            }
        } else if result.is_err() && self.lead.filter_cut().is_some_and(|cut| cut.id == offer) {
            // Refused before closing the old session. Its offer still stands.
            self.cards.reopen(&card.dialog);
            let note = json!({"content": w.refused, "flags": 64});
            if let Err(e) = self
                .rest
                .follow_up(self.application, &press.token, note)
                .await
            {
                log::info("restart press outcome not sent", &[("error", &e)]);
            }
        } else if self.cards.remove(&card.dialog).is_some() {
            if result.is_ok() {
                self.close(card, &format!("{}\n{}", w.started, w.review))
                    .await;
            } else {
                // A failed start after closing the old session has consumed the offer too.
                self.close(card, w.failed).await;
            }
        }
        self.wake.notify_one();
    }
}
