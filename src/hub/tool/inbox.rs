//! Cataly's own inbox through the `cataly` tool (COORD req. 21-22): `inbox` lists it as `cataly chat
//! inbox` does, with the same numbers, and `inbox.confirm` records an in-doubt entry delivered only
//! on the proof the inbox confirms every batch by: its marker in a user entry of the session file
//! it was written to (DESIGN 9.3). The lead's recollection is not that proof, and nothing here sends
//! an entry again.

use std::fmt::Write as _;

use crate::host::inbox::{LEAD, Listed, marker};
use crate::omp::transcript::{self, Found};
use crate::store::Store;
use crate::store::host::{HostDone, HostWrite};

/// What a refusal says about an entry the lead cannot prove.
const OWNER_SETTLES: &str = "it stays in doubt; do not resend it";

/// The inbox as `cataly chat inbox` lists it: number, state (a quiet entry is a note), sender,
/// when it was queued and its start.
pub(super) fn list(entries: &[Listed]) -> String {
    if entries.is_empty() {
        return "your inbox is empty".into();
    }
    let mut out = String::new();
    for e in entries {
        let state = if e.state == "pending" && !e.wakes {
            "note"
        } else {
            e.state.as_str()
        };
        let _ = writeln!(
            out,
            "{:>3}  {state:<9} {:<12} {}  {}",
            e.index,
            e.sender,
            crate::jobs::instant_text(e.queued_ms),
            e.preview
        );
        if out.len() >= 32 * 1024 && entries.len() > e.index {
            let _ = writeln!(
                out,
                "… {} more entries; use the local CLI for the full list",
                entries.len() - e.index
            );
            break;
        }
    }
    if entries.iter().any(|e| e.state == "in_doubt") {
        out.push_str(
            "An in_doubt entry may or may not have reached you and is never sent again by itself: \
             inbox.confirm (index) records it delivered once your session file shows it.",
        );
    }
    out.trim_end().to_string()
}

/// `inbox.confirm`: entry `index` of the lead's inbox, in doubt, is recorded delivered with every
/// entry of its batch when the session file its batch was written to holds the batch's marker in a
/// user entry. Anything less (absent, missing, partly unreadable, found in another session) is
/// refused and changes nothing.
pub(super) async fn confirm(store: &Store, index: usize) -> Result<String, String> {
    let rows = store
        .read(|r| r.inbox_open(LEAD))
        .await
        .map_err(|e| e.to_string())?;
    let count = rows.len();
    let row = index
        .checked_sub(1)
        .and_then(|n| rows.get(n))
        .ok_or_else(|| format!("no entry {index}; your inbox has {count} (op inbox lists them)"))?;
    if row.state != "in_doubt" {
        return Err(format!(
            "entry {index} is {}: only an entry in doubt is confirmed",
            row.state
        ));
    }
    let id = row
        .delivery_id
        .clone()
        .ok_or_else(|| format!("entry {index} names no delivery; {OWNER_SETTLES}"))?;
    let delivery = {
        let id = id.clone();
        store
            .read(move |r| r.delivery(&id))
            .await
            .map_err(|e| e.to_string())?
    }
    .ok_or_else(|| format!("entry {index}: its delivery {id} is not recorded; {OWNER_SETTLES}"))?;
    if delivery.state != "in_doubt" {
        let detail = delivery
            .detail
            .map_or_else(String::new, |d| format!(" ({d})"));
        return Err(format!(
            "entry {index}: its batch is {}{detail}; {OWNER_SETTLES}",
            delivery.state
        ));
    }
    let found = transcript::search(delivery.session_file.into(), marker(&id)).await;
    let missing = match found {
        Ok(Found::Yes) => None,
        Ok(Found::Absent) => Some("the session file it was written to holds no entry of it".into()),
        Ok(Found::Missing) => Some("the session file it was written to is missing".into()),
        Ok(Found::Unknown(why)) => Some(format!(
            "its session file could not be checked whole ({why})"
        )),
        Err(e) => Some(format!("its session file could not be read ({e})")),
    };
    if let Some(why) = missing {
        return Err(format!(
            "entry {index} is not confirmed: {why}. What you recall of the conversation is not \
             proof; {OWNER_SETTLES}"
        ));
    }
    let batch: Vec<String> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.state == "in_doubt" && r.delivery_id.as_deref() == Some(id.as_str()))
        .map(|(n, _)| (n + 1).to_string())
        .collect();
    let settled = store
        .host(HostWrite::ConfirmDoubted {
            target: LEAD.into(),
            ids: vec![delivery.id],
        })
        .await
        .map_err(|e| e.to_string())?;
    if settled != HostDone::Rows(1) {
        return Err("that batch is no longer in doubt; re-list the inbox before acting".into());
    }
    Ok(format!(
        "entry {index} arrived: {} is in the session file it was written to; recorded as delivered \
         (entries {} of that batch)",
        marker(&id),
        batch.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::host::{Admit, DeliveryRow};
    use crate::store::tests::open_temp;

    fn admit(text: &str) -> HostWrite {
        HostWrite::Admit(Admit {
            target: LEAD.into(),
            request_id: None,
            digest: format!("d-{text}"),
            sender: "owner".into(),
            text: text.into(),
            urgent: true,
            owner: true,
            identity: None,
        })
    }

    /// Writes the open entries not yet in a batch as batch `id` into `file`, then resolves it `state`.
    async fn batch(store: &Store, id: &str, file: &std::path::Path, state: &str) {
        let open = store.read(|r| r.inbox_open(LEAD)).await.unwrap();
        let delivery = DeliveryRow {
            id: id.into(),
            target: LEAD.into(),
            handle: "h".into(),
            session_id: "s".into(),
            session_file: file.display().to_string(),
            kind: "wake".into(),
            text: marker(id),
            state: "sent".into(),
            resent: false,
            created_ms: 1,
            sent_ms: 1,
            detail: None,
        };
        let inbox = open
            .iter()
            .filter(|r| r.state == "pending")
            .map(|r| r.id)
            .collect();
        store
            .host(HostWrite::Send { delivery, inbox })
            .await
            .unwrap();
        let resolve = HostWrite::Resolve {
            id: id.into(),
            state: state.into(),
            detail: Some("no entry".into()),
        };
        assert!(matches!(
            store.host(resolve).await.unwrap(),
            HostDone::Rows(1)
        ));
    }

    fn user_entry(text: &str) -> String {
        let entry = serde_json::json!({"type": "message", "message": {"role": "user", "content": [{"type": "text", "text": text}]}});
        format!("{{\"type\":\"session\",\"id\":\"s\"}}\n{entry}\n")
    }

    async fn states(store: &Store) -> Vec<String> {
        let rows = store.read(|r| r.inbox_open(LEAD)).await.unwrap();
        rows.into_iter().map(|r| r.state).collect()
    }

    /// An entry in doubt is confirmed only on its marker in its own session file: an absent entry,
    /// a batch found in another session or an entry not in doubt are refused and change nothing;
    /// once the file shows the batch, every entry of it is delivered.
    #[tokio::test]
    async fn an_entry_in_doubt_is_confirmed_only_on_its_session_file() {
        let (store, _writer, _dir) = open_temp("lead-inbox-confirm");
        let files = crate::sys::fs::tests::scratch("lead-inbox-confirm-files");
        let (own, other) = (files.join("own.jsonl"), files.join("other.jsonl"));
        std::fs::write(&own, user_entry("[cataly:other1] something else")).unwrap();
        for text in ["first", "second"] {
            store.host(admit(text)).await.unwrap();
        }
        batch(&store, "dd1", &own, "in_doubt").await;
        store.host(admit("third")).await.unwrap();
        std::fs::write(&other, user_entry("[cataly:mis1] third")).unwrap();
        batch(&store, "mis1", &other, "misdelivered").await;
        store.host(admit("fourth")).await.unwrap();
        let doubt = ["in_doubt", "in_doubt", "in_doubt", "pending"].map(String::from);
        assert_eq!(states(&store).await, doubt);

        let absent = confirm(&store, 2).await.unwrap_err();
        assert!(absent.contains("holds no entry"), "{absent}");
        let misdelivered = confirm(&store, 3).await.unwrap_err();
        assert!(misdelivered.contains("misdelivered"), "{misdelivered}");
        let pending = confirm(&store, 4).await.unwrap_err();
        assert!(pending.contains("is pending"), "{pending}");
        assert!(confirm(&store, 5).await.is_err() && confirm(&store, 0).await.is_err());
        assert_eq!(states(&store).await, doubt);

        std::fs::write(&own, user_entry("[cataly:dd1] owner\nfirst\nsecond")).unwrap();
        let confirmed = confirm(&store, 2).await.unwrap();
        assert!(confirmed.contains("entries 1, 2"), "{confirmed}");
        assert_eq!(
            states(&store).await,
            ["in_doubt", "pending"].map(String::from)
        );
        let delivery = store.read(|r| r.delivery("dd1")).await.unwrap().unwrap();
        assert_eq!(delivery.state, "delivered");
    }
}
