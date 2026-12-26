//! An owner-selected destination, not a prompt or a process handle. A restart can
//! replace the process; a new conversation or a reopened lane cannot inherit the wake.

use serde::{Deserialize, Serialize};

use super::inbox::{self, HUB_SENDER, Message, QUOTA_PREFIX, Receipt, ReceiptState};
use super::lead::Lead;
use super::{Runtime, Snapshot};
use crate::lanes::{Lanes, record};

const NOTICE: &str = "[scheduled reset confirmed] OMP confirmed the owner's scheduled usage reset. \
    Continue the owner's unfinished work in this conversation, respecting any later stop or approval. \
    Do not spend another reset, buy usage, or switch models or accounts. If still limited, stop and report.";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Continuation {
    session_id: String,
    session_file: String,
    work: Option<Work>,
    /// The original lead hand-off. A standalone control never creates one.
    #[serde(rename = "message", default, skip_serializing_if = "Option::is_none")]
    pub(crate) reply_to: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Work {
    key: String,
    run_id: String,
}

impl Continuation {
    pub(crate) async fn capture<T: Runtime>(
        lead: &Lead<T>,
        lanes: &Lanes<T>,
        target: &str,
    ) -> Result<Self, String> {
        let binding = if target == "chat" {
            lead.continuation(None).await?
        } else if let Some(key) = target.strip_prefix("work:") {
            if let Some(error) = record::key_error(key) {
                return Err(error);
            }
            lanes.continuation(key, None).await?
        } else {
            return Err("resume must be chat or work:<key>".into());
        };
        binding.ok_or_else(|| format!("{target} has no resumable, unheld local conversation"))
    }

    pub(crate) fn label(&self) -> String {
        self.work
            .as_ref()
            .map_or_else(|| "chat".into(), |w| format!("work:{}", w.key))
    }

    pub(crate) async fn current<T: Runtime>(
        &self,
        lead: &Lead<T>,
        lanes: &Lanes<T>,
    ) -> Result<bool, String> {
        let binding = match &self.work {
            None => lead.continuation(None).await?,
            Some(work) => lanes.continuation(&work.key, None).await?,
        };
        Ok(binding.as_ref().is_some_and(|other| self.matches(other)))
    }

    pub(crate) async fn dispatch<T: Runtime>(
        &self,
        lead: &Lead<T>,
        lanes: &Lanes<T>,
        id: &str,
    ) -> Result<bool, String> {
        // A stale target ends the order. An unavailable one leaves confirmation
        // durable for recovery; only the same inbox identity can be dispatched.
        let send = Some((self, id));
        let binding = match &self.work {
            None => lead.continuation(send).await?,
            Some(work) => lanes.continuation(&work.key, send).await?,
        };
        Ok(binding.is_some())
    }

    pub(super) fn chat(session_id: String, session_file: String) -> Self {
        Self {
            session_id,
            session_file,
            work: None,
            reply_to: None,
        }
    }

    pub(crate) fn work(rec: record::Record) -> Option<Self> {
        if !rec.can_continue() {
            return None;
        }
        Some(Self {
            session_id: rec.session_id?,
            session_file: rec.session_file?,
            reply_to: None,
            work: Some(Work {
                key: rec.key,
                run_id: rec.run_id,
            }),
        })
    }

    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.work == other.work
            && self.session_id == other.session_id
            && inbox::same_file(&self.session_file, &other.session_file)
    }

    fn bound_to(&self, snapshot: &Snapshot) -> bool {
        snapshot.session_id.as_ref() == Some(&self.session_id)
            && snapshot
                .session_file
                .as_deref()
                .is_some_and(|file| inbox::same_file(file, &self.session_file))
    }

    /// The inbox outlives the schedule document. Keep the binding with the once-only
    /// identity, never in the model's text or in a caller-supplied request ID.
    pub(crate) fn message(&self, id: &str) -> Result<Message, String> {
        let binding = serde_json::to_string(self).map_err(|e| e.to_string())?;
        let text = match &self.reply_to {
            Some(tag) => format!(
                "{NOTICE}\nThis wake has no automatic reply. Post the result of that work with \
                 the cataly tool: op answer, message {tag}, text (omit id and room)."
            ),
            None => NOTICE.into(),
        };
        Ok(Message {
            sender: HUB_SENDER.into(),
            text,
            urgent: true,
            owner: false,
            identity: Some(format!("{QUOTA_PREFIX}reset:{id}:{binding}")),
            request_id: Some(format!("scheduled-reset:{id}")),
        })
    }

    pub(crate) fn binding(identity: &str) -> Option<&str> {
        identity.strip_prefix(QUOTA_PREFIX)?.strip_prefix("reset:")
    }

    pub(crate) fn matches_notice(
        binding: &str,
        snapshot: &Snapshot,
        lane: Option<&record::Record>,
    ) -> bool {
        let Some((_, json)) = binding.split_once(':') else {
            return false;
        };
        let Ok(expected) = serde_json::from_str::<Self>(json) else {
            return false;
        };
        expected.bound_to(snapshot)
            && match (&expected.work, lane) {
                (None, None) => true,
                (Some(work), Some(rec)) => {
                    rec.can_continue()
                        && rec.key == work.key
                        && rec.run_id == work.run_id
                        && rec.session_id == snapshot.session_id
                        && rec.session_file == snapshot.session_file
                        && rec.handle.as_ref() == Some(&snapshot.handle)
                }
                _ => false,
            }
    }

    pub(crate) fn admitted(receipt: &Receipt) -> bool {
        !matches!(receipt.state, ReceiptState::Failed | ReceiptState::InDoubt)
    }
}
