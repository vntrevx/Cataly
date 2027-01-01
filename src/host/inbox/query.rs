//! Read-only mailbox views. A request receipt needs its original admission, not just a row ID.

use super::{LEAD, Listed, Mailbox, Receipt, ReceiptState, WATCH_SENDER, handoff_matches, preview};
use crate::host::Status;
use crate::store::host::{Admission, InboxRow};
use crate::store::{Reads, StoreError};

pub(super) fn receipt_of(request_id: Option<String>, row: Option<InboxRow>) -> Receipt {
    let state = match row.as_ref().map(|r| r.state.as_str()) {
        Some("pending") => ReceiptState::Waiting,
        Some("sent") => ReceiptState::Sent,
        Some("delivered") => ReceiptState::Delivered,
        Some("failed") => ReceiptState::Failed,
        _ => ReceiptState::InDoubt,
    };
    Receipt {
        request_id,
        inbox_id: row.as_ref().map(|r| r.id),
        state,
        reason: row
            .is_none()
            .then(|| "the original inbox entry cannot be verified".into()),
        delivery_id: row.and_then(|r| r.delivery_id),
    }
}

impl Mailbox {
    /// Bind a pooled read to this mailbox's logical target.
    pub(super) fn read_target<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Reads, &str) -> rusqlite::Result<T> + Send + 'static,
    ) -> impl Future<Output = Result<T, StoreError>> {
        let target = self.target.clone();
        self.store.read(move |r| read(r, &target))
    }

    pub(super) async fn batch_rows(&self, id: &str) -> Result<Vec<InboxRow>, StoreError> {
        let id = id.to_owned();
        self.store.read(move |r| r.inbox_rows_of(&id)).await
    }

    pub(super) async fn batch_len(&self, id: &str) -> Result<usize, StoreError> {
        let id = id.to_owned();
        self.store
            .read(move |r| Ok(r.inbox_rows_of(&id)?.len()))
            .await
    }

    pub(super) async fn row(
        &self,
        request_id: Option<&str>,
        id: i64,
    ) -> Result<Option<InboxRow>, StoreError> {
        let Some(request_id) = request_id else {
            return self.store.read(move |r| r.inbox_row(id)).await;
        };
        let request = request_id.to_owned();
        self.read_target(move |r, target| {
            Ok(match r.admission(target, &request)? {
                Some(Admission::Inbox(row)) if row.id == id => Some(row),
                _ => None,
            })
        })
        .await
    }

    /// A failed read is not a missing receipt: the relay must leave the hand-off queued.
    pub(crate) async fn lookup(&self, request_id: &str) -> Result<Option<Receipt>, String> {
        self.lookup_as(request_id, true).await
    }

    pub(in crate::host) async fn lookup_as(
        &self,
        request_id: &str,
        handoff: bool,
    ) -> Result<Option<Receipt>, String> {
        let request = request_id.to_owned();
        self.read_target(move |r, target| {
            let receipt = match r.admission(target, &request)? {
                // A steer never admitted a prompt. Retry normal admission, which
                // refuses conflicting request IDs while the reservation exists.
                None => return Ok(None),
                Some(Admission::Reserved) if handoff => return Ok(None),
                Some(Admission::Reserved) => Receipt {
                    request_id: Some(request),
                    inbox_id: None,
                    state: ReceiptState::Duplicate,
                    delivery_id: None,
                    reason: None,
                },
                Some(Admission::Expired) => receipt_of(Some(request), None),
                Some(Admission::Inbox(row)) if handoff && !handoff_matches(&request, &row) => {
                    Receipt {
                        request_id: Some(request),
                        inbox_id: None,
                        state: ReceiptState::Failed,
                        delivery_id: None,
                        reason: Some("this request ID belongs to a different message".into()),
                    }
                }
                Some(Admission::Inbox(row)) => receipt_of(Some(request), Some(row)),
            };
            Ok(Some(receipt))
        })
        .await
        .map_err(|e| e.to_string())
    }

    /// Admission already committed. Do not signal refusal or delivery if readback fails.
    pub(crate) async fn receipt(&self, request_id: Option<String>, id: i64) -> Receipt {
        match self.row(request_id.as_deref(), id).await {
            Ok(row) => receipt_of(request_id, row),
            Err(error) => {
                crate::log::warn(
                    "inbox receipt not read",
                    &[("target", &self.target), ("error", &error.to_string())],
                );
                Receipt {
                    reason: Some("stored; delivery not yet verified".into()),
                    ..Receipt::waiting(request_id, id)
                }
            }
        }
    }

    /// Open entries with their 1-based index.
    pub(crate) async fn list(&self) -> Result<Vec<(Listed, InboxRow)>, StoreError> {
        let rows = self.read_target(Reads::inbox_open).await?;
        Ok(rows
            .into_iter()
            .enumerate()
            .map(|(n, row)| {
                (
                    Listed {
                        index: n + 1,
                        state: row.state.clone(),
                        sender: row.sender.clone(),
                        queued_ms: row.created_ms,
                        preview: preview(&row.text),
                        wakes: row.urgent || row.owner,
                    },
                    row,
                )
            })
            .collect())
    }

    /// The number of open entries whose delivery is uncertain.
    pub(crate) async fn in_doubt_count(&self) -> Result<i64, StoreError> {
        self.read_target(Reads::inbox_in_doubt_count).await
    }

    /// Whether a written batch still waits for its entry.
    pub(crate) async fn unconfirmed(&self) -> bool {
        self.read_target(|r, target| r.has_sent_deliveries(target, None))
            .await
            .unwrap_or(false)
    }

    /// Whether a message that wakes the target (urgent or the owner's) still waits to be written.
    pub(crate) async fn waking_pending(&self) -> bool {
        self.waking_for(Status::Idle).await.unwrap_or(false)
    }

    pub(in crate::host) async fn waking_for(&self, status: Status) -> Result<bool, StoreError> {
        let skip = (self.target == LEAD && status == Status::Working).then_some(WATCH_SENDER);
        self.read_target(move |r, target| r.inbox_waking_pending(target, skip))
            .await
    }
}
