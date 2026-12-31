//! The `cataly` tool (DESIGN 10.6; WS-02, EVR-22 to EVR-25, EVR-28, OPC-79/80): one tool
//! whose `op` names the operation, so new operations need no bridge release. The bridge forwards
//! each call; every rule is applied here.

mod inbox;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::Hub;
use crate::host::bridge::{Answer, Caller, Outcome};
use crate::params as p;
use crate::relay::{discord::Snowflake, slack, telegram};
use crate::store::lead::{LeadDone, LeadWrite, PrivateReply};
use crate::store::relay::{RelayDone, RelayWrite};
use crate::sys::{now_ms, secrets};

/// The op that reads back one of Cataly's own tool calls by its tool call ID.
pub(crate) const CALL_RESULT: &str = "call.result";
/// How long the bridge waits for an op without a wait of its own. Work-session ops start, stop
/// and post, and on a busy host take longer than a few seconds: a 5 s wait gave up on `work.open`
/// while the session kept starting. A call that still outlasts it is read back with `call.result`.
pub(super) const TIMEOUT_MS: u64 = 60_000;
/// How long `call.result` waits for a call still running, inside the bridge's wait.
const RESULT_WAIT: Duration = Duration::from_secs(50);

const BEFORE_WORK_MODEL: &str = "Cataly operations. Set op and the named fields (? optional). \
    Message references: <relay>:<room>/<message>.\n\
    Replies: answer (message, text, room?, progress?, id?, attach?: Discord owner request only; \
    paths in your directory or an open session's, or held report-file references). \
    hub.restart.result (message, text, attach?): final restart follow-up. call.result (call).\n\
    Watches: jobs, job.start (name, argv, filter?, restarts?, delay?, silence?, low?, \
    key?: send changes to this work session until it closes), \
    job.stop (name), job.run (name): dry run. job.questions (name, message): watch a configured \
    OMP journal. job.question (name, message): read the current question on that watch. \
    timers, timer.set (name, text, at or cron + zone, message?), timer.cancel (name, reason?). \
    promise.set (message, one of at within 36h, every or key), promise.end (message). \
    pr.follow (pr, name?, key?: responsible work session; feedback and new failures, not CI approval, \
    thread?: discord:<thread> or none, notify_ready?), pr.unfollow (pr, name?). \
    pr.list: all followed PRs and their work session and thread links.\n\
    Records: digest (since?), inbox, inbox.confirm (index): verify delivery without resending. \
    relay.recover (room): release an uncertain hand-off without dropping queued messages. \
    decisions, decision.open (key, title, text, message, room?), decision.close (key, message). \
    guidance.review, guidance.propose (message, path, digest, edits). category.list (name?, model?).\n\
    superkit.status: managed Superkit launch setting.\n\
    Owner actions (message cites his instruction): update.install (message), hub.restart (message, \
    follow_up?), chat.restart (message) run after reply. config.reload (message), \
    job.enable (name, message), job.disable (name, message), voice.restart (message), \
    superkit.enable (message), superkit.disable (message): fresh original owner request, \
    new or restarted sessions only. \
    voice.reply (voice, text, title?): voice request ID instead of message. \
    model.set (model, message, note?, follow_up?): chat only. Same engine: next start. \
    Changing engines: fresh original owner request, brief work note, follow_up only to continue \
    requested unfinished work. Queued until your reply posts and you are idle; no chat.restart. \
    category.set (name, model, message, all?), category.clear (name, message). \
    review.reserve (message), review.release (message), review.status (message): fresh Discord \
    instruction in the affected room. persona.set (message, name and/or text: verbatim whole \
    sentences or lines), avatar.set (message: one attached JPEG, PNG or GIF). guidance.apply \
    (message: standalone approval). worker.add (host, message, name?, host_key?, repo?, work?, \
    tailscale?), omp.reset (message alone: list; add reset: listed account or named kind, count: 1 and at: now \
    to spend immediately; to schedule use a timestamp or delay instead of now and optionally \
    resume: chat or work:<key>), \
    omp.reset.schedules (message), omp.reset.cancel (message, id), \
    secret.show (text, message): requested original text to the owner's private DM on that relay only.\n\
    Bot Hub: work.bots (bots?, name?), work.open (key, title, bots, request, request_id?), \
    work.send (key, text, bots?, id?), work.invite (key, text?), work.dismiss (key). \
    Public Discord thread: share only an explicit brief. Up to eight speakers per request. \
    Bot work.stop and work.close require the owner's message. \
    Work: work.open (key, title, ";
const AFTER_WORK_MODEL: &str = ", request? or request_file?, origin?, note?, thread? or thread_from?, \
    kickoff?, cwd?, worktree?, worker?, workspace?, look_only? or workflow?, checks?, request_id?, \
    expires_hours?, message? for owner cap override). Pass the owner's request with origin or \
    thread_from plus optional note; request or request_file replaces his words. thread reuses discord:<thread>; thread_from \
    starts a new thread. Checks: command with argv or owner with text; omitted or [] means none. \
    work.status (key?, all?), work.history (key), work.reports (key), work.read (key, count?), \
    work.subagents (key), work.drift, work.spend (key?). \
    work.send (key, text, id?, revision?, steer? or workflow?), work.answer (key, dialog, answer), \
    work.submit (key, evidence?). \
    work.models (key, model?, revision?), work.model (key, model, message, immediate?, revision?), \
    work.model.on_failure (key, model, message, name?, revision?): once on a failed submitted command \
    or linked PR check this run. work.model.cancel (key, message, revision?). \
    work.interrupt (key, message, revision?), work.stop (key, message, reason?), \
    work.close (key, note?, message? to override unsent work or checks), \
    work.reopen (key, note?, message? to restart while live). Model and lifecycle controls \
    also accept the owner's message delivered directly to that session. \
    work.clean (key, message): remove a closed session's kept worktree including ignored files. \
    work.queued (key?), work.start (key), work.cancel (key), work.admission (worker?), work.workers.\n\
    Phone: phone.status, phone.setup (message, provider?, account_sid?, auth_token?, account_id?, \
    api_key?, openai_key?, to?, from?, call_hours?, avoid_hours?, never_hours?, zone?, escalate_after?, \
    call_for?, skip_for?, inbound?, enabled?). phone.call (question, options?, room, urgent?, reason?, \
    message?, number?, zone?), phone.cancel (id?).";

/// The tool as the bridge registers it: name, description and the schema the hub's table declares.
pub(crate) fn definition(name: &str, has_work_model: bool) -> Value {
    // The schema is shared by all operations. Only work.open needs this conditional input.
    let model = if has_work_model { "model?" } else { "model" };
    json!({
        "name": name,
        "legacy_name": crate::omp::tools::LEAD_BRIDGE_LEGACY,
        "label": "Cataly",
        "timeout_ms": TIMEOUT_MS,
        // Answers wait for the messenger to post (at most `relay::intake::ANSWER_WAIT`);
        // `avatar.set` and `omp.reset` wait past the hub's own deadlines.
        "op_timeout_ms": { "answer": ANSWER_TIMEOUT_MS, "hub.restart.result": ANSWER_TIMEOUT_MS,
            "guidance.propose": ANSWER_TIMEOUT_MS,
            "avatar.set": super::avatar::BRIDGE_WAIT_MS, "omp.reset": super::owner::RESET_BRIDGE_WAIT_MS },
        // The op the bridge names when it stops waiting for a call.
        "result_op": CALL_RESULT,
        "description": format!("{BEFORE_WORK_MODEL}{model}{AFTER_WORK_MODEL}"),
        "parameters": crate::params::parameters(crate::params::Tool::Lead),
    })
}

/// Names shared by the lead's stream watches and timers.
pub(super) fn watch_name(input: &Value) -> Result<&str, String> {
    p::NAME
        .text(input)
        .filter(|name| {
            name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
        .ok_or_else(|| "name: 1 to 64 letters, digits, '-', '_' or '.'".into())
}

/// `work.workers`: one line per configured worker, for placement from evidence (design 2.6).
fn workers(views: &[crate::worker::link::View]) -> String {
    if views.is_empty() {
        return "no workers: every work session runs on this machine".into();
    }
    views
        .iter()
        .map(|v| {
            let platform = match (&v.os, &v.arch) {
                (Some(os), Some(arch)) => format!("{os} {arch}"),
                _ => "platform not seen yet".into(),
            };
            let state = serde_json::to_value(v.state)
                .ok()
                .and_then(|s| s.as_str().map(str::to_string))
                .unwrap_or_default();
            let reason = v
                .reason
                .as_deref()
                .map_or_else(String::new, |r| format!(" ({r})"));
            let repos = if v.repos.is_empty() {
                "none listed".into()
            } else {
                v.repos.join(", ")
            };
            format!(
                "- {}: {platform}, {state}{reason}, work sessions {}/{}, repos {repos}",
                v.name, v.lanes, v.lanes_max
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `work.workers` comes from the worker table; the rest use the work-session dispatcher.
async fn lane(hub: &Arc<Hub>, op: &str, input: &Value) -> Result<String, String> {
    if op == "workers" {
        return Ok(workers(&hub.workers.list()));
    }
    let mut lane_input = input.clone();
    p::OP.set(&mut lane_input, json!(op));
    hub.lanes
        .call(crate::lanes::Caller::Lead, &lane_input)
        .await
        .map(|v| match v {
            Value::String(s) => s,
            other => other.to_string(),
        })
}

async fn superkit_status(hub: &Hub, input: &Value) -> Result<String, String> {
    if input.as_object().is_none_or(|args| args.len() != 1) {
        return Err("superkit.status takes only op".into());
    }
    let language = hub.config().hub.language;
    crate::relay::superkit::Command::Status
        .notice(&hub.store, language)
        .await
        .map(String::from)
}

/// Runs one call; `Err` is shown to the model as a tool error.
pub(crate) async fn call(hub: &Arc<Hub>, input: &Value) -> Result<String, String> {
    // Early wake overlaps the relay's commit. Wait only for the pending writes;
    // the normal store checks still have to prove the citation and its authority.
    if p::MESSAGE.text(input).is_some()
        || p::ORIGIN.text(input).is_some()
        || p::THREAD_FROM.text(input).is_some()
    {
        drop(hub.lead.handoffs.write().await);
    }
    let op = p::OP.text(input).unwrap_or_default();
    if let Some(work_op) = op.strip_prefix("work.") {
        return lane(hub, work_op, input).await;
    }
    if let Some(work_op) = op.strip_prefix("lane.") {
        p::deprecated(op, &format!("work.{work_op}"));
        return lane(hub, work_op, input).await;
    }
    let op = if op == "lead.restart" {
        p::deprecated(op, "chat.restart");
        "chat.restart"
    } else {
        op
    };
    match op {
        "jobs" => Ok(hub.streams.list()),
        "job.start" | "job.questions" | "job.question" => hub.streams.start(input).await,
        "job.stop" => hub.streams.stop(p::NAME.need(input, 64, true)?).await,
        "timers" => hub.timers.list().await,
        "promise.set" => {
            let language = hub.config().hub.language;
            crate::relay::promise::set(
                &hub.store,
                p::MESSAGE.need(input, 400, true)?.trim(),
                p::AT.text(input),
                p::EVERY.text(input),
                p::KEY.text(input),
                language,
            )
            .await
        }
        "promise.end" => {
            crate::relay::promise::end(&hub.store, p::MESSAGE.need(input, 400, true)?.trim()).await
        }
        "timer.set" => hub.timers.set(input).await,
        "timer.cancel" => {
            let reason = p::REASON
                .text(input)
                .map(str::trim)
                .filter(|r| !r.is_empty());
            hub.timers
                .cancel(p::NAME.need(input, 64, true)?, reason)
                .await
        }
        "decisions" | "decision.open" | "decision.close" => hub.decisions.op(hub, op, input).await,
        "job.run" => {
            let name = p::NAME.need(input, 64, true)?.to_string();
            let events = hub.jobs.run_once(&name).await.map_err(|e| e.to_string())?;
            let lines: Vec<String> = events
                .iter()
                .map(|e| format!("- {} {}", e.kind, e.text))
                .collect();
            Ok(format!(
                "{name}: one dry run, {} event(s)\n{}",
                lines.len(),
                lines.join("\n")
            ))
        }
        "inbox" => Ok(inbox::list(&hub.lead.inbox().await?)),
        "inbox.confirm" => {
            let index = p::INDEX
                .uint(input)
                .and_then(|n| usize::try_from(n).ok())
                .ok_or("index is required: the entry's number as op inbox lists it")?;
            let confirmed = inbox::confirm(&hub.store, index).await?;
            hub.lead.nudge();
            Ok(confirmed)
        }
        "relay.recover" => recover(hub, input).await,
        CALL_RESULT => call_result(hub, input).await,
        "answer" => answer(hub, input, false).await,
        "hub.restart.result" => answer(hub, input, true).await,
        "digest" => digest(hub, input).await,
        "guidance.review" => super::guidance::review(hub),
        "guidance.propose" => Box::pin(super::guidance::propose(hub, input)).await,
        "category.list" => {
            let name = p::NAME.text(input);
            Box::pin(super::category::list(hub, name, p::MODEL.text(input))).await
        }
        "superkit.status" => superkit_status(hub, input).await,
        "update.install" => super::updater::install(hub, input).await,
        "pr.list" => serde_json::to_string(&crate::proto::PrList {
            prs: hub.jobs.pr_list().await.map_err(|e| e.to_string())?,
        })
        .map_err(|e| e.to_string()),
        "pr.follow" | "pr.unfollow" => super::owner::follow(hub, op, input).await,
        op if super::owner::OPS.contains(&op) => super::owner::act(hub, op, input).await,
        "secret.show" => Box::pin(show_as_is(hub, input)).await,
        op if op.starts_with("phone.") => super::phone::op(hub, op, input).await,
        "" => Err("op is required".into()),
        other => Err(format!("unknown op {other}; see the tool description")),
    }
}

/// `call.result`: one of Cataly's own calls of this hub run, by its tool call ID. A finished call
/// gives its own answer unchanged, an error included; a running one is waited for a while.
async fn call_result(hub: &Hub, input: &Value) -> Result<String, String> {
    let call = p::CALL.need(input, 256, true)?;
    let seen = hub
        .links
        .calls()
        .lookup(&Caller::Lead, call)
        .await
        .map_err(|why| {
            format!(
                "call {call} reached Cataly, but its answer could not be read back ({why}). Check \
             what it would have changed (work.status for a work session) before repeating it. \
             Never repeat a reset spend; list balances and report uncertainty"
            )
        })?;
    let Some(seen) = seen else {
        return Err(format!(
            "no call {call} is on record since Cataly started at {}: it never arrived, it came \
             before that start, or it was refused for lack of room and ran nothing. Check what \
             it would have changed (work.status for a work session). Never repeat a reset \
             spend; list balances and report uncertainty",
            crate::jobs::instant_text(hub.started_ms)
        ));
    };
    let (op, started_ms) = (seen.op.clone(), seen.started_ms);
    match seen.wait(Some(RESULT_WAIT)).await {
        Outcome::Done(Answer { text, error: false }) => Ok(text),
        Outcome::Done(Answer { text, error: true }) => Err(text),
        Outcome::Running => Ok(format!(
            "call {call} ({op}) is still running, for {} s now; read it back again with \
             {CALL_RESULT} and do not repeat it",
            (now_ms() - started_ms) / 1000
        )),
        Outcome::Lost => Err(lost(call, &op)),
    }
}

/// What a call whose run ended without an answer gives: its task failed inside the hub, which went
/// on (a hub that stopped forgets its calls, so those read back as unknown).
pub(crate) fn lost(call: &str, op: &str) -> String {
    if op == "secret.show" {
        return format!("call {call} ({op}): the direct message is in doubt; do not send it again");
    }
    if op == "omp.reset" {
        return format!(
            "call {call} ({op}) ended without an answer. The result is unknown. \
             List balances without a reset target; do not repeat a spend."
        );
    }
    format!(
        "call {call} ({op}) ended without an answer: it failed inside Cataly. Check what it \
         would have changed (work.status for a work session) before repeating it"
    )
}

/// `relay.recover`: one room held only for what a start releases by itself (a hand-off in doubt,
/// a lead transcript that could not be searched) is released without the owner's word, as nothing
/// is given up or sent again: its messages stay queued for the relay. Any other hold (a failed
/// hand-off, a fence, a policy hold) stays as it is.
async fn recover(hub: &Hub, input: &Value) -> Result<String, String> {
    const USAGE: &str = "room: the held room as <relay>:<room>, such as discord:123";
    let named = p::ROOM.need(input, 200, true)?;
    let (relay, room) = named.split_once(':').ok_or(USAGE)?;
    let shared = match relay {
        "discord" => &hub.discord,
        "telegram" => &hub.telegram,
        "slack" => &hub.slack,
        _ => return Err(USAGE.into()),
    };
    if room.is_empty() || room.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return Err(USAGE.into());
    }
    let only = Some((relay.to_string(), room.to_string()));
    let done = hub
        .store
        .relay(RelayWrite::ReleaseDoubts { only })
        .await
        .map_err(|e| e.to_string())?;
    match done {
        RelayDone::Released(released) if !released.is_empty() => {
            crate::log::info(
                "room held for a hand-off in doubt released by the lead",
                &[("relay", &relay), ("room", &room)],
            );
            shared.kick.notify_one();
            Ok(format!(
                "{named} released: it was held only for a hand-off in doubt or a transcript that \
                 could not be searched. Its messages stay queued for the relay; none is sent again."
            ))
        }
        _ => Err(format!(
            "{named} has no hold you can recover: it is not held, or held for another reason \
             (a failed hand-off, a fence, a policy), which this op does not release."
        )),
    }
}

/// The digest of what happened since `since` (default the last 24 hours).
async fn digest(hub: &Hub, input: &Value) -> Result<String, String> {
    let since = match p::SINCE.text(input) {
        Some(t) => t
            .parse::<jiff::Timestamp>()
            .map_err(|e| format!("since: {e}"))?
            .as_millisecond(),
        None => crate::sys::now_ms() - 24 * 3_600_000,
    };
    Ok(crate::relay::discord::away::build(
        hub.store.clone(),
        hub.discord_rest(),
        &hub.config(),
        since,
    )
    .await
    .0)
}

/// The longest answer accepted, in characters.
pub(super) const ANSWER_MAX: usize = 100_000;
/// How long the bridge waits for an `answer` call: the messenger's post (at most
/// [`crate::relay::intake::ANSWER_WAIT`]) with room to spare.
const ANSWER_TIMEOUT_MS: u64 = 150_000;

/// An explicit answer destination is local to the cited relay. A malformed one must not
/// reach the outbox, where a refusal could send the answer back to the request's room.
fn answer_room<'a>(
    input: &'a Value,
    relay: &str,
    request: &str,
) -> Result<Option<&'a str>, String> {
    let Some(raw) = p::ROOM.raw(input).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let room = p::ROOM.text(input).unwrap_or_default();
    let expected = match relay {
        "discord" if Snowflake::parse(room).is_none() => {
            "a decimal Discord channel or thread ID without the discord: prefix"
        }
        "telegram"
            if telegram::room_of(room).is_none_or(|(chat, topic)| {
                !crate::config::relays::valid_telegram_id(chat) || topic.is_some_and(|n| n <= 0)
            }) =>
        {
            "a Telegram <chat> or <chat>:<topic> with 0 < |chat| < 2^53 and a positive topic"
        }
        "slack" if room != request || slack::room_of(room).is_none() => {
            "the original Slack channel or channel:thread timestamp; omit room to answer in place"
        }
        _ => return Ok(Some(room)),
    };
    // Echo short ID-like mistakes (including a relay prefix), never arbitrary input such
    // as a pasted webhook URL. The bridge keeps errors for call.result too.
    let given = match raw {
        Value::String(_) if looks_like_room(room) => format!("{:?}", secrets::mask_all(room)),
        Value::String(_) => secrets::MASK.into(),
        _ => "a non-string value".into(),
    };
    Err(format!(
        "room: got {given}; expected {expected}; nothing posted"
    ))
}

/// This only controls what we quote, not which destinations we accept.
fn looks_like_room(room: &str) -> bool {
    let id = room
        .strip_prefix("discord:")
        .or_else(|| room.strip_prefix("telegram:"))
        .or_else(|| room.strip_prefix("slack:"))
        .unwrap_or(room);
    if id.len() <= 24
        && id
            .bytes()
            .all(|c| c.is_ascii_digit() || b":+-".contains(&c))
    {
        return true;
    }
    slack::room_of(id).is_some()
        || id.split_once(':').is_some_and(|(channel, ts)| {
            crate::config::relays::slack_channel(channel)
                && ts.len() < 8
                && ts.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.')
        })
}

pub(super) fn answer_relay<'a>(hub: &'a Hub, relay: &str) -> &'a crate::relay::intake::Shared {
    match relay {
        "discord" => &hub.discord,
        "telegram" => &hub.telegram,
        _ => &hub.slack,
    }
}

/// Posts the lead's answer to one owner message through its relay (DISC-OUT req. 21), with the
/// files it names (EVR req. 67-68): files leave this machine only on the owner's word, so the
/// message answered must be his own.
async fn answer(hub: &Hub, input: &Value, restart_result: bool) -> Result<String, String> {
    let reference = p::MESSAGE.need(input, 400, true)?;
    let text = p::TEXT.need(input, ANSWER_MAX, false)?;
    let (relay, room, message) = super::owner::cited(reference.trim()).ok_or(
        "message: the owner message as <relay>:<room>/<message> (the [<relay> <room>/<message>] tag of the request)",
    )?;
    if restart_result && p::ROOM.raw(input).is_some_and(|v| !v.is_null()) {
        return Err("the restart result uses the acknowledgment's destination: omit room".into());
    }
    let mut to = answer_room(input, relay, room)?;
    let occurrence = p::ID.text(input);
    let progress = p::PROGRESS.flag(input);
    if restart_result && progress {
        return Err("the restart result is final: omit progress".into());
    }
    // An id given at all is checked: a blank one makes no plain answer.
    let id_given = p::ID.raw(input).is_some_and(|id| !id.is_null());
    if restart_result && id_given {
        return Err("the restart result is posted once by itself: omit id".into());
    }
    let bound = if id_given {
        let reference = format!("{relay}:{room}/{message}");
        super::timers::answer_id(&hub.store, occurrence.unwrap_or_default(), &reference).await?
    } else {
        None
    };
    // A promise's follow-up belongs in the room the promise was made in: refused before anything
    // is stored, so a wrong room cannot use up the occurrence. Slack posts every answer in the
    // request's thread and refuses other rooms itself.
    if let Some(bound) = bound.as_deref().filter(|_| relay != "slack") {
        if to.is_some_and(|to| to != bound) {
            return Err(format!(
                "room: the follow-up this id names goes to {bound}, where it was promised; nothing posted"
            ));
        }
        to = Some(bound);
    }
    let named = p::ATTACH.list(input);
    let files = if named.is_empty() {
        Vec::new()
    } else if relay != "discord" {
        return Err("attach: files post only on Discord; nothing posted".into());
    } else {
        super::owner::word(&hub.store, input).await?;
        let cwd = hub
            .lead
            .snapshot()
            .map(|s| std::path::PathBuf::from(&s.cwd));
        let mut roots: Vec<std::path::PathBuf> = cwd.iter().cloned().collect();
        roots.extend(hub.lanes.open_dirs().await?);
        crate::lanes::attach::check_answer(&hub.store, &named, cwd.as_deref(), &roots).await?
    };
    answer_relay(hub, relay)
        .answer(
            room,
            message,
            crate::relay::intake::AnswerText::Plain(text.into()),
            to,
            files,
            restart_result,
            occurrence,
            progress,
        )
        .await
}

const CHANGED: &str = "the private recipient or bot no longer matches the original request";

async fn claim_private(
    hub: &Hub,
    config: &crate::config::Config,
    word: super::owner::Word,
    account: String,
    recipient: String,
) -> Result<(), String> {
    let current = || {
        let live = hub.config();
        match word.relay.as_str() {
            "discord" => live.discord == config.discord,
            "telegram" => live.telegram == config.telegram,
            "slack" => live.slack == config.slack,
            _ => false,
        }
    };
    if !current() {
        return Err(CHANGED.into());
    }
    let claim = LeadWrite::PrivateOnce(PrivateReply {
        request: word.admission("secret.show"),
        relay: word.relay.clone(),
        room: word.room,
        message: word.message,
        account,
        recipient,
    });
    match hub.store.lead(claim).await.map_err(|e| e.to_string())? {
        LeadDone::Refused(why) => Err(why),
        LeadDone::Done if current() => Ok(()),
        _ => Err(CHANGED.into()),
    }
}

/// A private reply never enters the room outbox, even on failure.
async fn show_as_is(hub: &Hub, input: &Value) -> Result<String, String> {
    const UNAVAILABLE: &str = "the owner's private messages are unavailable on this relay";
    let word = super::owner::direct_word(&hub.store, input).await?;
    if input.as_object().is_none_or(|args| args.len() != 3) {
        return Err("secret.show takes only op, message and text; the destination is fixed".into());
    }
    let text = p::TEXT
        .raw(input)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 1900)
        .ok_or("text must contain 1 to 1900 characters")?;
    let tag = word.tag();
    let config = hub.config();
    let sent = match word.relay.as_str() {
        "discord" => {
            let owner = config.discord.owner.ok_or(CHANGED)?;
            let rest = hub.jobs.ctx().discord(&config).map_err(|_| UNAVAILABLE)?;
            let bot = rest.bot_id().await.map_err(|_| UNAVAILABLE)?;
            let dm = rest.dm(owner).await.map_err(|_| UNAVAILABLE)?;
            claim_private(hub, &config, word, bot.to_string(), owner.to_string()).await?;
            rest.send_private(dm, text, &format!("as-is:{tag}"))
                .await
                .map_err(|e| e.uncertain)
        }
        "telegram" => {
            let owner = config.telegram.owner.ok_or(CHANGED)?;
            let api = telegram::Api::from_config(&config, &hub.paths.config_file)
                .map_err(|_| UNAVAILABLE)?;
            let (bot, _) = telegram::bot_identity(&api)
                .await
                .map_err(|_| UNAVAILABLE)?;
            claim_private(hub, &config, word, bot.to_string(), owner.to_string()).await?;
            api.send_private(owner, text).await.map_err(|e| e.uncertain)
        }
        "slack" => {
            let owner = config.slack.owner.as_deref().ok_or(CHANGED)?;
            let api = slack::Api::from_config(&config, &hub.paths.config_file)
                .map_err(|_| UNAVAILABLE)?;
            let (team, bot) = api.identity().await.map_err(|_| UNAVAILABLE)?;
            claim_private(hub, &config, word, format!("{team}/{bot}"), owner.into()).await?;
            api.send_private(owner, text).await.map_err(|e| e.uncertain)
        }
        _ => return Err(UNAVAILABLE.into()),
    };
    // Error bodies can echo the submitted text.
    match sent {
        Ok(()) => Ok(format!(
            "sent unmasked to the owner alone, in a direct message, on his word {tag}"
        )),
        Err(true) => Err("the direct message is in doubt; do not send it again".into()),
        Err(false) => Err("the private message was refused; nothing was posted to the room".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bridge waits for an `answer` longer than the hub waits for the messenger's post.
    #[test]
    fn the_bridge_waits_for_an_answer_past_the_post_wait() {
        let wait =
            definition(crate::omp::tools::LEAD_BRIDGE.name, false)["op_timeout_ms"]["answer"]
                .as_u64()
                .unwrap();
        let post = crate::relay::intake::ANSWER_WAIT.as_millis();
        assert!(u128::from(wait) > post, "{wait} <= {post}");
    }

    /// Any other op gets the tool's own wait, and `call.result` answers inside it; the bridge
    /// names the op that reads a call back.
    #[test]
    fn a_call_result_answers_inside_the_bridge_wait() {
        let tool = definition(crate::omp::tools::LEAD_BRIDGE.name, false);
        let wait = tool["timeout_ms"].as_u64().unwrap();
        assert!(u128::from(wait) > RESULT_WAIT.as_millis(), "{wait}");
        assert_eq!(tool["result_op"], CALL_RESULT);
    }
}
