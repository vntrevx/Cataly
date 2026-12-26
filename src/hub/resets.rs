//! A one-shot owner order, not a reminder to a model that might be out of quota.
//! Reserve the owner message when scheduling. Only a pending → running claim may
//! invoke OMP; after a crash only confirmed work, never redemption, can be replayed.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{Hub, owner, timers};
use crate::config::{Config, Language};
use crate::host::Runtime;
use crate::host::continuation::Continuation;
use crate::host::lead::Lead;
use crate::jobs::event::{Emit, EventKind, Severity};
use crate::lanes::Lanes;
use crate::omp;
use crate::relay::usage_reset::Scheduled;
use crate::store::Store;
use crate::store::coord::{CoordDone, CoordWrite, Doc, USAGE_RESET};
use crate::store::lead::{LeadDone, LeadWrite, OwnerAdmission, ResetBinding, ResetSource};
use crate::sys::now_ms;

/// Honor the requested minute, not an arbitrary later boot or wake from sleep.
const WINDOW_MS: i64 = 60_000;

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Pending,
    Running,
    Confirmed,
}

#[derive(Serialize, Deserialize)]
struct Request {
    binding: ResetBinding,
    target: String,
    fingerprint: String,
    due_ms: i64,
    resume: Option<Continuation>,
    phase: Phase,
}

impl Request {
    fn summary(&self, id: &str, en: bool) -> String {
        let state = match (self.phase, en) {
            (Phase::Pending, true) => "scheduled",
            (Phase::Running, true) => "in progress",
            (Phase::Confirmed, true) => "confirmed",
            (Phase::Pending, false) => "예약",
            (Phase::Running, false) => "실행 중",
            (Phase::Confirmed, false) => "사용 확인",
        };
        self.terms(id, state, en)
    }

    fn terms(&self, id: &str, state: &str, en: bool) -> String {
        let at = timers::when(self.due_ms);
        let mut text = if en {
            format!("{state} {id}: `{}` x1 at {at}; resume: ", self.target)
        } else {
            format!("{state} {id}: `{}` 1장 · {at} · 재개: ", self.target)
        };
        match &self.resume {
            Some(to) => text.push_str(&to.label()),
            None => text.push_str(if en { "none" } else { "없음" }),
        }
        text
    }

    fn receipt(&self, id: &str, en: bool) -> String {
        let mut text = self.summary(id, en);
        text.push_str(if en {
            "\nResets run one at a time, earliest due first. If a previous reset delays the start by 60s or more, this order is skipped."
        } else {
            "\n예약 시각 순으로 한 건씩 처리합니다. 앞선 초기화 때문에 시작이 60초 이상 늦어지면 이 예약은 실행하지 않습니다."
        });
        text
    }

    fn encode(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|e| e.to_string())
    }
}

fn configured(config: &Config, binding: &ResetBinding) -> bool {
    let owner = &binding.owner;
    match binding.relay.as_str() {
        "discord" => config
            .discord
            .owner
            .is_some_and(|id| id.to_string() == *owner),
        "telegram" => config
            .telegram
            .owner
            .is_some_and(|id| id.to_string() == *owner),
        "slack" => config.slack.owner.as_ref() == Some(owner),
        _ => false,
    }
}

async fn binding(store: &Store, relay: &str) -> Result<Option<ResetBinding>, String> {
    let relay = relay.to_owned();
    store
        .read(move |q| q.reset_binding(&relay))
        .await
        .map_err(|e| e.to_string())
}

struct Entry {
    doc: Doc,
    request: Request,
}

impl Entry {
    fn remove(self) -> CoordWrite {
        CoordWrite::Swap {
            kind: USAGE_RESET.into(),
            id: self.doc.id,
            old: self.doc.body,
            doc: None,
        }
    }
}

async fn entries(store: &Store) -> Result<Vec<Entry>, String> {
    let docs = store
        .read(|q| q.coord_all(USAGE_RESET))
        .await
        .map_err(|e| e.to_string())?;
    let mut entries = Vec::with_capacity(docs.len());
    for doc in docs {
        match serde_json::from_str(&doc.body) {
            Ok(request) => entries.push(Entry { doc, request }),
            Err(e) => crate::log::warn(
                "unreadable reset schedule",
                &[("id", &doc.id), ("error", &e)],
            ),
        }
    }
    // coord_all already orders by ID, the final tie-breaker for simultaneous orders.
    entries.sort_by_key(|e| (e.request.due_ms, e.doc.at_ms));
    Ok(entries)
}

async fn cancel(
    store: &Store,
    bound: ResetBinding,
    id: String,
    en: bool,
) -> Result<String, String> {
    let late = if en {
        "No pending reset with that ID. Check /usage-reset schedules."
    } else {
        "취소할 수 있는 예약이 아닙니다. /usage-reset schedules로 확인하세요."
    };
    let unavailable = if en {
        "Cancellation not confirmed."
    } else {
        "예약 취소를 확인하지 못했습니다."
    };
    let doc = store
        .read(move |q| q.coord(USAGE_RESET, &id))
        .await
        .map_err(|_| unavailable)?
        .ok_or(late)?;
    let request: Request = serde_json::from_str(&doc.body).map_err(|_| unavailable)?;
    if request.binding != bound || request.phase != Phase::Pending {
        return Err(late.into());
    }
    let text = request.terms(&doc.id, if en { "cancelled" } else { "예약 취소" }, en);
    if store
        .coord(Entry { doc, request }.remove())
        .await
        .map_err(|_| unavailable)?
        == CoordDone::Moved
    {
        return Err(late.into());
    }
    Ok(text)
}

/// Only a message handed to chat has a route for `answer`. Direct commands
/// and work threads have their own receipts and must not borrow another room.
async fn destination<T: Runtime>(
    store: &Store,
    lead: &Lead<T>,
    lanes: &Lanes<T>,
    to: &str,
    source: &OwnerAdmission,
) -> Result<Continuation, String> {
    let mut destination = Continuation::capture(lead, lanes, to).await?;
    if to == "chat"
        && let Some(tag) = source.identity.strip_prefix("omp.reset:")
        && let Some((relay, room, message)) = owner::cited(tag)
    {
        let (relay, room, message) = (relay.to_owned(), room.to_owned(), message.to_owned());
        let hand = store
            .read(move |r| r.handoff(&relay, &room, &message))
            .await
            .map_err(|e| e.to_string())?;
        if hand.is_some_and(|h| h.target == crate::host::inbox::LEAD && h.answer != "dropped") {
            destination.reply_to = Some(tag.into());
        }
    }
    Ok(destination)
}

/// Direct text commands and cited owner tool calls use the same receipt and reservation.
/// All errors here are sent to the conversation. Never return raw store or OMP output.
pub(crate) async fn manage<T: Runtime>(
    store: &Store,
    config: &Config,
    lead: &Lead<T>,
    lanes: &Lanes<T>,
    relay: &str,
    source: OwnerAdmission,
    action: Scheduled,
) -> Result<String, String> {
    let en = config.hub.language == Language::English;
    let say = |english: &'static str, korean: &'static str| if en { english } else { korean };
    let unavailable = say(
        "Reset schedules unavailable.",
        "초기화권 예약을 확인할 수 없습니다.",
    );
    let bound = binding(store, relay)
        .await
        .map_err(|_| unavailable)?
        .filter(|b| configured(config, b) && source.admitted_ms >= b.created_ms)
        .ok_or(unavailable)?;
    match action {
        Scheduled::List => {
            let rows: Vec<_> = entries(store)
                .await
                .map_err(|_| unavailable)?
                .into_iter()
                .filter(|e| e.request.binding == bound)
                .map(|e| e.request.summary(&e.doc.id, en))
                .collect();
            Ok(if rows.is_empty() {
                say("no scheduled resets", "예약된 초기화권이 없습니다.").into()
            } else {
                rows.join("\n")
            })
        }
        Scheduled::Cancel(id) => {
            let text = cancel(store, bound, id, en).await?;
            lead.reset_changed.notify_one();
            Ok(text)
        }
        Scheduled::Set { target, at, resume } => {
            let due_ms = timers::at_ms(&at, now_ms()).map_err(|why| {
                if en {
                    why
                } else {
                    "시차 포함 예약 시각 또는 대기 시간을 지정하세요. (1초~366일)".into()
                }
            })?;
            let resume = match resume {
                Some(to) => Some(
                    destination(store, lead, lanes, &to, &source)
                        .await
                        .map_err(|_| {
                            say(
                                "Choose the current chat or an existing local work session.",
                                "현재 채팅 또는 진행 중인 로컬 작업을 지정하세요.",
                            )
                        })?,
                ),
                None => None,
            };
            let omp = omp::resolve(&config.omp.path).ok_or(unavailable)?;
            let fingerprint =
                omp::usage::reset_fingerprint(&omp, &target, false, owner::CHILD_WAIT)
                    .await
                    .map_err(|why| {
                        if en {
                            why
                        } else {
                            "계정과 사용할 초기화권을 하나로 확인하지 못해 예약하지 않았습니다."
                                .into()
                        }
                    })?;
            if due_ms <= now_ms() {
                return Err(say(
                    "The time passed before scheduling.",
                    "예약 시각이 지나 등록하지 않았습니다.",
                )
                .into());
            }
            let id = format!("reset-{}", crate::host::random_hex(8));
            let request = Request {
                binding: bound,
                target,
                fingerprint,
                due_ms,
                resume,
                phase: Phase::Pending,
            };
            let text = request.receipt(&id, en);
            let write = LeadWrite::ScheduleReset {
                doc: request.encode().map_err(|_| unavailable)?,
                source: ResetSource::Order {
                    owner: source,
                    target: owner::reset_parts(&request.target).0.to_owned(),
                },
                binding: request.binding,
                id,
            };
            if let LeadDone::Refused(_) = store.lead(write).await.map_err(|_| unavailable)? {
                return Err(say("No new reservation. Check /usage-reset schedules and the original result before any further action.",
                    "새로 예약하지 않았습니다. /usage-reset schedules와 이전 처리 결과를 확인하세요.").into());
            }
            lead.reset_changed.notify_one();
            Ok(text)
        }
    }
}

/// Remaining time to *start* the operation. The provider's response has its own timeout.
fn window(due_ms: i64, now: i64) -> Option<Duration> {
    let elapsed = now.checked_sub(due_ms)?;
    (0..WINDOW_MS)
        .contains(&elapsed)
        .then(|| Duration::from_millis((WINDOW_MS - elapsed).unsigned_abs()))
}

#[derive(Clone, Copy)]
enum Outcome {
    Missed,
    Changed,
    Unavailable,
    Unconfirmed,
    Used,
    Queued,
    NotQueued,
}

impl Outcome {
    fn text(self, language: Language) -> &'static str {
        use Language::{English, Korean};
        match (self, language) {
            (Self::Missed, English) => "missed scheduled minute; no reset attempted",
            (Self::Changed, English) => "owner, account or work changed; no reset attempted",
            (Self::Unavailable, English) => "no verified usable reset; no reset attempted",
            (Self::Unconfirmed, English) => {
                "reset unconfirmed; no retry or resume. Check /usage-reset before taking any action"
            }
            (Self::Used, English) => "OMP confirmed 1 reset",
            (Self::Queued, English) => "OMP confirmed 1 reset; continuation queued",
            (Self::NotQueued, English) => "OMP confirmed 1 reset; continuation not confirmed",
            (Self::Missed, Korean) => "예약 시각이 지나 초기화권을 사용하지 않았습니다.",
            (Self::Changed, Korean) => {
                "소유자, 계정 또는 작업이 바뀌어 초기화권을 사용하지 않았습니다."
            }
            (Self::Unavailable, Korean) => {
                "사용 가능한 초기화권을 확인할 수 없어 사용하지 않았습니다."
            }
            (Self::Unconfirmed, Korean) => {
                "사용 여부가 불확실해 재시도하거나 작업을 재개하지 않았습니다. /usage-reset으로 확인하세요."
            }
            (Self::Used, Korean) => "OMP가 초기화권 1장 사용을 확인했습니다.",
            (Self::Queued, Korean) => {
                "OMP가 초기화권 1장 사용을 확인했고 작업 재개를 요청했습니다."
            }
            (Self::NotQueued, Korean) => {
                "OMP가 초기화권 1장 사용을 확인했지만 작업 재개 요청은 확인되지 않았습니다."
            }
        }
    }
}

impl Entry {
    /// The pending document stays cancellable through every read-only check. The last
    /// transaction rechecks the binding and consumes that exact pending document.
    async fn redeem(&mut self, hub: &Hub) -> Result<Option<Outcome>, String> {
        let r = &mut self.request;
        let Some(wait) = window(r.due_ms, now_ms()) else {
            return Ok(Some(Outcome::Missed));
        };
        let Ok(_guard) = tokio::time::timeout(wait, hub.lead.reset_in_progress.lock()).await else {
            return Ok(Some(Outcome::Missed));
        };
        let config = hub.config();
        let Some(omp) = omp::resolve(&config.omp.path) else {
            return Ok(Some(Outcome::Unavailable));
        };
        let Some(wait) = window(r.due_ms, now_ms()) else {
            return Ok(Some(Outcome::Missed));
        };
        let Ok(current) = omp::usage::reset_fingerprint(&omp, &r.target, true, wait).await else {
            return Ok(Some(Outcome::Unavailable));
        };
        if let Some(to) = &r.resume
            && !to.current(&hub.lead, &hub.lanes).await?
        {
            return Ok(Some(Outcome::Changed));
        }
        let latest = hub.config();
        if current != r.fingerprint
            || !configured(&latest, &r.binding)
            || config.omp.path != latest.omp.path
        {
            return Ok(Some(Outcome::Changed));
        }
        r.phase = Phase::Running;
        let running = r.encode()?;
        let claim = LeadWrite::ScheduleReset {
            binding: r.binding.clone(),
            id: self.doc.id.clone(),
            source: ResetSource::Pending(self.doc.body.clone()),
            doc: running.clone(),
        };
        if hub.store.lead(claim).await.map_err(|e| e.to_string())? != LeadDone::Done {
            return Ok(Some(Outcome::Changed));
        }
        self.doc.body = running;
        if window(r.due_ms, now_ms()).is_none() || *hub.shutdown.borrow() {
            return Ok(Some(Outcome::Missed));
        }
        if owner::use_reserved_reset(&omp, r.target.clone())
            .await
            .is_err()
        {
            return Ok(Some(Outcome::Unconfirmed));
        }
        r.phase = Phase::Confirmed;
        let confirmed = r.encode()?;
        let write = CoordWrite::Swap {
            kind: USAGE_RESET.into(),
            id: self.doc.id.clone(),
            old: std::mem::take(&mut self.doc.body),
            doc: Some(confirmed.clone()),
        };
        if hub.store.coord(write).await.map_err(|e| e.to_string())? == CoordDone::Moved {
            return Err("reset confirmation lost its claim".into());
        }
        self.doc.body = confirmed;
        Ok(None)
    }

    async fn finish(self, hub: &Hub, outcome: Outcome) -> Result<(), String> {
        let severity = match outcome {
            Outcome::Used | Outcome::Queued => Severity::Info,
            _ => Severity::Warning,
        };
        let config = hub.config();
        let mut emit = Emit::new(EventKind::OwnerOp, severity, false, "hub")
            .with("op", "omp.reset")
            .with("message", &self.doc.id)
            .with("result", outcome.text(config.hub.language));
        if configured(&config, &self.request.binding) {
            emit = emit.for_owner();
        }
        hub.jobs
            .hub_event_with(emit, self.remove())
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn fire(mut self, hub: &Hub) -> Result<(), String> {
        match self.request.phase {
            Phase::Running => return self.finish(hub, Outcome::Unconfirmed).await,
            Phase::Pending => {
                if let Some(outcome) = self.redeem(hub).await? {
                    return self.finish(hub, outcome).await;
                }
            }
            Phase::Confirmed => {}
        }
        let r = &self.request;
        let outcome = if let Some(to) = &r.resume {
            // Shutdown and transient store/startup failures leave the confirmed order
            // for the supervisor. Neither can authorize another OMP invocation.
            if *hub.shutdown.borrow() {
                return Ok(());
            }
            if configured(&hub.config(), &r.binding)
                && binding(&hub.store, &r.binding.relay).await?.as_ref() == Some(&r.binding)
                && (to.reply_to.is_none()
                    || timers::keep_message(&hub.store, to.reply_to.as_deref()).await?)
                && to.dispatch(&hub.lead, &hub.lanes, &self.doc.id).await?
            {
                Outcome::Queued
            } else {
                Outcome::NotQueued
            }
        } else {
            Outcome::Used
        };
        self.finish(hub, outcome).await
    }
}

/// No database polling. Recheck the wall clock after sleep and wake on changes even
/// if a different, later schedule was first when we went to sleep.
async fn wait_for(next: Option<&Entry>) {
    let Some(entry) = next else {
        return std::future::pending().await;
    };
    if entry.request.phase == Phase::Pending {
        while let Ok(ms) = u64::try_from(entry.request.due_ms.saturating_sub(now_ms())) {
            if ms == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(ms.min(60_000))).await;
        }
    }
}

pub(super) async fn run(hub: Arc<Hub>) -> Result<(), String> {
    let mut stop = hub.shutdown.clone();
    while !*stop.borrow() {
        let next = entries(&hub.store).await?.into_iter().next();
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            () = hub.lead.reset_changed.notified() => continue,
            () = wait_for(next.as_ref()) => {}
        }
        if let Some(entry) = next {
            entry.fire(&hub).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn korea_dawn_order_cannot_start_early_or_after_a_late_boot() {
        let now = "2026-12-26T21:00:00+09:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        let due = timers::at_ms("2026-12-27T05:00:00+09:00", now).unwrap();
        assert_eq!(due, now + 8 * 3_600_000);
        assert_eq!(window(due, due - 1), None);
        assert_eq!(window(due, due), Some(Duration::from_secs(60)));
        assert_eq!(window(due, due + 59_999), Some(Duration::from_millis(1)));
        assert_eq!(window(due, due + 60_000), None);
    }
}
