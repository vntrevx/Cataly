//! What reaches the lead without the owner writing (DESIGN 6.1 routing, 12.2 C3): events of the
//! kinds the lead acts on, delivered through its inbox (urgent wakes, quiet waits).

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;

use tokio::sync::watch;
use tokio::time::Instant;

use super::Hub;
use crate::host::inbox::{HUB_SENDER, Message, WATCH_SENDER};
use crate::jobs::event::{EventKind, field, submitted_proof};
use crate::log;
use crate::store::EventRecord;
use crate::store::lead::LeadWrite;

/// Candidate kinds for the lead (WS req. 3, A24, OJ req. 7, 52). A held room is told to the lead once
/// (DESIGN 9.3, COORD-13), besides the reply the relay posts in the room; intake stops are the
/// owner's to fix and stay with him. Configured dialog cancellations likewise go only to the
/// owner: even an older urgent notice must not prompt the lead to try again.
const TO_LEAD: [EventKind; 26] = [
    EventKind::LaneAlert,
    EventKind::ModelFallback,
    EventKind::ModelRestored,
    EventKind::ModelUnexpected,
    EventKind::Digest,
    EventKind::HubResumed,
    EventKind::StreamLine,
    EventKind::StreamEnded,
    EventKind::TimerFired,
    EventKind::DecisionReplied,
    EventKind::PhoneEnded,
    EventKind::PhoneIntake,
    EventKind::PromiseDue,
    EventKind::PrBaseline,
    EventKind::PrFeedback,
    EventKind::PrCheckFailed,
    EventKind::PrMerged,
    EventKind::PrClosed,
    EventKind::PrReadyForReview,
    EventKind::RelayHeld,
    EventKind::WorkSubmitted,
    EventKind::WorkMessage,
    EventKind::WorkEnded,
    EventKind::WorkerOffline,
    EventKind::WorkerOnline,
    EventKind::LaneQueued,
];
/// A longer body is read separately from the store (WS req. 5, OJ req. 52).
const BODY_INLINE: usize = 64 * 1024;
/// How long the router waits before offering an event the lead's inbox did not take once more.
const DELIVER_RETRIES: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    RETRY_INTERVAL,
];
const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(4);

/// This detail is for the responsible session, not the job's public destinations.
fn initial_ci(e: &EventRecord) -> Option<String> {
    if e.kind == EventKind::PrBaseline.name() {
        field(e.fields.as_deref(), "ci_summary")
    } else {
        None
    }
}

/// A baseline stays quiet unless a linked run needs its initial CI snapshot.
fn routed(e: &EventRecord, cataly_threads: bool) -> bool {
    if e.kind == EventKind::PrBaseline.name() {
        return initial_ci(e).is_some();
    }
    if e.kind == EventKind::PrReadyForReview.name() {
        // The follower only requests a wake when it has no direct destination.
        return e.urgent;
    }
    e.kind != EventKind::LaneAlert.name()
        || cataly_threads
        || field(e.fields.as_deref(), "to").as_deref() == Some("lead")
}

/// Whether an event wakes the lead. A held room does not: the owner was told in the room, only he
/// can release it, and a session that just left a hand-off unconfirmed should get no further prompt
/// on its own account; the notice goes out with the lead's next wake.
fn wakes_lead(e: &EventRecord) -> bool {
    (e.urgent && e.kind != EventKind::RelayHeld.name()) || e.kind == EventKind::PrBaseline.name()
}

/// Only command watches and actionable PR changes can belong to a work session.
/// A lane mentioned in another event (a submission, for example) is not its recipient.
#[derive(Default, serde::Deserialize)]
struct JobRoute<'a> {
    watch: Option<&'a str>,
    lane: Option<&'a str>,
    run_id: Option<&'a str>,
}

fn job_route(e: &EventRecord) -> JobRoute<'_> {
    if [
        EventKind::StreamLine,
        EventKind::StreamEnded,
        EventKind::PrBaseline,
        EventKind::PrFeedback,
        EventKind::PrCheckFailed,
    ]
    .iter()
    .any(|k| k.name() == e.kind)
        && let Some(fields) = e.fields.as_deref()
    {
        return serde_json::from_str(fields).unwrap_or_default();
    }
    JobRoute::default()
}

// Quiet progress has a full report log. Keep its latest pending update, not a
// backlog. A turn's unposted final words carry a body and must reach the lead.
fn progress(e: &EventRecord) -> bool {
    e.kind == EventKind::WorkMessage.name() && !e.urgent && e.body.is_none()
}

fn once_only(e: &EventRecord) -> bool {
    !progress(e) && e.kind != EventKind::Digest.name()
}

async fn deliver(
    hub: &Hub,
    e: &EventRecord,
    job: &JobRoute<'_>,
    text: String,
) -> Result<(), String> {
    let sender = if progress(e) || job.watch.is_some() {
        WATCH_SENDER
    } else {
        HUB_SENDER
    };
    let identity = if once_only(e) {
        format!("event:{}", e.id)
    } else {
        format!(
            "{}{}:{}",
            crate::store::host::LATEST_PREFIX,
            e.kind,
            e.subject
        )
    };
    let mut message = Message {
        sender: sender.into(),
        text,
        urgent: wakes_lead(e),
        owner: false,
        identity: Some(identity),
        request_id: None,
    };
    if let (Some(key), Some(run)) = (job.lane, job.run_id) {
        let failure_ticket = if e.kind == EventKind::PrCheckFailed.name() {
            field(e.fields.as_deref(), "failure_ticket")
        } else {
            None
        };
        if hub
            .lanes
            .job_notice(key, run, &mut message, failure_ticket.as_deref())
            .await?
        {
            return Ok(());
        }
        // A linked watch can fall back to chat. The key alone may now name another run.
        let _ = write!(message.text, "\nLinked work: {key}, run_id: {run}");
    }
    hub.lead.deliver(message).await.map(drop)
}

/// Establish the first cursor before session recovery can emit events. Existing installations
/// retain their cursor and return true; a new installation skips events that predate this startup.
pub(super) async fn prepare(store: &crate::store::Store) -> Result<bool, String> {
    let (cursor, last) = store
        .read(|r| Ok((r.meta("lead_cursor")?, r.last_event_id()?)))
        .await
        .map_err(|e| e.to_string())?;
    if cursor.is_none() {
        store
            .lead(LeadWrite::Meta {
                key: "lead_cursor".into(),
                value: last.to_string(),
            })
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(cursor.is_some())
}

async fn cursor(hub: &Hub) -> Result<i64, String> {
    let stored = hub
        .store
        .read(|r| r.meta("lead_cursor"))
        .await
        .map_err(|e| e.to_string())?;
    match stored.and_then(|v| v.parse().ok()) {
        Some(at) => Ok(at),
        // First run: history stays where it is.
        None => hub
            .store
            .read(crate::store::Reads::last_event_id)
            .await
            .map_err(|e| e.to_string()),
    }
}

/// The file list stays in report evidence; only the private lead notice renders it.
struct ReportFiles {
    number: i64,
    paths: Vec<String>,
    origin: Option<(String, String)>,
}

async fn report_files(
    store: &crate::store::Store,
    e: &EventRecord,
) -> Result<Option<ReportFiles>, String> {
    if e.job != "hub"
        || e.kind != EventKind::WorkMessage.name()
        || field(e.fields.as_deref(), "thread").as_deref() != Some("cataly")
    {
        return Ok(None);
    }
    let Some(number) =
        field(e.fields.as_deref(), "report_number").and_then(|n| n.parse::<i64>().ok())
    else {
        return Ok(None);
    };
    let key = e.subject.clone();
    store
        .read(move |r| {
            let mut files = ReportFiles {
                number,
                paths: vec![],
                origin: None,
            };
            if let Some((run, evidence)) =
                r.report_in_state(&key, number, crate::lanes::oversight::HELD_FOR_CATALY)?
            {
                files.paths = crate::lanes::attach::of_evidence(&evidence);
                // A reopened lane can have a different owner request. Never suggest that request
                // for a previous run, or infer a citation from the report's own words.
                if let Some(row) = r.lane(&key)?
                    && let Ok(rec) =
                        serde_json::from_str::<crate::lanes::record::Record>(&row.record)
                    && rec.run_id == run
                    && let Some(thread) = rec
                        .thread
                        .as_deref()
                        .and_then(|t| t.strip_prefix("discord:"))
                    && let Some(origin) = rec.origin.as_deref()
                    && let Some(("discord", room, message)) = super::owner::cited(origin)
                    && r.owner_word("discord", room, message, crate::host::inbox::LEAD)?
                        .is_some_and(|(text, _)| !text.trim().is_empty())
                {
                    files.origin = Some((origin.to_string(), thread.to_string()));
                }
            }
            Ok(Some(files))
        })
        .await
        .map_err(|e| e.to_string())
}

fn event_heading(e: &EventRecord, has_proof: bool) -> String {
    let mut text = if e.kind == EventKind::HubResumed.name() {
        format!("[event] {}", e.text)
    } else if has_proof {
        format!("[event {}] work session {} submitted", e.kind, e.subject)
    } else {
        format!("[event {}] {}", e.kind, e.text)
    };
    // A delayed notice belongs to the run that emitted it, not whoever now owns the key.
    // Older events have no run tag; never infer one from the live session.
    if (e.kind == EventKind::WorkSubmitted.name()
        || e.kind == EventKind::WorkMessage.name()
        || e.kind == EventKind::WorkEnded.name())
        && let Some(run) = field(e.fields.as_deref(), "run_id")
    {
        let _ = write!(text, "\nWork run_id: {run}");
    }
    text
}

/// The text the lead receives for one event, including the proof rather than just its preview, and
/// the body of a restart notice (the open 0.2.10 requests it hands over once).
fn text_of(e: &EventRecord, executable: &std::path::Path, files: Option<&ReportFiles>) -> String {
    let proof = submitted_proof(e);
    let mut text = event_heading(e, proof.is_some());
    if e.kind == EventKind::HubResumed.name() && e.urgent {
        text.push_str(
            "\nCheck the current status of existing work using read-only evidence. Do not \
             restart, replay, start or unpause any work on account of this notice.",
        );
    }
    if e.kind == EventKind::WorkMessage.name()
        && let Some(needs) = field(e.fields.as_deref(), "needs")
    {
        let needs = if needs == "lead" {
            "Cataly".into()
        } else {
            needs
        };
        let _ = write!(text, "\nNeeds: {needs}");
    }
    if e.kind == EventKind::WorkMessage.name()
        && field(e.fields.as_deref(), "thread").as_deref() == Some("cataly")
    {
        let what = if field(e.fields.as_deref(), "turn").as_deref() == Some("ended") {
            "Its last words of a turn that made no report"
        } else {
            "This report"
        };
        let _ = write!(
            text,
            "\n{what}, not posted: its thread is yours (`work_threads = \"cataly\"`); post there \
             what the owner should read."
        );
    } else if e.kind == EventKind::WorkMessage.name()
        && field(e.fields.as_deref(), "turn").as_deref() == Some("ended")
    {
        text.push_str(
            "\nIts last words of a turn that made no report, not posted: the work session has no \
             thread.",
        );
    }
    if let Some(files) = files {
        if files.paths.is_empty() {
            text.push_str("\nThe report attachments are no longer available.");
        } else {
            let paths: Vec<_> = files
                .paths
                .iter()
                .map(|p| crate::sys::secrets::mask(p))
                .collect();
            let refs: Vec<_> = (0..paths.len())
                .map(|i| crate::lanes::attach::report_file(&e.subject, files.number, i))
                .collect();
            let _ = write!(
                text,
                "\nReport attachments (local paths): {}\nTo attach with op answer: {}\nShare only the files needed, citing the owner's own message for this work; the report is not an owner message.",
                serde_json::json!(paths),
                serde_json::json!(refs)
            );
            if let Some((origin, thread)) = &files.origin {
                let _ = write!(
                    text,
                    "\nOwner request for this work: {origin}. Work thread room: {thread}."
                );
            }
        }
    }
    // A timer's answer goes on its own line from the event's fields, so the event line's length
    // never cuts the ID the answer must carry.
    if e.kind == EventKind::TimerFired.name()
        && let Some(on) = field(e.fields.as_deref(), "answers").filter(|m| !m.is_empty())
        && let Some(id) = field(e.fields.as_deref(), "id").filter(|id| !id.is_empty())
    {
        let _ = write!(text, "\nAnswer the owner with op answer on {on}, id {id}");
    }
    if e.kind == EventKind::PromiseDue.name() {
        promise_reply(&mut text, e.fields.as_deref());
    }
    let detail = proof.or_else(|| initial_ci(e));
    let body = detail.as_deref().or(e.body.as_deref());
    if let Some(body) = body.filter(|b| !b.trim().is_empty()) {
        if body.len() <= BODY_INLINE && e.kind != EventKind::StreamLine.name() {
            text.push('\n');
            text.push_str(body);
        } else {
            let executable = executable.display().to_string().replace('\'', "'\\''");
            let _ = write!(
                text,
                "\n(body of {} bytes: run `'{executable}' events --body {}`)",
                body.len(),
                e.id
            );
        }
    } else if let Some(path) = &e.body_path {
        let _ = write!(text, "\n(body in {path})");
    }
    text
}

fn promise_reply(text: &mut String, fields: Option<&str>) {
    let (Some(on), Some(room)) = (field(fields, "answers"), field(fields, "room")) else {
        return;
    };
    // Slack routes answers to the request's thread itself and rejects room overrides.
    let target = if on.starts_with("slack:") {
        format!("{on} (omit room; Slack routes it to {room})")
    } else {
        format!("{on}, room {room}")
    };
    let id = field(fields, "id").map_or_else(String::new, |id| format!(", id {id}"));
    let _ = write!(
        text,
        "\nPost the follow-up (or explain what changed) with op answer on {target}{id}. If the owner no longer needs it, use promise.end on {on}."
    );
}

async fn offer(
    hub: &Hub,
    e: &EventRecord,
    job: &JobRoute<'_>,
    executable: &std::path::Path,
    attempt: usize,
) -> Result<(), String> {
    let text = match report_files(&hub.store, e).await {
        Ok(files) => text_of(e, executable, files.as_ref()),
        Err(why) if attempt < DELIVER_RETRIES.len() => return Err(why),
        Err(why) => {
            if attempt == DELIVER_RETRIES.len() {
                log::warn(
                    "report files not read",
                    &[("event", &e.id), ("error", &why)],
                );
            }
            format!(
                "{}\nThe report attachments could not be read; nothing was posted.",
                text_of(e, executable, None)
            )
        }
    };
    Box::pin(deliver(hub, e, job, text)).await
}

// A refusal schedules an ID instead of blocking the page. Only stable IDs
// survive a restart. A newer digest or quiet report cancels its older retry.
#[derive(Default)]
struct Retries {
    due: BTreeMap<(Instant, i64), usize>,
    latest: HashMap<(String, String), (Instant, i64)>,
}

impl Retries {
    fn next(&self) -> Option<Instant> {
        self.due.first_key_value().map(|(&(when, _), _)| when)
    }

    async fn send(
        &mut self,
        hub: &Hub,
        e: &EventRecord,
        job: &JobRoute<'_>,
        executable: &std::path::Path,
        attempt: usize,
    ) -> bool {
        let once = once_only(e);
        let latest = || (e.kind.clone(), e.subject.clone());
        if !once
            && !self.latest.is_empty()
            && let Some(old) = self.latest.remove(&latest())
        {
            self.due.remove(&old);
        }
        let Err(why) = offer(hub, e, job, executable, attempt).await else {
            return true;
        };
        let delay = DELIVER_RETRIES
            .get(attempt)
            .copied()
            .or(once.then_some(RETRY_INTERVAL));
        if attempt == 0 || attempt == DELIVER_RETRIES.len() {
            log::warn(
                "event not handed to a session",
                &[
                    ("event", &e.id),
                    ("error", &why),
                    ("again", &delay.is_some()),
                ],
            );
        }
        if let Some(delay) = delay {
            let key = (Instant::now() + delay, e.id);
            self.due.insert(key, attempt.saturating_add(1));
            if !once {
                self.latest.insert(latest(), key);
            }
        }
        false
    }

    async fn retry_one(&mut self, hub: &Hub, executable: &std::path::Path) -> Result<(), String> {
        let Some((&(when, id), &attempt)) = self.due.first_key_value() else {
            return Ok(());
        };
        if when > Instant::now() {
            return Ok(());
        }
        self.due.pop_first();
        let event = hub
            .store
            .read(move |r| r.event(id))
            .await
            .map_err(|e| e.to_string())?;
        if let Some(e) = event {
            let job = job_route(&e);
            if !self.send(hub, &e, &job, executable, attempt).await || job.lane.is_none() {
                return Ok(());
            }
            // Admission retires the key atomically. A retired watch can finish
            // without admission, as can an event pruned during a rollback.
        } else {
            self.latest.retain(|_, key| key.1 != id);
        }
        hub.store
            .lead(LeadWrite::RetireRetry(id))
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Hand each change to one session. The cursor also passes the unchanged observations.
pub(crate) async fn route(hub: Arc<Hub>, mut stop: watch::Receiver<bool>) -> Result<(), String> {
    let mut live = hub.jobs.stream().subscribe();
    let mut at = cursor(&hub).await?;
    let candidates = TO_LEAD.map(EventKind::name);
    let kinds = Arc::new(serde_json::to_string(&candidates).map_err(|e| e.to_string())?);
    let executable = std::env::current_exe().map_err(|e| format!("this binary's path: {e}"))?;
    let mut retries = Retries::default();
    for id in hub
        .store
        .read(crate::store::Reads::refused_events)
        .await
        .map_err(|e| e.to_string())?
    {
        retries
            .due
            .insert((Instant::now() + RETRY_INTERVAL, id), DELIVER_RETRIES.len());
    }
    while !*stop.borrow() {
        retries.retry_one(&hub, &executable).await?;
        let selected = Arc::clone(&kinds);
        let page = hub
            .store
            .read(move |r| r.route_batch(at, &selected))
            .await
            .map_err(|e| e.to_string())?;
        let config = hub.config();
        let some_threads = config.lead_takes_some_lane_threads();
        let mut refused = Vec::new();
        let mut through = page.through;
        for e in &page.events {
            // An alert's subject is its work session: Cataly's thread or not, by its category.
            let to_lead = routed(e, false)
                || (some_threads
                    && e.kind == EventKind::LaneAlert.name()
                    && hub.lanes.cataly_takes_lane(&e.subject).await?);
            // Reports already live in the ledger. Keep final words, including spilled bodies.
            if !to_lead || (!config.lanes.lead_progress && progress(e) && e.body_path.is_none()) {
                continue;
            }
            if (e.kind == EventKind::WorkerOffline.name()
                || e.kind == EventKind::WorkerOnline.name())
                && config
                    .workers
                    .get(&e.subject)
                    .is_some_and(|w| !w.idle_alerts)
                && hub.lanes.worker_idle(&e.subject).await
            {
                continue;
            }
            let job = job_route(e);
            if job.watch == Some("repeat") {
                continue;
            }
            if e.kind == EventKind::WorkEnded.name()
                && let Some(run) = field(e.fields.as_deref(), "run_id")
            {
                hub.streams.stop_for_work(&e.subject, &run).await?;
            }
            if !retries.send(&hub, e, &job, &executable, 0).await && once_only(e) {
                refused.push(e.id);
            }
            // Commit the prefix before a due retry can retire its marker.
            if retries.next().is_some_and(|due| due <= Instant::now()) {
                through = Some(e.id);
                break;
            }
        }
        if let Some(last) = through {
            at = last;
            let write = LeadWrite::RoutePage {
                through: at,
                refused,
            };
            hub.store.lead(write).await.map_err(|e| e.to_string())?;
            continue;
        }
        let next = retries.next();
        tokio::select! {
            () = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {}
            got = live.changed() => if got.is_err() { return Ok(()); },
            _ = stop.changed() => return Ok(()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{event, open_temp};

    fn notice_list(notice: &str, label: &str) -> Vec<String> {
        let json = notice.lines().find_map(|line| line.strip_prefix(label));
        serde_json::from_str(json.unwrap()).unwrap()
    }

    /// Read the exact attachment selection from the notice, not a path reconstructed by the
    /// test. Give the child its own home so no parallel test sees a changed environment.
    #[tokio::test]
    async fn held_report_file_can_be_selected_from_a_home_directory() {
        use crate::lanes::attach;
        const HELD: &str = crate::lanes::oversight::HELD_FOR_CATALY;
        const NAME: &str =
            "hub::to_lead::tests::held_report_file_can_be_selected_from_a_home_directory";
        const HOME_FIXTURE: &str = "CATALY_TEST_REPORT_FILES_HOME";
        let Some(home) = std::env::var_os(HOME_FIXTURE) else {
            let home = crate::sys::fs::tests::scratch("report-file-home");
            let home = home.canonicalize().unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env("HOME", &home)
                .env("USERPROFILE", &home)
                .env(HOME_FIXTURE, &home)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&child.stderr)
            );
            return;
        };
        let root = std::path::PathBuf::from(home).join("work");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("review notes.txt");
        std::fs::write(&path, b"real attachment bytes").unwrap();
        let roots = std::slice::from_ref(&root);
        let (store, _writer, dir) = open_temp("held-report");
        let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
        for (key, number, state, paths) in [
            ("a-1", 1, HELD, vec![root.join("old.txt")]),
            (
                "a-1",
                2,
                HELD,
                vec![root.join("not selected.txt"), path.clone()],
            ),
            ("b-1", 2, HELD, vec![root.join("other lane.txt")]),
            ("a-1", 3, "not posted", vec![path.clone()]),
        ] {
            db.execute("INSERT INTO reports (key, number, run_id, at_ms, kind, text, evidence, new_items, relay)
                VALUES (?1, ?2, 'run', 1, 'progress', 'report', ?3, 0, ?4)",
                rusqlite::params![key, number, serde_json::json!({"attach": paths}).to_string(), state]).unwrap();
        }
        let mut e = record(
            EventKind::WorkMessage,
            Some(r#"{"thread":"cataly","report_number":"2"}"#),
        );
        e.job = "hub".into();
        e.body = Some("worker report".into());
        let files = report_files(&store, &e).await.unwrap();
        let notice = text_of(&e, std::path::Path::new("cataly"), files.as_ref());
        let listed = notice_list(&notice, "Report attachments (local paths): ");
        let sep = std::path::MAIN_SEPARATOR;
        assert!(
            listed.contains(&format!("~{sep}work{sep}review notes.txt")),
            "{notice}"
        );
        assert!(!notice.contains("old.txt") && !notice.contains("other lane.txt"));
        assert!(!notice.contains("Owner request for this work:"));
        let refs = notice_list(&notice, "To attach with op answer: ");
        let selected = &refs[1..];
        let paths = attach::check_answer(&store, selected, None, roots)
            .await
            .unwrap();
        let (files, note) = attach::load(&paths, crate::config::Language::English);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].bytes, b"real attachment bytes");
        assert_eq!(files[0].name, "review_notes.txt");
        assert_eq!(note, "");
        assert!(
            attach::check_answer(&store, selected, None, &[])
                .await
                .is_err()
        );
        assert!(
            attach::check_answer(&store, &[attach::report_file("a-1", 3, 0)], None, roots)
                .await
                .is_err()
        );
        std::fs::write(&path, format!("ghp_{}", "a".repeat(36))).unwrap();
        assert!(
            attach::check_answer(&store, selected, None, roots)
                .await
                .unwrap_err()
                .contains("secret-shaped")
        );
        // A folder on the reported path replaced by a link, even into an allowed folder.
        #[cfg(unix)]
        assert_attachment_symlink_refused(&store, selected, &root).await;
        e.fields = Some(r#"{"thread":"cataly","turn":"ended"}"#.into());
        assert!(report_files(&store, &e).await.unwrap().is_none());
    }

    #[cfg(unix)]
    async fn assert_attachment_symlink_refused(
        store: &crate::store::Store,
        selected: &[String],
        root: &std::path::Path,
    ) {
        let elsewhere = root.with_file_name("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("review notes.txt"), b"other bytes").unwrap();
        std::fs::rename(root, root.with_file_name("work-before")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root).unwrap();
        let both = [root.to_path_buf(), elsewhere];
        let err = crate::lanes::attach::check_answer(store, selected, None, &both)
            .await
            .unwrap_err();
        assert!(err.contains("no longer at the path"), "{err}");
    }

    #[tokio::test]
    async fn oversized_submission_proof_points_to_the_stored_event() {
        let (store, _writer, _dir) = open_temp("lead-event-proof");
        let mut submission = event("hub", EventKind::WorkSubmitted.name(), &[]);
        let proof = "submission evidence\n".repeat(4096);
        submission.fields = Some(serde_json::json!({ "proof": proof }).to_string());
        let records = store.append_events(vec![submission]).await.unwrap();
        let record = &records[0];

        let message = text_of(
            record,
            std::path::Path::new("/tmp/Cataly's bin/cataly"),
            None,
        );

        assert!(message.contains(&format!(
            "`'/tmp/Cataly'\\''s bin/cataly' events --body {}`",
            record.id
        )));
        assert!(!message.contains("submission evidence"));
    }

    fn record(kind: EventKind, fields: Option<&str>) -> EventRecord {
        EventRecord {
            id: 1,
            at_ms: 1,
            job: "lanes".into(),
            subject: "a-1".into(),
            kind: kind.name().into(),
            severity: "warning".into(),
            text: "a-1: words".into(),
            body: None,
            body_path: None,
            urgent: false,
            dry: false,
            fields: fields.map(str::to_string),
        }
    }

    #[test]
    fn a_ready_notice_only_wakes_the_lead_without_direct_delivery() {
        let mut e = record(
            EventKind::PrReadyForReview,
            Some(r#"{"lane":"a","run_id":"b"}"#),
        );
        assert!(!routed(&e, true));
        e.urgent = true;
        assert!(routed(&e, false));
        assert!(job_route(&e).lane.is_none());
    }

    #[test]
    fn only_once_only_notices_can_outlive_a_refused_page() {
        for (kind, urgent, body, retry) in [
            (EventKind::TimerFired, true, None, true),
            (EventKind::PromiseDue, true, None, true),
            (EventKind::WorkEnded, false, None, true),
            (EventKind::WorkMessage, true, None, true),
            (EventKind::WorkMessage, false, Some("final"), true),
            (EventKind::WorkMessage, false, None, false),
            (EventKind::Digest, false, None, false),
        ] {
            let mut e = record(kind, None);
            e.urgent = urgent;
            e.body = body.map(str::to_owned);
            assert_eq!(once_only(&e), retry, "{e:?}");
        }
    }

    #[test]
    fn a_long_command_line_stays_available_without_filling_the_prompt() {
        let mut e = record(EventKind::StreamLine, Some(r#"{"watch":"change"}"#));
        e.body = Some(format!("{}full log tail", "x".repeat(400)));
        let text = text_of(&e, std::path::Path::new("cataly"), None);
        assert!(text.contains("a-1: words") && text.contains("events --body 1"));
        assert!(!text.contains("full log tail"));
    }

    /// A timer's answer line comes whole from the event's fields, however long the event line;
    /// a timer with no message to answer gets none.
    #[test]
    fn a_timer_names_its_answer_on_a_line_of_its_own() {
        let id = format!("{}-1700000000000#12", "n".repeat(64));
        let fired = record(
            EventKind::TimerFired,
            Some(&serde_json::json!({ "answers": "discord:1/2", "id": id }).to_string()),
        );
        let text = text_of(&fired, std::path::Path::new("cataly"), None);
        assert!(
            text.ends_with(&format!(
                "\nAnswer the owner with op answer on discord:1/2, id {id}"
            )),
            "{text}"
        );
        let plain = record(EventKind::TimerFired, Some(r#"{"answers":"","id":""}"#));
        assert!(!text_of(&plain, std::path::Path::new("cataly"), None).contains("Answer"));
    }

    #[test]
    fn a_promise_names_an_answer_route_its_relay_accepts() {
        for (on, room, target) in [
            (
                "slack:C1/100.001",
                "C1:100.001",
                "slack:C1/100.001 (omit room; Slack routes it to C1:100.001)",
            ),
            ("discord:1/2", "3", "discord:1/2, room 3"),
        ] {
            let id = "promise:1000:42:every:2000";
            let fields = serde_json::json!({ "answers": on, "room": room, "id": id }).to_string();
            let due = record(EventKind::PromiseDue, Some(&fields));
            let text = text_of(&due, std::path::Path::new("cataly"), None);
            assert!(
                text.contains(&format!("op answer on {target}, id {id}.")),
                "{text}"
            );
            let legacy_fields = serde_json::json!({ "answers": on, "room": room }).to_string();
            let legacy = record(EventKind::PromiseDue, Some(&legacy_fields));
            let text = text_of(&legacy, std::path::Path::new("cataly"), None);
            assert!(text.contains(&format!("op answer on {target}.")), "{text}");
        }
    }

    /// A turn's last words reach the lead marked as not posted, and why: its thread is the lead's,
    /// or the work session has none.
    #[test]
    fn unposted_last_words_say_why_they_were_not_posted() {
        let yours = record(
            EventKind::WorkMessage,
            Some(r#"{"thread":"cataly","turn":"ended"}"#),
        );
        let text = text_of(&yours, std::path::Path::new("cataly"), None);
        assert!(text.contains("its thread is yours"), "{text}");
        assert!(!text.contains("has no thread"), "{text}");
        let threadless = record(EventKind::WorkMessage, Some(r#"{"turn":"ended"}"#));
        let text = text_of(&threadless, std::path::Path::new("cataly"), None);
        assert!(text.contains("the work session has no thread"), "{text}");
        assert!(!text.contains("its thread is yours"), "{text}");
        let report = record(EventKind::WorkMessage, None);
        assert!(!text_of(&report, std::path::Path::new("cataly"), None).contains("not posted"));
    }

    #[tokio::test]
    async fn spend_offer_notifies_the_owner_without_feeding_the_lead_inbox() {
        let config = crate::config::parse(
            "[discord]\nowner = \"100000000000000001\"\nchannels = [\"100000000000000010\"]\n",
        )
        .unwrap();
        let emit = crate::host::lead::spend_offer(crate::host::Role::Lead, "lead");
        let notice = crate::jobs::event::hub_post(emit, &config, 5);
        assert_eq!(notice.destinations, [crate::config::HOME_DESTINATION]);
        assert!(!notice.urgent);
        assert_eq!(notice.kind, "session.spend_offer");
        let mut old = event("hub", EventKind::SpendOffer.name(), &[]);
        old.urgent = true;
        let (store, _writer, _dir) = open_temp("route-spend-offer");
        let stored = store.append_events(vec![old, notice]).await.unwrap();
        let page = store
            .read(|r| {
                let kinds = serde_json::to_string(&TO_LEAD.map(EventKind::name)).unwrap();
                r.route_batch(0, &kinds)
            })
            .await
            .unwrap();
        assert_eq!(page.events, Vec::<crate::store::EventRecord>::new());
        assert_eq!(page.through, stored.last().map(|e| e.id));
    }

    #[tokio::test]
    async fn routing_advances_past_filtered_pages_and_preserves_candidate_fields() {
        let (store, _writer, _dir) = open_temp("route-page");
        let mut backlog = (0..300)
            .map(|_| event("j", "run.done", &[]))
            .collect::<Vec<_>>();
        let mut dry = event("j", EventKind::LaneQueued.name(), &[]);
        dry.dry = true;
        backlog.push(dry);
        let mut alert = event("j", EventKind::LaneAlert.name(), &[]);
        alert.fields = Some(r#"{"to":"lead"}"#.into());
        backlog.push(alert);
        backlog.push(event("j", EventKind::LaneQueued.name(), &[]));
        backlog.push(event("j", "run.done", &[]));
        let stored = store.append_events(backlog).await.unwrap();
        let (seen, through) = store
            .read(|r| {
                let kinds = serde_json::to_string(&TO_LEAD.map(EventKind::name)).unwrap();
                let mut at = 0;
                let mut seen = Vec::new();
                loop {
                    let page = r.route_batch(at, &kinds)?;
                    let Some(next) = page.through else { break };
                    assert!(next > at);
                    seen.extend(page.events);
                    at = next;
                }
                Ok((seen, at))
            })
            .await
            .unwrap();
        assert_eq!(seen, stored[301..303]);
        assert_eq!(Some(through), stored.last().map(|e| e.id));
    }

    /// A lane alert reaches the lead only when the owner was not told, or every one when work
    /// threads are Cataly's; queued launches always do.
    #[test]
    fn the_lead_hears_alerts_the_owner_was_not_told() {
        let to_lead = record(EventKind::LaneAlert, Some(r#"{"to":"lead"}"#));
        let to_owner = record(EventKind::LaneAlert, Some(r#"{"to":"owner"}"#));
        let untold = record(EventKind::LaneAlert, None);
        assert!(routed(&to_lead, false));
        assert!(!routed(&to_owner, false));
        assert!(!routed(&untold, false));
        assert!(routed(&record(EventKind::LaneQueued, None), false));
        for alert in [&to_lead, &to_owner, &untold] {
            assert!(routed(alert, true), "{:?}", alert.fields);
        }
    }
}
