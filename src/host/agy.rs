//! Local Google Antigravity sessions. The CLI owns sign-in, conversation history, tools and
//! inference. Cataly sends complete requests to ACP, never model-loop steps or credentials.

mod acp;
mod catalog;
mod journal;
mod updates;

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc, watch};

use super::headless::Headless;
use super::lead::ownership::Ownership;
use super::model::{ChangeTarget, CheckedChange, Choices, PickerModel, Resolution};
use super::startup::{self, Cleanup, StartupOutcome, StartupStage};
use super::{
    Activity, Control, DeliverOutcome, Delivery, DialogOpening, EventLog, EventPage, Goal, Role,
    SessionEvent, Snapshot, StartError, StartSpec, Started, Status, StopRecord, dialogs,
};
use crate::config::session::RuntimeKind;
use crate::omp::launch::Target;
use crate::sys::command::{self, Attached, Exit, KILL_GRACE};
use crate::sys::now_ms;
use acp::Client;
use catalog::Catalog;
use journal::Journal;

pub(crate) fn is_model(selector: &str) -> bool {
    selector.starts_with("agy/")
}

pub(crate) fn executable() -> Option<std::path::PathBuf> {
    crate::omp::resolve("agy").filter(|p| p.is_absolute())
}

pub(crate) fn program() -> Result<std::path::PathBuf, String> {
    executable().ok_or_else(|| "install Antigravity CLI on PATH and run agy login".into())
}

/// Neither engine can resume the other's history. In particular, don't hand an AGY receipt
/// journal to OMP when the owner changes the configured default back to an OMP model.
pub(super) fn selected(spec: &StartSpec) -> Result<bool, StartError> {
    let agy = is_model(&spec.model);
    if let Target::Resume(path) = &spec.target
        && spec.worker.is_none()
        && journal::is_agy(path).map_err(StartError::Refused)? != agy
    {
        return Err(StartError::Refused(
            "the saved conversation belongs to another engine; keep its model or start fresh (cataly chat start --fresh for the lead)".into(),
        ));
    }
    if agy && (spec.worker.is_some() || spec.look_only) {
        return Err(StartError::Refused(
            "Antigravity needs an ordinary local session; SSH and look-only sessions require OMP"
                .into(),
        ));
    }
    Ok(agy)
}

struct Process {
    child: Attached,
    ownership: Ownership,
    links: Arc<super::bridge::Links>,
    token: String,
    handle: String,
}

impl Process {
    fn spawn(runtime: &Headless, spec: &StartSpec) -> Result<Self, String> {
        let ownership = Ownership::prepare(&runtime.state, &spec.handle)?;
        ownership.identify(spec.expected_id.as_deref(), None)?;
        let argv = [runtime.exe.display().to_string(), "acp".into()];
        // Pass the user's keyring/session bus, not any OMP provider credentials.
        let environment = crate::omp::child_env();
        let mut env: Vec<_> = environment
            .iter()
            .filter(|(name, _)| !name.starts_with("PI_"))
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        // Mark descendants as session callers even if ancestry is lost. The
        // redeemable launch token belongs only to the private MCP server.
        env.push(("CATALY_LAUNCH", "agy"));
        let child = match command::attach(&argv, Some(&spec.cwd), &env, None, 0) {
            Ok(child) => child,
            Err(e) => {
                ownership.finished(Cleanup::NotSpawned)?;
                return Err(format!("could not start agy acp: {e}"));
            }
        };
        let token = super::random_hex(16);
        runtime.links.issue(&token, spec);
        Ok(Self {
            child,
            ownership,
            links: Arc::clone(&runtime.links),
            token,
            handle: spec.handle.clone(),
        })
    }

    async fn reap(self) -> Cleanup {
        self.links.confirm(&self.token);
        self.links.revoke_handle(&self.handle, self.child.pid());
        let (exit, _) = self.child.close(Duration::from_secs(5), KILL_GRACE).await;
        let cleanup = if exit == Exit::Unknown {
            Cleanup::Unknown
        } else {
            Cleanup::LocalReaped
        };
        if let Err(e) = self.ownership.finished(cleanup) {
            crate::log::warn("Antigravity exit could not be recorded", &[("error", &e)]);
            return Cleanup::Unknown;
        }
        cleanup
    }

    async fn open(&mut self, runtime: &Headless, spec: &StartSpec) -> Result<Opened, String> {
        runtime
            .register_local_process(&self.ownership, self.child.pid(), spec)
            .await?;
        let (mut client, mut frames) = Client::new(
            self.child.take_stdin().ok_or("missing AGY stdin")?,
            self.child.take_stdout().ok_or("missing AGY stdout")?,
        );
        let initialized = client
            .request(
                "initialize",
                json!({
                    "protocolVersion":1,"clientCapabilities":{},
                    "clientInfo":{"name":"cataly","version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        if initialized.get("protocolVersion").and_then(Value::as_u64) != Some(1) {
            return Err("Antigravity does not support ACP version 1".into());
        }
        let server =
            crate::cli::agy_mcp::server(&runtime.socket, &self.token, &spec.handle, &spec.model)?;
        let mut params = serde_json::Map::from_iter([
            ("cwd".into(), json!(spec.cwd)),
            ("mcpServers".into(), json!([server])),
        ]);
        let method = if let Some(id) = &spec.expected_id {
            params.insert("sessionId".into(), json!(id));
            if initialized
                .pointer("/agentCapabilities/sessionCapabilities/resume")
                .is_some_and(Value::is_object)
            {
                "session/resume"
            } else if initialized
                .pointer("/agentCapabilities/loadSession")
                .and_then(Value::as_bool)
                == Some(true)
            {
                "session/load"
            } else {
                return Err("Antigravity cannot resume this saved conversation".into());
            }
        } else {
            "session/new"
        };
        // Older servers replay the entire history during session/load. Drain it concurrently:
        // it is neither a receipt for a new prompt nor permission to repeat an old tool call.
        let opened = {
            let request = client.request(method, Value::Object(params));
            tokio::pin!(request);
            loop {
                tokio::select! {
                    biased;
                    frame = frames.recv() => {
                        let frame = frame.ok_or("AGY exited while opening a session")?;
                        updates::decline(&client, &frame).await?;
                    }
                    result = &mut request => break result?,
                }
            }
        };
        let id = match (
            spec.expected_id.as_deref(),
            opened.get("sessionId").and_then(Value::as_str),
        ) {
            (Some(saved), Some(actual)) if saved != actual => {
                return Err("AGY resumed a different session".into());
            }
            (Some(saved), _) => saved,
            (None, Some(new)) if !new.is_empty() => new,
            _ => return Err("AGY did not return a session ID".into()),
        };
        self.ownership.identify(Some(id), None)?;
        let mode = match spec.role {
            Role::Lead => runtime
                .config
                .borrow()
                .lead
                .as_ref()
                .and_then(|lead| lead.agy_mode.clone()),
            Role::Lane => None,
        };
        let mut catalog = Catalog::open(&opened, &runtime.exe, mode).await?;
        let target = catalog.resolve(&spec.model, spec.thinking.as_deref())?;
        catalog.apply(&client, id, target).await?;
        // ACP can open a conversation even when it failed to start the private tool.
        // Don't retire a working lead until the replacement has its own bridge.
        if spec.role == Role::Lead {
            tokio::time::timeout(Duration::from_secs(5), self.links.wait_mcp(&self.handle))
                .await
                .map_err(|_| "Antigravity did not connect the private `cataly` MCP tool")?;
        }
        client.bound();
        let journal = Journal::open(spec, id, &catalog.current())?;
        Ok(Opened {
            id: id.into(),
            client,
            frames,
            journal,
            catalog,
        })
    }
}

struct Opened {
    id: String,
    client: Client,
    frames: mpsc::Receiver<Value>,
    journal: Journal,
    catalog: Catalog,
}

pub(super) async fn start(
    runtime: &Headless,
    spec: StartSpec,
    mut cancel: watch::Receiver<bool>,
) -> Result<(Arc<Session>, Started), StartError> {
    startup::check_spawn_cancel(&cancel)?;
    let mut guide = match spec.role {
        Role::Lead => include_str!("../../assets/lead.md"),
        Role::Lane => include_str!("../../assets/lane.md"),
    }
    .to_owned();
    if let Some(path) = &spec.instructions {
        guide.push('\n');
        guide.push_str(
            &std::fs::read_to_string(path)
                .map_err(|e| StartError::Refused(format!("reading instructions: {e}")))?,
        );
    }
    let mut process = Process::spawn(runtime, &spec).map_err(StartError::Refused)?;
    let result = tokio::select! {
        biased;
        () = startup::cancelled(&mut cancel) => Err((StartupOutcome::Cancelled, "Antigravity startup cancelled".into())),
        () = tokio::time::sleep(startup::STARTUP_BUDGET) => Err((StartupOutcome::Timeout, "Antigravity startup timed out".into())),
        result = process.open(runtime, &spec) => result.map_err(|e| (StartupOutcome::Rejected, e)),
    };
    let Opened {
        id,
        client,
        frames,
        journal,
        catalog,
    } = match result {
        Ok(opened) => opened,
        Err((outcome, detail)) => {
            return Err(StartError::Startup {
                stage: StartupStage::Binding,
                outcome,
                cleanup: process.reap().await,
                detail,
            });
        }
    };
    let started = Started {
        session_id: id.clone(),
        file: journal.path().display().to_string(),
        model: Some(catalog.current()),
        pid: process.child.pid(),
        held: None,
    };
    let states = Snapshot::channel(&spec, RuntimeKind::Headless, now_ms());
    states.send_modify(|snap| {
        let s = Arc::make_mut(snap);
        s.view = super::next_view();
        s.pid = started.pid;
        s.session_id = Some(id.clone());
        s.session_file = Some(started.file.clone());
        s.model.clone_from(&started.model);
        s.thinking = catalog.thinking();
        s.fresh = true;
        s.status = Status::Idle;
        s.activity = Activity::Settled;
        s.input_blocked = false;
    });
    let (closing, stop) = watch::channel(None);
    let session = Arc::new(Session {
        id,
        client,
        store: runtime.store.clone(),
        states,
        events: broadcast::channel(super::EVENT_KEEP).0,
        log: Mutex::default(),
        closing,
        spend_phrases: runtime.spend_phrases.clone(),
        live: AsyncMutex::new(Live {
            catalog,
            journal,
            guide: Some(guide),
            turn: None,
            ring: dialogs::Ring::default(),
        }),
    });
    crate::sys::spawn_detached(supervise(Arc::downgrade(&session), process, frames, stop));
    Ok((session, started))
}

pub(crate) struct Session {
    id: String,
    client: Client,
    store: crate::store::Store,
    states: watch::Sender<Arc<Snapshot>>,
    events: broadcast::Sender<(u64, SessionEvent)>,
    log: Mutex<EventLog>,
    closing: watch::Sender<Option<Result<(), String>>>,
    spend_phrases: Vec<String>,
    live: AsyncMutex<Live>,
}

struct Live {
    catalog: Catalog,
    journal: Journal,
    guide: Option<String>,
    turn: Option<updates::Prompt>,
    ring: dialogs::Ring,
}

async fn supervise(
    session: Weak<Session>,
    process: Process,
    mut frames: mpsc::Receiver<Value>,
    mut stop: watch::Receiver<Option<Result<(), String>>>,
) {
    let mut reason = None;
    loop {
        let frame = tokio::select! {
            _ = stop.changed() => break,
            frame = frames.recv() => frame,
        };
        let Some(frame) = frame else { break };
        let Some(s) = session.upgrade() else { break };
        if let Err(error) = s.receive(frame).await {
            reason = Some(error);
            break;
        }
    }
    let Some(s) = session.upgrade() else {
        process.reap().await;
        return;
    };
    let expected = match s.closing.send_replace(Some(Ok(()))) {
        Some(Ok(())) => true,
        Some(Err(error)) => {
            reason = Some(error);
            false
        }
        None => false,
    };
    s.client.shutdown().await;
    let cleanup = process.reap().await;
    let record = StopRecord {
        cleanup,
        how: if expected { "clean" } else { "exited" }.into(),
        detail: reason,
        session_id: Some(s.id.clone()),
        at_ms: now_ms(),
    };
    s.emit(
        SessionEvent::Stopped {
            record: record.clone(),
        },
        |snap| {
            snap.stop = Some(record);
            snap.input_blocked = true;
            snap.fresh = false;
            snap.status = Status::Unknown;
            snap.dialogs.clear();
        },
    );
}

impl Session {
    fn emit(&self, event: SessionEvent, update: impl FnOnce(&mut Snapshot)) {
        let mut log = self
            .log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.states.send_modify(|state| {
            let snap = Arc::make_mut(state);
            update(snap);
            log.emit(&self.events, event);
            snap.updated_ms = now_ms();
            snap.last_event = log.last();
        });
    }

    fn ready(&self) -> Result<(), String> {
        if self.closing.borrow().is_some() {
            Err("Antigravity session is closing".into())
        } else {
            Ok(())
        }
    }

    async fn change(
        &self,
        selector: &str,
        thinking: Option<&str>,
        target: Option<ChangeTarget<'_>>,
    ) -> Result<Resolution, String> {
        let mut live = self.live.try_lock().map_err(|_| super::CHANGE_IN_FLIGHT)?;
        self.ready()?;
        if let Some(target) = target {
            target.check_session(Some(&self.id))?;
            target.authorize()?;
        }
        if live.turn.is_some() {
            return Err("wait for the Antigravity turn to finish before changing model".into());
        }
        let target = live.catalog.resolve(selector, thinking)?;
        let result = live.catalog.apply(&self.client, &self.id, target).await;
        if let Err(why) = &result {
            // Once a write was attempted, only a verified readback can accept
            // more input. Resume the saved selection on a fresh ACP connection.
            self.closing.send_replace(Some(Err(why.clone())));
            return result;
        }
        let model = live.catalog.current();
        let effort = live.catalog.thinking();
        let old = self.snapshot();
        if old.model.as_ref() != Some(&model) || old.thinking != effort {
            let saved = live.journal.model(&model);
            self.emit(
                SessionEvent::ModelChanged {
                    model: model.clone(),
                },
                |s| {
                    s.model = Some(model.clone());
                    s.requested_model = model;
                    s.thinking = effort;
                },
            );
            saved?;
        }
        result
    }

    async fn cancel(&self, turn: Option<i64>) -> Result<bool, String> {
        let mut live = self.live.lock().await;
        self.ready()?;
        let Some(prompt) = live.turn.as_mut() else {
            return Ok(false);
        };
        if turn.is_some_and(|t| self.snapshot().turn_started_ms != Some(t)) {
            return Ok(false);
        }
        if let Err(why) = self.cancel_prompt(prompt).await {
            self.closing.send_replace(Some(Err(why.clone())));
            return Err(why);
        }
        Ok(true)
    }
}

impl Control for Session {
    fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.states.borrow())
    }
    fn states(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.states.subscribe()
    }
    fn subscribe(&self) -> broadcast::Receiver<(u64, SessionEvent)> {
        self.events.subscribe()
    }
    fn events_after(&self, after: u64, limit: usize) -> EventPage {
        self.log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .page(after, limit)
    }
    fn alive(&self) -> bool {
        self.states.borrow().stop.is_none()
    }
    fn refresh(&self) -> impl Future<Output = Result<(), String>> + Send {
        std::future::ready(self.ready())
    }

    async fn deliver(&self, delivery: Delivery) -> DeliverOutcome {
        let mut live = self.live.lock().await;
        let snap = self.snapshot();
        if delivery.expected_session != self.id
            || self.ready().is_err()
            || !snap.takes_input()
            || !delivery.timing.permits(&snap, delivery.steer)
        {
            return DeliverOutcome::NotReady(
                snap.status,
                "the Antigravity session is not ready".into(),
            );
        }
        if let Err(outcome) = delivery.check(snap.status, None) {
            return outcome;
        }
        let text = delivery.text;
        let mut prompt = Vec::new();
        if let Some(guide) = &live.guide {
            prompt.push(json!({"type":"text","text":guide}));
        }
        prompt.push(json!({"type":"text","text":text}));
        let written = Instant::now();
        if let Err(why) = self
            .client
            .prompt(json!({"sessionId":self.id,"prompt":prompt}))
            .await
        {
            self.closing.send_replace(Some(Err(why.clone())));
            return DeliverOutcome::InDoubt(why);
        }
        live.turn = Some(updates::Prompt::new(text));
        self.emit(SessionEvent::TurnStarted, |s| {
            s.status = Status::Working;
            s.wake_refusal = None;
            s.activity = Activity::Streaming;
            s.turn_started_ms = Some(now_ms().max(s.turn_ended_ms.unwrap_or_default() + 1));
            // ACP has one active prompt. Further deliveries stay in Cataly's durable inbox.
            s.input_blocked = true;
        });
        DeliverOutcome::Delivered {
            turn_started: true,
            written: Some(written),
        }
    }

    async fn interrupt(&self, turn: Option<i64>) -> Result<String, String> {
        if self.cancel(turn).await? {
            Ok("interrupt requested".into())
        } else {
            Err(super::NOTHING_TO_INTERRUPT.into())
        }
    }
    async fn interrupt_for_model(&self, turn: i64) -> Result<bool, String> {
        self.cancel(Some(turn)).await
    }
    async fn check_model_switch(&self, selector: &str) -> Result<CheckedChange, String> {
        let resolution = self.resolve_model(selector, None).await?;
        Ok(CheckedChange {
            resolution,
            view: self.snapshot().view,
            generation: None,
        })
    }
    async fn set_checked_model(&self, checked: CheckedChange) -> Result<Resolution, String> {
        if checked.view != self.snapshot().view {
            return Err("the session changed".into());
        }
        self.change(
            &checked.resolution.model(),
            checked.resolution.requested.as_deref(),
            None,
        )
        .await
    }
    async fn model_choices(&self, query: &str) -> Result<Choices, String> {
        self.live.lock().await.catalog.choices(query)
    }
    async fn model_picker(&self, limit: usize) -> Vec<PickerModel> {
        self.live.lock().await.catalog.picker(limit)
    }
    async fn resolve_model(
        &self,
        selector: &str,
        thinking: Option<&str>,
    ) -> Result<Resolution, String> {
        self.live.lock().await.catalog.resolve(selector, thinking)
    }
    async fn set_model_for(
        &self,
        selector: &str,
        target: Option<ChangeTarget<'_>>,
    ) -> Result<Resolution, String> {
        self.change(selector, None, target).await
    }
    fn goal(&self, op: &str, _: Option<&str>) -> impl Future<Output = Result<Goal, String>> + Send {
        std::future::ready(if op == "get" {
            Ok(Goal {
                status: dialogs::GoalStatus::None,
                objective: None,
            })
        } else {
            Err("Antigravity has no OMP goal operations".into())
        })
    }
    async fn answer_at(&self, opening: &DialogOpening, answer: &Value) -> Result<(), String> {
        self.reply(opening, answer).await
    }
    fn accept_model(&self) -> Result<(), String> {
        Err("Antigravity only starts on a verified model".into())
    }
    async fn close(&self, force: bool) -> Result<StopRecord, String> {
        let mut states = self.states();
        {
            let live = self.live.lock().await;
            if self.closing.borrow().is_none() {
                if !force && live.turn.is_some() {
                    return Err("the Antigravity session is busy".into());
                }
                self.closing.send_replace(Some(Ok(())));
            }
        }
        states
            .wait_for(|s| s.stop.is_some())
            .await
            .map_err(|_| "Antigravity exit unconfirmed")?
            .stop
            .clone()
            .ok_or_else(|| "Antigravity exit unconfirmed".into())
    }
}
