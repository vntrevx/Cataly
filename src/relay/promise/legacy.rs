//! Settle the previous writer's outstanding answers before checking their deadlines.
//! Nothing here observes new messages. A multipart turn may finish after hub startup.

mod phrases;

use super::{
    CoordWrite, Kept, Language, PROMISE, PostedPart, Reads, RelayWrite, Schedule, Store, TimeZone,
    WATCH, notice_label, registration_notice, repeat_id, target,
};
use phrases::Kind;

/// True only if a part of an inherited answer is still being delivered.
pub(super) async fn drain(store: &Store, language: Language) -> Result<bool, String> {
    let _guard = WATCH.lock().await;
    let batch = store
        .read(Reads::legacy_answers)
        .await
        .map_err(|e| e.to_string())?;
    let mut decoder = None;
    for (anchor, text) in batch.answers {
        let text = crate::sys::secrets::mask_all(&text);
        let (kinds, stop) = if text.is_empty() {
            (Vec::new(), false)
        } else {
            let (patterns, zone) = match &decoder {
                Some(reader) => reader,
                None => decoder.insert((phrases::patterns()?, TimeZone::system())),
            };
            phrases::read(patterns, &text, anchor.at_ms, zone)
        };
        let promised = !kinds.is_empty();
        let mut changes = Vec::new();
        let mut labels = Vec::new();
        if promised || stop {
            let a = anchor.clone();
            (changes, labels) = store
                .read(move |r| prepare(r, &a, &text, kinds, stop, language))
                .await
                .map_err(|e| e.to_string())?;
        }
        let notice =
            (!labels.is_empty()).then(|| registration_notice(language, &labels.join(" / ")));
        store
            .relay(RelayWrite::ImportPromise {
                anchor,
                changes,
                promised,
                notice,
            })
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(batch.posting)
}

fn prepare(
    r: &Reads,
    a: &PostedPart,
    text: &str,
    kinds: Vec<Kind>,
    stop: bool,
    language: Language,
) -> rusqlite::Result<(Vec<CoordWrite>, Vec<String>)> {
    let mut changes = Vec::new();
    let mut labels = Vec::new();
    if stop {
        let id = repeat_id(&a.relay, &a.destination);
        if r.coord(PROMISE, &id)?.is_some_and(|doc| {
            serde_json::from_str::<Kept>(&doc.body).is_ok_and(|old| old.anchor.id <= a.id)
        }) {
            changes.push(CoordWrite::Delete {
                kind: PROMISE.into(),
                id,
            });
        }
    }
    let lane = if kinds.iter().any(|k| !matches!(k, Kind::By(_))) {
        r.legacy_lane(a, |key| named(text, key))?
    } else {
        None
    };
    for kind in kinds {
        let watch = match kind {
            Kind::By(at) => Schedule::By { at },
            Kind::Every(_) if stop => continue,
            Kind::Every(period) => Schedule::Every {
                period,
                due: a.at_ms.saturating_add(period),
                cursor: a.id,
                missed: 0,
                key: lane.clone(),
            },
            Kind::When => Schedule::When {
                key: lane.clone(),
                told: false,
                run: lane
                    .as_deref()
                    .map(|key| r.promise_run(key, a.at_ms))
                    .transpose()?
                    .flatten(),
            },
        };
        let said = notice_label(&watch, language);
        let kept = Kept {
            anchor: a.clone(),
            said,
            watch,
        };
        let Some((id, old)) = target(r, &kept)? else {
            continue;
        };
        if old.is_some_and(|d| {
            serde_json::from_str::<Kept>(&d.body).is_ok_and(|p| p.anchor.id >= a.id)
        }) {
            continue;
        }
        let doc = serde_json::to_string(&kept)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        labels.push(kept.said);
        changes.push(CoordWrite::Put {
            kind: PROMISE.into(),
            id,
            doc,
            expect: None,
        });
    }
    Ok((changes, labels))
}

fn named(text: &str, key: &str) -> bool {
    let part = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    text.match_indices(key).any(|(at, _)| {
        let before = text.get(..at).and_then(|t| t.chars().next_back());
        let after = text.get(at + key.len()..).unwrap_or_default();
        before.is_none_or(|c| !part(c))
            && (after.chars().next().is_none_or(|c| !part(c))
                || after
                    .strip_prefix('.')
                    .is_some_and(|rest| rest.chars().next().is_none_or(|c| !part(c))))
    })
}
