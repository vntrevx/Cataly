//! Typed access to the coordination records of `store::coord`: each kind is a JSON document type
//! with one writer (the hub), read and written with compare-and-swap on its version.

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::store::coord::{CoordDone, CoordWrite};
use crate::store::lead::OwnerAdmission;
use crate::store::{NewEvent, Store};

/// Record kinds.
pub(crate) const QUEUED: &str = "queued";
/// Files published before 0.2.9; read only by the close guard.
pub(crate) const FILE: &str = "file";
pub(crate) const BOARD: &str = "board";

pub(crate) const MOVED: &str = "busy: the record changed meanwhile; read it again";

pub(crate) async fn get<T: DeserializeOwned + Send + 'static>(
    store: &Store,
    kind: &'static str,
    id: &str,
) -> Result<Option<(T, i64)>, String> {
    let id = id.to_string();
    let doc = store
        .read(move |r| r.coord(kind, &id))
        .await
        .map_err(|e| e.to_string())?;
    doc.map(|d| {
        serde_json::from_str(&d.body)
            .map(|t| (t, d.version))
            .map_err(|e| format!("{kind} record {} damaged: {e}", d.id))
    })
    .transpose()
}

/// Every readable document of a kind, by id; a damaged one is skipped with its error.
pub(crate) async fn all<T: DeserializeOwned + Send + 'static>(
    store: &Store,
    kind: &'static str,
) -> Result<(Vec<(T, i64)>, Vec<String>), String> {
    fold(store, kind, Vec::new(), |out, doc, version| {
        out.push((doc, version));
    })
    .await
}

/// Like [`all`], but keeps only what `take` needs from each document.
pub(crate) async fn fold<T: DeserializeOwned, A: Send + 'static>(
    store: &Store,
    kind: &'static str,
    mut out: A,
    mut take: impl FnMut(&mut A, T, i64) + Send + 'static,
) -> Result<(A, Vec<String>), String> {
    store
        .read(move |r| {
            let mut damaged = Vec::new();
            r.coord_each(kind, |d| match serde_json::from_str(&d.body) {
                Ok(t) => take(&mut out, t, d.version),
                Err(e) => damaged.push(format!("{kind} {}: {e}", d.id)),
            })?;
            Ok((out, damaged))
        })
        .await
        .map_err(|e| e.to_string())
}

/// Writes a document; `expect: Some(0)` creates, `Some(v)` swaps version `v`, `None` overwrites.
pub(crate) async fn put<T: Serialize>(
    store: &Store,
    kind: &str,
    id: &str,
    doc: &T,
    expect: Option<i64>,
) -> Result<i64, String> {
    put_with(store, kind, id, doc, expect, None).await
}

/// A record committed only when the document was written.
#[derive(Clone)]
pub(super) enum Also {
    Notice(NewEvent),
    Owner(OwnerAdmission),
    Receipt {
        target: String,
        request_id: String,
        digest: String,
    },
}

/// [`put`] with one other record in the same transaction.
pub(super) async fn put_with<T: Serialize>(
    store: &Store,
    kind: &str,
    id: &str,
    doc: &T,
    expect: Option<i64>,
    also: Option<Also>,
) -> Result<i64, String> {
    let doc = serde_json::to_string(doc).map_err(|e| e.to_string())?;
    let write = CoordWrite::Put {
        kind: kind.into(),
        id: id.into(),
        doc,
        expect,
    };
    let write = match also {
        None => write,
        Some(Also::Notice(notice)) => CoordWrite::WithNotice {
            write: Box::new(write),
            notice: Box::new(notice),
        },
        Some(Also::Owner(owner)) => CoordWrite::WithOwner {
            put: Box::new(write),
            owner,
        },
        Some(Also::Receipt {
            target,
            request_id,
            digest,
        }) => CoordWrite::WithReceipt {
            write: Box::new(write),
            target,
            request_id,
            digest,
        },
    };
    match store.coord(write).await.map_err(|e| e.to_string())? {
        CoordDone::Saved(v) => Ok(v),
        CoordDone::Moved => Err(MOVED.into()),
        CoordDone::Refused(why) => Err(format!("{why}; this action runs once per owner message")),
        CoordDone::Done => Err("unexpected store answer".into()),
    }
}
