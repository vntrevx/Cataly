//! The offer of a fresh conversation after the provider refused or filtered a run of Cataly's chat
//! (`host::lead::filtered`): one card, in the room of the newest request the failed runs took in,
//! else the home room. Its button closes the conversation, starts a fresh one and hands it the
//! messages the failed runs left unanswered; their answers are posted where the old
//! conversation's would have gone. Without Gateway buttons the card names the commands that do
//! the same. A conversation that answers again or is replaced withdraws the card; a hub restart
//! closes it like any open question.

use serde_json::{Value, json};

use super::{
    Card, Intake, Kind, Language, NAME, Press, Runtime, Snowflake, State, buttons, neutral,
};
use crate::host::inbox::LEAD;
use crate::host::lead::filtered::FilterCut;
use crate::log;

/// The card's key among the open cards.
pub(super) fn key(cut: &FilterCut) -> String {
    format!("restart:{}", cut.id)
}

/// The card's words in the owner's language.
struct Words {
    head: &'static str,
    by_commands: &'static str,
    button: &'static str,
    withdrawn: &'static str,
}

fn words(language: Language) -> Words {
    match language {
        Language::Korean => Words {
            head: "**Cataly 대화가 모델 제공사의 거절이나 콘텐츠 필터로 끊겼습니다.** 거절된 내용이 \
                   대화에 남아 있어 이 대화로는 다음 메시지도 같은 오류로 끝날 수 있습니다. \
                   **새 세션으로 재시작**을 누르면 지금 대화를 닫고 새 대화를 시작한 뒤 답하지 못한 \
                   메시지를 새 대화에 다시 넘깁니다. 답은 원래 메시지에 달립니다. 지난 대화 파일은 \
                   지우지 않습니다.",
            by_commands: "**Cataly 대화가 모델 제공사의 거절이나 콘텐츠 필터로 끊겼습니다.** 거절된 \
                          내용이 대화에 남아 있어 이 대화로는 다음 메시지도 같은 오류로 끝날 수 \
                          있습니다. 허브가 있는 컴퓨터에서 `cataly chat stop --force`, 이어서 \
                          `cataly chat start --fresh`를 실행하면 새 대화를 시작하고 답하지 못한 \
                          메시지를 새 대화에 다시 넘깁니다. 지난 대화 파일은 지우지 않습니다.",
            button: "새 세션으로 재시작",
            withdrawn: "Cataly 대화가 다시 답했거나 다른 대화가 시작되어 이 제안을 닫았습니다.",
        },
        Language::English => Words {
            head: "**Cataly's chat was cut off: the provider refused it or its content filter \
                   blocked it.** The refused text stays in the conversation, so later messages may \
                   end with the same error. **Restart in a new session** closes this conversation, \
                   starts a new one and hands it the messages left unanswered; their answers go \
                   where these messages are. The old conversation's file is kept.",
            by_commands: "**Cataly's chat was cut off: the provider refused it or its content \
                          filter blocked it.** The refused text stays in the conversation, so later \
                          messages may end with the same error. On the hub's computer, \
                          `cataly chat stop --force` and then `cataly chat start --fresh` start a \
                          new conversation and hand it the messages left unanswered. The old \
                          conversation's file is kept.",
            button: "Restart in a new session",
            withdrawn: "Closed: Cataly's chat answered again or another conversation started.",
        },
    }
}

/// The card's status once the owner took the offer.
fn taken(language: Language, requeued: usize, started: &Result<(), String>) -> String {
    match (language, started) {
        (Language::Korean, Ok(())) => format!(
            "새 세션으로 다시 시작했습니다. 답하지 못한 주인님 메시지 {requeued}개를 새 대화에 다시 넘겼습니다."
        ),
        (Language::Korean, Err(why)) => format!(
            "지난 대화는 닫았지만 새 세션이 시작되지 않았습니다: {}\n다시 넘길 주인님 메시지 {requeued}개는 \
             기다리고 있습니다. 원인을 고친 뒤 `cataly chat start --fresh`로 시작하면 전달됩니다.",
            neutral(why)
        ),
        (Language::English, Ok(())) => format!(
            "Restarted in a new session. {requeued} of your unanswered message(s) went to the \
             new conversation."
        ),
        (Language::English, Err(why)) => format!(
            "The old conversation is closed, but the new session did not start: {}\n{requeued} \
             of your message(s) wait for it. After fixing the cause, `cataly chat start --fresh` delivers \
             them.",
            neutral(why)
        ),
    }
}

impl<T: Runtime> Intake<T> {
    /// Keeps the card in step with the offer: withdraws one whose offer is gone, posts the
    /// current one once.
    pub(super) async fn sync_restart(&self) {
        let cut = self.lead.filter_cut();
        let current = cut.as_ref().map(key);
        let stale: Vec<Card> = self
            .cards
            .lock()
            .open
            .values()
            .filter(|c| {
                matches!(c.kind, Kind::Restart { .. })
                    && c.state == State::Open
                    && current.as_deref() != Some(c.dialog.as_str())
            })
            .cloned()
            .collect();
        let withdrawn = words(self.language).withdrawn;
        for card in stale {
            if self.cards.take(&card.dialog, card.message).is_none() {
                continue;
            }
            self.cards.remove(&card.dialog);
            self.close(&card, &format!("{}\n\n{withdrawn}", card.body))
                .await;
        }
        let (Some(cut), Some(current)) = (cut, current) else {
            return;
        };
        let known = {
            let inner = self.cards.lock();
            inner.open.contains_key(&current) || inner.skipped.contains(&current)
        };
        if !known {
            self.post_restart(&cut, current).await;
        }
    }

    /// The room of the newest Discord request the failed runs took in, else the home room.
    async fn restart_room(&self, cut: &FilterCut) -> Option<Snowflake> {
        let deliveries = cut.deliveries.clone();
        let room = self
            .store
            .read(move |r| r.room_of_deliveries(NAME, LEAD, &deliveries))
            .await
            .unwrap_or_else(|e| {
                log::warn("restart offer room not read", &[("error", &e)]);
                None
            });
        room.as_deref()
            .and_then(Snowflake::parse)
            .or_else(|| self.settings().home())
    }

    async fn post_restart(&self, cut: &FilterCut, dialog: String) {
        let Some(channel) = self.restart_room(cut).await else {
            self.cards.lock().skipped.insert(dialog);
            return;
        };
        let w = words(self.language);
        let head = if self.buttons { w.head } else { w.by_commands };
        let body = format!("{head}\nOMP: {}", neutral(&cut.message));
        let create = json!({
            // Buttons come with the edit after the card is registered (see `publish_card`).
            "content": if self.buttons { "…" } else { body.as_str() },
            "nonce": super::nonce(&format!("restart:{}:{dialog}", self.bot), 0),
            "allowed_mentions": {"parse": []},
        });
        let message = match self.rest.create(channel, create).await {
            Ok(posted) => posted
                .get("id")
                .and_then(Value::as_str)
                .and_then(Snowflake::parse),
            Err(e) => {
                // The next round tries again under the same nonce.
                log::warn("restart offer not posted", &[("error", &e)]);
                return;
            }
        };
        let Some(message) = message else {
            log::warn("restart offer posted without an ID", &[]);
            self.cards.lock().skipped.insert(dialog);
            return;
        };
        if !self.buttons {
            self.cards.lock().skipped.insert(dialog);
            return;
        }
        let stamp = crate::host::random_hex(6);
        let choices = vec![w.button.to_string()];
        let components = buttons(&stamp, &choices, None, true, "");
        let card = Card {
            dialog: dialog.clone(),
            channel,
            message,
            kind: Kind::Restart {
                offer: cut.id.clone(),
            },
            choices,
            body,
            stamp,
            state: State::Open,
            items: None,
            draft: Vec::new(),
            extra: Vec::new(),
            target: None,
        };
        if !self.publish_card(card, Some(components)).await {
            // Shown nowhere: the commands stay the way to take the offer.
            self.cards.lock().skipped.insert(dialog);
        }
    }

    /// The owner pressed the button of a taken card: the fresh restart, then the card closed with
    /// what it did. One refused before anything changed keeps the card open and says why.
    pub(super) async fn take_restart(&self, card: &Card, offer: &str, press: &Press) {
        match self.lead.restart_fresh(offer).await {
            Ok(done) => {
                self.cards.remove(&card.dialog);
                let status = taken(self.language, done.requeued, &done.started);
                self.close(card, &format!("{}\n\n{status}", card.body))
                    .await;
            }
            Err(why) => {
                self.cards.reopen(&card.dialog);
                let note = json!({"content": neutral(&why), "flags": 64});
                if let Err(e) = self
                    .rest
                    .follow_up(self.application, &press.token, note)
                    .await
                {
                    log::info("restart press outcome not sent", &[("error", &e)]);
                }
            }
        }
        self.wake.notify_one();
    }
}
