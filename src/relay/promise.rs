//! Watch follow-ups from confirmed lead posts, never from pending deliveries. The durable receipt
//! identifies the room the owner actually read, and orders follow-ups even at the same timestamp.

use std::time::Duration;

use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};

use crate::config::Language;
use crate::jobs::Jobs;
use crate::jobs::event::{Emit, EventKind, Severity, one_line};
use crate::store::coord::{CoordDone, CoordWrite, Doc, PROMISE};
use crate::store::promise::{END, PostedPart, WorkRun};
use crate::store::relay::{RelayDone, RelayWrite};
use crate::store::{Reads, Store};
use crate::sys::now_ms;

mod legacy;

const GRACE_MS: i64 = 10 * 60_000;
const WATCH_MS: i64 = 24 * 3_600_000;
const UNKNOWN_WAIT_MS: i64 = 3_600_000;
const MISSED_MAX: u8 = 2;
const CHECK: Duration = Duration::from_secs(5);
const EVERY_MS: std::ops::RangeInclusive<i64> = 5 * 60_000..=12 * 3_600_000;
const AHEAD_MAX_MS: i64 = 36 * 3_600_000;

// Serialize registration, cancellation and firing. Posts can still arrive during registration;
// the writer rechecks the receipt before committing.
static WATCH: Mutex<()> = Mutex::const_new(());

#[derive(Debug, Serialize, Deserialize)]
struct Kept {
    #[serde(flatten)]
    anchor: PostedPart,
    said: String,
    watch: Schedule,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Schedule {
    By {
        at: i64,
    },
    Every {
        period: i64,
        due: i64,
        cursor: i64,
        missed: u8,
        key: Option<String>,
    },
    When {
        key: Option<String>,
        told: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<WorkRun>,
    },
}

impl Kept {
    fn work_key(&self) -> Option<&str> {
        match &self.watch {
            Schedule::When { key, .. } => key.as_deref(),
            Schedule::By { .. } | Schedule::Every { .. } => None,
        }
    }

    fn base_id(&self) -> String {
        let p = &self.anchor;
        match self.watch {
            Schedule::By { at } => {
                format!(
                    "by:{}:{}/{}/{}@{at}",
                    p.relay, p.destination, p.room, p.message
                )
            }
            Schedule::Every { .. } => repeat_id(&p.relay, &p.destination),
            Schedule::When { .. } => format!(
                "when:{}:{}/{}/{}",
                p.relay, p.destination, p.room, p.message
            ),
        }
    }

    fn same_schedule(&self, other: &Self) -> bool {
        match (&self.watch, &other.watch) {
            (Schedule::By { at: a }, Schedule::By { at: b })
            | (Schedule::Every { period: a, .. }, Schedule::Every { period: b, .. }) => a == b,
            (Schedule::When { key, .. }, Schedule::When { key: other, .. }) => key == other,
            _ => false,
        }
    }
}

fn repeat_id(relay: &str, room: &str) -> String {
    format!("every:{relay}:{room}")
}

fn origin_id(relay: &str, room: &str, message: &str) -> String {
    format!("{relay}:{room}/{message}")
}

async fn barrier(store: &Store, id: String, mark: i64) -> Result<(), String> {
    store
        .coord(CoordWrite::Put {
            kind: END.into(),
            id,
            doc: mark.to_string(),
            expect: None,
        })
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Register exactly one follow-up for the latest posted answer, not its words. Delays and
/// periods start at the receipt, so retries don't shift the deadline.
pub(crate) async fn set(
    store: &Store,
    reference: &str,
    at: Option<&str>,
    every: Option<&str>,
    key: Option<&str>,
    language: Language,
) -> Result<String, String> {
    let Some((relay, room, message)) = crate::hub::owner::cited(reference) else {
        return Err("message: the owner message as <relay>:<room>/<message>".into());
    };
    let _guard = WATCH.lock().await;
    let (relay, room, message) = (relay.to_owned(), room.to_owned(), message.to_owned());
    let anchor = store
        .read(move |r| r.promise_anchor(&relay, &room, &message))
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            format!("no fully confirmed lead answer to {reference}; post the answer first")
        })?;
    let watch = match (at, every, key) {
        (Some(at), None, None) => {
            let at = crate::hub::timers::at_ms(at, anchor.at_ms)?;
            if at > anchor.at_ms.saturating_add(AHEAD_MAX_MS) {
                return Err("at: at most 36h from the answer".into());
            }
            Schedule::By { at }
        }
        (None, Some(every), None) => {
            let period = crate::config::parse_duration(every)
                .map(crate::jobs::duration_ms)
                .filter(|p| EVERY_MS.contains(p))
                .ok_or("every: a duration from 5m to 12h")?;
            Schedule::Every {
                period,
                due: anchor.at_ms.saturating_add(period),
                cursor: anchor.id,
                missed: 0,
                key: None,
            }
        }
        (None, None, Some(key)) => {
            let key = key.to_owned();
            let since = anchor.at_ms;
            let (run, key) = store
                .read(move |r| Ok((r.promise_run(&key, since)?, key)))
                .await
                .map_err(|e| e.to_string())?;
            Schedule::When {
                key: Some(key),
                run: Some(run.ok_or("key: no such work session active since this answer")?),
                told: false,
            }
        }
        _ => return Err("give exactly one of at, every or key".into()),
    };
    let said = notice_label(&watch, language);
    let kept = Kept {
        anchor,
        said,
        watch,
    };
    register(store, kept, reference, language).await
}

fn target(r: &Reads, kept: &Kept) -> rusqlite::Result<Option<(String, Option<Doc>)>> {
    let mut id = kept.base_id();
    let lane = kept.work_key();
    let origin = origin_id(&kept.anchor.relay, &kept.anchor.room, &kept.anchor.message);
    let repeating = matches!(kept.watch, Schedule::Every { .. });
    let mark = kept.anchor.id;
    let ended = |id: &str| -> rusqlite::Result<bool> {
        Ok(r.coord(END, id)?
            .and_then(|d| d.body.parse::<i64>().ok())
            .is_some_and(|end| end >= mark))
    };
    if ended(&origin)? || (repeating && ended(&id)?) {
        return Ok(None);
    }
    let mut old = r.coord(PROMISE, &id)?;
    // An older work watch can live at the unsuffixed ID. Renew only the same lane.
    if let Some(key) = lane
        && !old.as_ref().is_some_and(|doc| {
            serde_json::from_str::<Kept>(&doc.body).is_ok_and(|p| p.work_key() == Some(key))
        })
    {
        id.push(':');
        id.push_str(key);
        old = r.coord(PROMISE, &id)?;
    }
    Ok(Some((id, old)))
}

fn registration_notice(language: Language, label: &str) -> String {
    let heading = match language {
        Language::Korean => "약속이 등록되었습니다",
        Language::English => "Follow-up registered",
    };
    format!("{heading} · {label}")
}

async fn register(
    store: &Store,
    kept: Kept,
    reference: &str,
    language: Language,
) -> Result<String, String> {
    let mark = kept.anchor.id;
    let ((id, old), kept) = store
        .read(move |r| Ok(target(r, &kept)?.map(|slot| (slot, kept))))
        .await
        .map_err(|e| e.to_string())?
        .ok_or("follow-up ended; post a fresh answer first")?;
    if let Some(doc) = old {
        match serde_json::from_str::<Kept>(&doc.body) {
            Ok(old) if old.anchor.id >= mark => {
                return if old.anchor.id == mark && kept.same_schedule(&old) {
                    Ok(format!("follow-up to {reference} already registered"))
                } else {
                    Err("a follow-up is already registered; post a fresh answer first".into())
                };
            }
            Err(_) if !replace(store, PROMISE, doc, None).await? => {
                return Err("follow-up changed during registration".into());
            }
            _ => {}
        }
    }
    let lifetime = if matches!(kept.watch, Schedule::By { .. }) {
        AHEAD_MAX_MS
    } else {
        WATCH_MS
    };
    if now_ms().saturating_sub(kept.anchor.at_ms) >= lifetime {
        return Err("answer too old; post a fresh answer first".into());
    }
    let notice = registration_notice(language, &kept.said);
    let watch = CoordWrite::Put {
        kind: PROMISE.into(),
        id,
        doc: serde_json::to_string(&kept).map_err(|e| e.to_string())?,
        expect: None,
    };
    let done = store
        .relay(RelayWrite::SetPromise {
            anchor: kept.anchor,
            watch,
            notice,
        })
        .await
        .map_err(|e| e.to_string())?;
    if done != RelayDone::PromiseSet(true) {
        return Err(
            "answer changed or already used for a follow-up; a fresh confirmed answer is required"
                .into(),
        );
    }
    Ok(format!(
        "follow-up to {reference} registered · {}",
        kept.said
    ))
}

async fn replace(store: &Store, kind: &str, doc: Doc, next: Option<&Kept>) -> Result<bool, String> {
    let result = store
        .coord(swap(kind, doc, next)?)
        .await
        .map_err(|e| e.to_string())?;
    Ok(result == CoordDone::Done)
}

/// Replaces `doc` with `next`, or deletes it, only while it reads as it was read.
fn swap(kind: &str, doc: Doc, next: Option<&Kept>) -> Result<CoordWrite, String> {
    let body = next
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| e.to_string())?;
    Ok(CoordWrite::Swap {
        kind: kind.into(),
        id: doc.id,
        old: doc.body,
        doc: body,
    })
}

/// Ends the watches tied to this owner request and the repeating updates in its room.
pub(crate) async fn end(store: &Store, reference: &str) -> Result<String, String> {
    let Some((relay, room, message)) = crate::hub::owner::cited(reference) else {
        return Err("message: the owner message as <relay>:<room>/<message>".into());
    };
    let _guard = WATCH.lock().await;
    let mark = store
        .read(Reads::last_post_id)
        .await
        .map_err(|e| e.to_string())?;
    barrier(store, origin_id(relay, room, message), mark).await?;
    barrier(store, repeat_id(relay, room), mark).await?;
    let docs = store
        .read(|r| r.coord_all(PROMISE))
        .await
        .map_err(|e| e.to_string())?;
    let mut count = 0;
    for doc in docs {
        let Ok(p) = serde_json::from_str::<Kept>(&doc.body) else {
            replace(store, PROMISE, doc, None).await?;
            continue;
        };
        let anchor = &p.anchor;
        if anchor.relay == relay
            && anchor.id <= mark
            && ((anchor.room == room && anchor.message == message)
                || (matches!(p.watch, Schedule::Every { .. }) && anchor.destination == room))
            && replace(store, PROMISE, doc, None).await?
        {
            count += usize::from(!matches!(
                p.watch,
                Schedule::When {
                    key: None,
                    told: true,
                    ..
                }
            ));
        }
    }
    Ok(format!("{count} watched follow-up(s) to {reference} ended"))
}

/// Cancellation needs a confirmed follow-up newer than both the timer and the last promise.
pub(crate) async fn timer_followed(
    store: &Store,
    relay: String,
    room: String,
    message: String,
    mark: i64,
) -> Result<bool, String> {
    let _guard = WATCH.lock().await;
    store
        .read(move |r| r.timer_follow_up(&relay, &room, &message, mark))
        .await
        .map_err(|e| e.to_string())
}

fn notice_label(watch: &Schedule, language: Language) -> String {
    match (watch, language) {
        (Schedule::By { at }, _) => when(*at),
        (Schedule::Every { period, .. }, Language::Korean) if period % 3_600_000 == 0 => {
            format!("{}시간마다", period / 3_600_000)
        }
        (Schedule::Every { period, .. }, language) => {
            let minutes = period / 60_000;
            let seconds = (period % 60_000) / 1000;
            match (language, seconds) {
                (Language::Korean, 0) => format!("{minutes}분마다"),
                (Language::Korean, _) => format!("{minutes}분 {seconds}초마다"),
                (Language::English, 0) => format!("every {minutes} min"),
                (Language::English, _) => format!("every {minutes} min {seconds} s"),
            }
        }
        (Schedule::When { .. }, Language::Korean) => "작업 보고 또는 종료 시".into(),
        (Schedule::When { .. }, Language::English) => "when work reports or ends".into(),
    }
}

/// Drain only receipts left by a previous automatic reader. Once those turns settle,
/// this hub never queries the legacy queue again.
pub(crate) async fn run(
    store: Store,
    jobs: Jobs,
    mut stop: watch::Receiver<bool>,
) -> Result<(), String> {
    let mut importing = true;
    while !*stop.borrow() {
        if importing {
            let language = jobs.ctx().config.borrow().hub.language;
            importing = legacy::drain(&store, language).await?;
        }
        check(&store, &jobs, now_ms()).await?;
        tokio::select! {
            () = tokio::time::sleep(CHECK) => {}
            _ = stop.changed() => break,
        }
    }
    Ok(())
}

enum Step {
    Wait,
    Done,
    Save,
    Wake {
        why: String,
        again: bool,
        slot: String,
    },
}

async fn check(store: &Store, jobs: &Jobs, now: i64) -> Result<(), String> {
    let _guard = WATCH.lock().await;
    let watches = store
        .read(|r| r.coord_all(PROMISE))
        .await
        .map_err(|e| e.to_string())?;
    for doc in watches {
        let Ok(mut kept) = serde_json::from_str::<Kept>(&doc.body) else {
            replace(store, PROMISE, doc, None).await?;
            continue;
        };
        match step(store, &mut kept, now).await? {
            Step::Wait => {}
            Step::Done => {
                replace(store, PROMISE, doc, None).await?;
            }
            Step::Save => {
                replace(store, PROMISE, doc, Some(&kept)).await?;
            }
            Step::Wake { why, again, slot } => {
                let a = &kept.anchor;
                // As with a timer, renew retention before dropping the watch's protection.
                // A receipt can outlive a request that is no longer answerable.
                let keep = RelayWrite::Keep {
                    relay: a.relay.clone(),
                    room: a.room.clone(),
                    message: a.message.clone(),
                };
                if store.relay(keep).await.map_err(|e| e.to_string())? != RelayDone::Kept(true) {
                    replace(store, PROMISE, doc, None).await?;
                    continue;
                }
                // Each repeat period gets its own outbox identity. The event commits together with
                // the watch's next state, and only while the watch reads as it was read.
                let id = format!("promise:{}:{}:{slot}", a.at_ms, a.id);
                let event = Emit::new(EventKind::PromiseDue, Severity::Attention, true, &doc.id)
                    .with("answers", origin_id(&a.relay, &a.room, &a.message))
                    .with("room", &a.destination)
                    .with("id", id)
                    .with("set", when(a.at_ms))
                    .with("said", one_line(&kept.said, 160))
                    .with("why", &why);
                let write = swap(PROMISE, doc, again.then_some(&kept))?;
                jobs.hub_event_with(event, write)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

async fn latest_update(
    store: &Store,
    a: &PostedPart,
    after: i64,
) -> Result<Option<(i64, i64)>, String> {
    let a = a.clone();
    store
        .read(move |r| r.followed_post(&a, after, None))
        .await
        .map_err(|e| e.to_string())
}

async fn answered(store: &Store, a: &PostedPart, since: Option<i64>) -> Result<bool, String> {
    let a = a.clone();
    store
        .read(move |r| r.followed_answer(&a, since))
        .await
        .map_err(|e| e.to_string())
}

async fn step(store: &Store, kept: &mut Kept, now: i64) -> Result<Step, String> {
    let a = &kept.anchor;
    let id = a.id;
    if !store
        .read(move |r| r.post_exists(id))
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(Step::Done);
    }
    match &mut kept.watch {
        Schedule::By { at } if now >= at.saturating_add(GRACE_MS) => {
            Ok(if answered(store, a, None).await? {
                Step::Done
            } else {
                Step::Wake {
                    why: format!("no follow-up to this request by {}", when(*at)),
                    again: false,
                    slot: format!("by:{at}"),
                }
            })
        }
        Schedule::By { .. } => Ok(Step::Wait),
        Schedule::Every {
            period,
            due,
            cursor,
            missed,
            key,
        } => {
            if !EVERY_MS.contains(period)
                || now.saturating_sub(a.at_ms) >= WATCH_MS
                || closed(store, key.clone()).await?
            {
                return Ok(Step::Done);
            }
            if now < due.saturating_add(GRACE_MS) {
                return Ok(Step::Wait);
            }
            if let Some((row, at)) = latest_update(store, a, *cursor).await? {
                *cursor = row;
                *missed = 0;
                *due = at.saturating_add(*period);
                return Ok(Step::Save);
            }
            // Count every elapsed deadline, but emit only one wake after downtime.
            let slot = format!("every:{due}");
            let wait = due.saturating_add(GRACE_MS);
            let spans = now
                .saturating_sub(wait)
                .div_euclid(*period)
                .saturating_add(1);
            *due = due.saturating_add(period.saturating_mul(spans));
            *missed = missed.saturating_add(u8::try_from(spans).unwrap_or(MISSED_MAX));
            let again = *missed < MISSED_MAX;
            let why = if again {
                "a promised update period passed without a follow-up to this request"
            } else {
                "a second period passed without a follow-up to this request; this repeat is no longer watched"
            };
            Ok(Step::Wake {
                why: why.into(),
                again,
                slot,
            })
        }
        // Legacy unbound watches get their original one-hour reminder. A linked discovery
        // record was already told and has separate durable watches for each bound lane.
        Schedule::When {
            key: None, told, ..
        } => {
            let age = now.saturating_sub(a.at_ms);
            if *told || age >= WATCH_MS {
                return Ok(Step::Done);
            }
            if age < UNKNOWN_WAIT_MS {
                return Ok(Step::Wait);
            }
            Ok(if answered(store, a, None).await? {
                Step::Done
            } else {
                Step::Wake {
                    why: "no work session linked and no follow-up to this request for an hour"
                        .into(),
                    again: false,
                    slot: "when:check".into(),
                }
            })
        }
        Schedule::When {
            key: Some(lane),
            run,
            ..
        } => work_step(store, a, lane, run.clone(), now).await,
    }
}

async fn work_step(
    store: &Store,
    a: &PostedPart,
    lane: &str,
    run: Option<WorkRun>,
    now: i64,
) -> Result<Step, String> {
    let since = a.at_ms;
    let until = since.saturating_add(WATCH_MS);
    let key = lane.to_owned();
    let trigger = store
        .read(move |r| r.work_end_after(&key, run.as_ref(), since, until))
        .await
        .map_err(|e| e.to_string())?;
    let Some((at, how)) = trigger.filter(|(at, _)| *at <= now) else {
        return Ok(if now >= until { Step::Done } else { Step::Wait });
    };
    Ok(if answered(store, a, Some(at)).await? {
        Step::Done
    } else {
        Step::Wake {
            why: format!(
                "work session {lane}: {how} at {}, with no follow-up",
                when(at)
            ),
            again: false,
            slot: format!("when:report:{lane}"),
        }
    })
}

async fn closed(store: &Store, key: Option<String>) -> Result<bool, String> {
    let Some(key) = key else {
        return Ok(false);
    };
    store
        .read(move |r| r.lane_closed(&key))
        .await
        .map(|v| v.is_some())
        .map_err(|e| e.to_string())
}

fn when(ms: i64) -> String {
    Timestamp::from_millisecond(ms).map_or_else(
        |_| ms.to_string(),
        |t| {
            t.to_zoned(TimeZone::system())
                .strftime("%Y-%m-%d %H:%M %:z")
                .to_string()
        },
    )
}

#[cfg(test)]
#[path = "promise_tests.rs"]
mod tests;
