//! The headless runtime (DESIGN 4.2): OMP as the hub's child in rpc-ui mode. One event task per
//! session owns the event stream and applies every change to the session state in order; operations
//! (deliver, interrupt, model, answer, close) run one at a time, refuse a second at once as busy, and
//! publish the new snapshot on a watch channel so status reads never wait (HOST-21).
//!
//! The state mutex is only ever held for synchronous updates, never across an await.

#[path = "lead/local_cleanup.rs"]
mod local_cleanup;

mod changes;
#[cfg(test)]
#[path = "lead/startup_tests.rs"]
mod startup_tests;
mod subagents;
#[cfg(test)]
mod workflow_tests;

use changes::Switch;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use omp_rpc::{
    AbortCommand, AvailableCommandsUpdateEvent, AvailableSlashCommand, Command, CommandOutputEvent,
    FollowUpCommand, GetStateCommand, GoalCommand, GoalOp, NoticeEvent, NotifyType, PromptCommand,
    PromptResultEvent, PromptStatus, RetryFallbackAppliedEvent, SetAskDialogCommand,
    SetEventFilterCommand, SetModelCommand, SetThinkingLevelCommand, SlashCommandSource,
    SteerCommand, StopReason, StreamingBehavior,
};
use serde::Deserialize;
use serde::de::value::StrDeserializer;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc, watch};

use super::bridge::Links;
use super::dialogs::{
    self, Dialog, DialogKind, EntryKind, Facts, ReadState, Ring, Status, UiFrame, read_state,
};
use super::model::{ChangeTarget, CheckedChange, ModelState, Proof, Resolution, Selection};
use super::startup::{Cleanup, STARTUP_BUDGET, StartupOutcome, StartupStage};
use super::{
    Activity, Control, DeliverOutcome, Delivery, EventPage, OnFallback, Role, Runtime,
    SessionEvent, Settle, Snapshot, StartError, StartSpec, Started, StopRecord, Workflow,
};
use crate::config::Config;
use crate::config::session::RuntimeKind;
use crate::log;
use crate::omp::launch::{Launch, Target, session_env};
use crate::omp::rpc::{RESPONSE_TIMEOUT, Rpc, RpcError, frame_type};
use crate::omp::superkit;
use crate::store::Store;
use crate::sys::command::{self, Attached, Exit, KILL_GRACE, Step};
use crate::sys::latency::Latency;
use crate::sys::now_ms;

/// After end of input before TERM (DESIGN 4.2, decision 8).
const CLOSE_WAIT: Duration = Duration::from_secs(15);
/// A forced close waits this long for the interrupted turn to stop (HOST req. 66).
const FORCE_IDLE_WAIT: Duration = Duration::from_secs(15);

/// The part of the startup deadline the model query leaves for binding after it: a bridge that
/// has not connected by then leaves the model unverified instead of failing the start.
const BIND_MARGIN: Duration = Duration::from_secs(2);
/// Child stderr kept per session (HOST req. 2).
const STDERR_CAP: u64 = 1024 * 1024;
/// Events queued between OMP's reader and the session's event task. A full queue drops frames, which
/// ends trust in the stream (a dropped frame could hide an approval).
const EVENT_QUEUE: usize = 4096;
/// Session events to keep with `set_event_filter`, leaving out full streaming snapshots.
/// OMP sends command output, UI requests, prompt results and settlement outside this filter.
const SESSION_EVENTS: &[&str] = &[
    "agent_start",
    "agent_end",
    "message_end",
    "retry_fallback_applied",
    "model_changed",
    "rpc_frame_error",
    "notice",
];

fn advertised_workflows(commands: &[AvailableSlashCommand], allowed: &[Workflow]) -> Vec<Workflow> {
    let registered = |w: Workflow| {
        let name = w.name();
        let description = match w {
            Workflow::Super => "Enable SUPER mode".into(),
            Workflow::Superstack => {
                "Enable branch-local skill routing for an optional task, or use off to disable it"
                    .into()
            }
            _ => format!("Run the {name} workflow"),
        };
        commands.iter().any(|command| {
            command.name == name
                && command.source == SlashCommandSource::Extension
                && command.description.as_ref() == Some(&description)
        })
    };
    allowed
        .iter()
        .copied()
        .filter(|w| !w.requires_skill() || registered(*w))
        .collect()
}

/// Use OMP's native RPC input (the Superkit input hook accepts this, not extension-originated
/// sends). Only the typed choice contributes a leading token; the original inbox envelope and
/// marker remain intact, fenced so their prose cannot select another native mode.
pub(crate) fn workflow_prompt(workflow: Workflow, text: &str) -> String {
    format!("{}\n\n{}", workflow_trigger(workflow), literal_work(text))
}

fn workflow_trigger(workflow: Workflow) -> &'static str {
    match workflow {
        Workflow::Super => "super",
        Workflow::SuperPlan => "super-plan ultrathink",
        Workflow::SuperRun => "super-run orchestrate",
        Workflow::SuperResearch => "super-research workflowz",
        Workflow::SuperGraph => "super-graph workflowz",
        // The leading word and slash form would change the branch-local setting.
        Workflow::Superstack => "Use superstack for this task.",
        Workflow::Orchestrate => "orchestrate",
        Workflow::Workflowz => "workflowz",
        Workflow::Jevify => "jevify",
    }
}

fn fence_width(text: &str) -> usize {
    let mut longest = 2;
    let mut run = 0;
    for byte in text.bytes() {
        if matches!(byte, b'`' | b'~') {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    longest + 1
}

pub(crate) fn literal_work(text: &str) -> String {
    let fence = "`".repeat(fence_width(text));
    format!("{fence}\n{text}\n{fence}")
}

/// Recognize only the wrappers the runtime puts around an entire inbox batch.
pub(crate) fn unwrap_work(text: &str) -> Option<&str> {
    let (first, rest) = text.split_once('\n')?;
    let (fence, rest) = if first.starts_with('`') {
        (first, rest)
    } else {
        if !Workflow::ALL
            .into_iter()
            .any(|w| workflow_trigger(w) == first)
        {
            return None;
        }
        rest.strip_prefix('\n')?.split_once('\n')?
    };
    let body = rest.strip_suffix(fence)?.strip_suffix('\n')?;
    (fence.bytes().all(|b| b == b'`') && fence.len() == fence_width(body)).then_some(body)
}

fn delivery_text(
    text: String,
    workflow: Option<Workflow>,
    source: Option<&WorkflowSource>,
) -> String {
    if let Some(workflow) = workflow {
        return workflow_prompt(workflow, &text);
    }
    if matches!(source, Some(WorkflowSource::Managed(_))) {
        return literal_work(&text);
    }
    // Text starting with "/" would run as an OMP command (HOST req. 53).
    if text.trim_start().starts_with('/') {
        return format!("[message]\n{text}");
    }
    text
}

/// The `source` of OMP's cost-gate notices: `level: "error"` when it refused a request at the cost
/// cap, `level: "warning"` when spending passed the warning threshold (which refuses nothing).
const COST_GATE: &str = "cost-gate";

/// How the hub launches headless sessions.
#[derive(Clone)]
pub(crate) struct Headless {
    pub(crate) exe: PathBuf,
    /// The live config: a reload can withdraw the local Superkit copy from a running session.
    pub(crate) config: watch::Receiver<Arc<Config>>,
    /// The state directory, which holds the overlay of each session kind.
    pub(crate) state: PathBuf,
    pub(crate) store: Store,
    pub(crate) superkit_activation: superkit::Activation,
    pub(crate) socket: PathBuf,
    /// Directory of the per-session stderr logs.
    pub(crate) logs: PathBuf,
    pub(crate) credentials: Vec<String>,
    pub(crate) extra_flags: Vec<String>,
    pub(crate) spend_phrases: Vec<String>,
    /// Prompt line written to the turn's `agent_start`.
    pub(crate) agent_start: Latency,
    /// Launch tokens for the bridge hello (EXT req. 5).
    pub(crate) links: Arc<super::bridge::Links>,
}

impl Runtime for Headless {
    type Session = Session;

    fn kind(&self) -> &'static str {
        "headless"
    }

    async fn start_supervised(
        &self,
        spec: StartSpec,
        cancel: watch::Receiver<bool>,
    ) -> Result<(Arc<Session>, Started), StartError> {
        super::startup::check_spawn_cancel(&cancel)?;
        let deadline = super::startup::stock_deadline();
        let token = super::random_hex(16);
        self.links.issue(&token, &spec);
        if let Some(worker) = spec.worker.clone() {
            return self
                .start_remote(spec, &worker, &token, deadline, cancel)
                .await;
        }
        self.start_local(spec, &token, deadline, cancel).await
    }
}

impl Headless {
    /// The Superkit copy a local session may take workflows from: the managed package it was
    /// launched with, else the owner's own copy where the config names one. Ordinary work only.
    fn local_workflow_source(
        &self,
        role: crate::omp::tools::Role,
        package: Option<PathBuf>,
    ) -> Option<WorkflowSource> {
        if role != crate::omp::tools::Role::Lane {
            return None;
        }
        package.map(WorkflowSource::Managed).or_else(|| {
            let configured = self.config.borrow().sessions.superkit_local_path.is_some();
            configured.then(|| WorkflowSource::Local(self.config.clone()))
        })
    }

    /// What every session of this runtime is bound with: its own deadline, cancellation and
    /// local ownership, and the hub's spend phrases, latency ring and bridge registry.
    fn settings(
        &self,
        deadline: tokio::time::Instant,
        cancel: watch::Receiver<bool>,
        ownership: Option<super::lead::ownership::Ownership>,
        workflow_source: Option<WorkflowSource>,
    ) -> Settings {
        let local = matches!(workflow_source, Some(WorkflowSource::Local(_)));
        Settings {
            spend_phrases: self.spend_phrases.clone(),
            agent_start: self.agent_start.clone(),
            links: Arc::clone(&self.links),
            deadline: Some(deadline),
            cancel: Some(cancel),
            ownership,
            model_store: Some(self.store.clone()),
            workflow_store: workflow_source.as_ref().map(|_| self.store.clone()),
            workflow_source,
            workflow_flags: Workflow::ALL
                .into_iter()
                .filter(|w| !local || w.runs_from_local_copy())
                .filter(|w| {
                    let flag = match w {
                        Workflow::Super => "super-disabled",
                        Workflow::Orchestrate | Workflow::Workflowz | Workflow::Jevify => {
                            return true;
                        }
                        _ => "super-workflows-disabled",
                    };
                    !self.extra_flags.iter().any(|arg| {
                        arg.strip_prefix("--").is_some_and(|arg| {
                            arg == flag || arg.split_once('=').is_some_and(|(key, _)| key == flag)
                        })
                    })
                })
                .collect(),
        }
    }

    /// Do not spend the child's startup deadline scanning old diagnostics.
    fn prune_session_logs(&self) {
        let (state, logs) = (self.state.clone(), self.logs.clone());
        drop(crate::sys::blocking(move || {
            if let Err(error) = super::lead::ownership::prune_stderr(&state, &logs) {
                log::warn("session stderr cleanup failed", &[("error", &error)]);
            }
        }));
    }

    /// The start on this machine: OMP as the hub's own child, with its stderr logged and its PID
    /// adopted by the session's role. Spawn, the rpc stream and binding spend the one deadline.
    async fn start_local(
        &self,
        spec: StartSpec,
        token: &str,
        deadline: tokio::time::Instant,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<(Arc<Session>, Started), StartError> {
        let role = spec.tool_role();
        let overlay =
            crate::omp::launch::session_overlay(&self.state, role, &self.exe, &spec.cwd, None)
                .await;
        super::startup::check_spawn_cancel(&cancel)?;
        let mut pins = crate::omp::launch::policy_env(&overlay).map_err(StartError::Refused)?;
        let (package, deadline) = self
            .prepare_local_superkit(&spec, deadline, &mut cancel)
            .await?;
        super::startup::check_spawn_cancel(&cancel)?;
        pins.push(crate::omp::launch::superkit_pin(package.is_some()));
        let mut argv = Launch {
            exe: &self.exe,
            model: &spec.model,
            thinking: spec.thinking.as_deref(),
            target: &spec.target,
            overlay: &overlay,
            instructions: spec.instructions.as_deref(),
            superkit: package.as_ref().map(|p| p.path.as_path()),
            extra: &self.extra_flags,
            role,
        }
        .argv();
        crate::omp::launch::analyzer::attach(&mut argv, &self.state, None);
        let env = session_env(&self.credentials, &self.socket, token, pins);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        crate::sys::fs::ensure_private_dir(&self.logs)
            .map_err(|e| StartError::Refused(e.to_string()))?;
        let stderr = self.logs.join(format!("session-{}.err", spec.handle));
        let ownership = super::lead::ownership::Ownership::prepare(&self.state, &spec.handle)
            .map_err(StartError::Refused)?;
        ownership
            .identify(spec.expected_id.as_deref(), None)
            .map_err(StartError::Refused)?;
        self.prune_session_logs();
        let mut child =
            match command::attach(&argv, Some(&spec.cwd), &env, Some(&stderr), STDERR_CAP) {
                Ok(child) => child,
                Err(error) => {
                    ownership
                        .finished(Cleanup::NotSpawned)
                        .map_err(StartError::Refused)?;
                    return Err(StartError::Refused(error.to_string()));
                }
            };
        if let Err(detail) = self
            .register_local_process(&ownership, child.pid(), &spec)
            .await
        {
            return Err(local_cleanup::finish(
                child,
                &ownership,
                local_cleanup::Failure {
                    stage: StartupStage::Spawn,
                    outcome: StartupOutcome::Rejected,
                    detail,
                },
            )
            .await);
        }
        let (Some(stdin), Some(stdout)) = (child.take_stdin(), child.take_stdout()) else {
            return Err(local_cleanup::finish(
                child,
                &ownership,
                local_cleanup::Failure {
                    stage: StartupStage::Spawn,
                    outcome: StartupOutcome::Rejected,
                    detail: "OMP's pipes are not available".into(),
                },
            )
            .await);
        };
        let (tx, rx) = mpsc::channel(EVENT_QUEUE);
        let rpc = match Rpc::connect_supervised(
            stdout,
            stdin,
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            Some(tx),
            cancel.clone(),
        )
        .await
        {
            Ok(rpc) => rpc,
            Err(e) => {
                let cancelled = *cancel.borrow_and_update();
                return Err(local_cleanup::finish(
                    child,
                    &ownership,
                    local_cleanup::Failure::rpc(&e, cancelled),
                )
                .await);
            }
        };
        let source = self.local_workflow_source(role, package.map(|p| p.path));
        let settings = self.settings(deadline, cancel, Some(ownership), source);
        Session::bind(rpc, rx, Proc::Child(Box::new(child)), spec, settings).await
    }

    /// A hosted process and its descendants remain in their session's role on the control pipe.
    pub(super) async fn register_local_process(
        &self,
        ownership: &super::lead::ownership::Ownership,
        pid: Option<u32>,
        spec: &StartSpec,
    ) -> Result<(), String> {
        #[cfg(unix)]
        if let Some(pid) = pid {
            self.links.adopt(pid, &spec.handle, spec.role);
        }
        ownership.spawned(pid).await?;
        #[cfg(windows)]
        {
            let (pid, birth) = ownership
                .born()
                .ok_or("OMP process identity could not be verified")?;
            self.links
                .adopt_instance(pid, Some(birth), &spec.handle, spec.role);
        }
        Ok(())
    }

    /// The same start on a worker (design 2.1): its own OMP, spawned over the worker stream for the
    /// spec's handle as its attempt token, with the overlay and instructions copied to its root, its
    /// session under `<root>/sessions`, no hub credentials, and its bridge on the worker's socket.
    /// No PID is adopted: nothing of a remote session acts on this machine. The shared deadline and
    /// cancellation govern it end to end; a failure after the spawn waits for the worker's exit
    /// acknowledgement, which alone proves the attempt ended.
    async fn start_remote(
        &self,
        spec: StartSpec,
        worker: &str,
        token: &str,
        deadline: tokio::time::Instant,
        cancel: watch::Receiver<bool>,
    ) -> Result<(Arc<Session>, Started), StartError> {
        let owner = super::lead::ownership::Ownership::prepare(&self.state, &spec.handle)
            .map_err(StartError::Refused)?;
        owner
            .identify(spec.expected_id.as_deref(), Some(worker))
            .map_err(StartError::Refused)?;
        // The bound session takes the journal and records its end there; a failed start does here.
        let mut owner = Some(owner);
        let result = self
            .bind_remote(spec, worker, token, deadline, cancel, &mut owner)
            .await;
        match (result, owner) {
            (Err(error), Some(owner)) => Err(record_remote_failure(error, &owner)),
            (result, _) => result,
        }
    }

    async fn bind_remote(
        &self,
        spec: StartSpec,
        worker: &str,
        token: &str,
        deadline: tokio::time::Instant,
        mut cancel: watch::Receiver<bool>,
        owner: &mut Option<super::lead::ownership::Ownership>,
    ) -> Result<(Arc<Session>, Started), StartError> {
        let RemoteLaunch {
            link,
            argv,
            env,
            workflow_package,
            deadline,
        } = Box::pin(self.remote_launch(&spec, worker, token, deadline, &mut cancel)).await?;
        let cwd = spec.cwd.display().to_string();
        // Once the request may have reached the worker, a deadline or cancellation is unknown
        // ownership, not a refusal. The durable token remains available for reconciliation.
        let unanswered = |outcome| StartError::Startup {
            stage: StartupStage::Spawn,
            outcome,
            cleanup: Cleanup::Unknown,
            detail: format!(
                "{worker}: spawn of attempt {} was not acknowledged; held for reconciliation",
                spec.handle
            ),
        };
        let spawned = tokio::select! {
            biased;
            () = super::startup::cancelled(&mut cancel) => Err(unanswered(StartupOutcome::Cancelled)),
            result = tokio::time::timeout_at(deadline, link.spawn(&argv, &cwd, &env, &spec.handle, spec.expected_id.as_deref(), spec.workspace.as_ref())) =>
                result.map_err(|_| unanswered(StartupOutcome::Timeout))?
                    .map_err(|error| spawn_failed(worker, error)),
        }?;
        let crate::worker::link::Spawned {
            channel,
            stream,
            hold,
            exit,
        } = spawned;
        let remote = Remote {
            worker: worker.to_string(),
            channel,
            hold,
            exit,
        };
        let (read, write) = tokio::io::split(stream);
        let (tx, rx) = mpsc::channel(EVENT_QUEUE);
        let rpc = match Rpc::connect_supervised(
            read,
            write,
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            Some(tx),
            cancel.clone(),
        )
        .await
        {
            Ok(rpc) => rpc,
            Err(e) => {
                let cancelled = *cancel.borrow_and_update();
                return Err(remote
                    .finish(local_cleanup::Failure::rpc(&e, cancelled))
                    .await);
            }
        };
        let source = workflow_package.map(WorkflowSource::Managed);
        let settings = self.settings(deadline, cancel, owner.take(), source);
        Session::bind(rpc, rx, Proc::Remote(Box::new(remote)), spec, settings).await
    }

    /// Complete required worker setup, then optionally prepare the package, before any spawn.
    async fn remote_launch(
        &self,
        spec: &StartSpec,
        worker: &str,
        token: &str,
        deadline: tokio::time::Instant,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<RemoteLaunch, StartError> {
        let not_spawned = |outcome, detail: String| StartError::Startup {
            stage: StartupStage::Spawn,
            outcome,
            cleanup: Cleanup::NotSpawned,
            detail,
        };
        // No session OMP runs on the worker before `spawn`, so either ends preparation outright.
        let prepared = tokio::select! {
            biased;
            () = super::startup::cancelled(cancel) => Err(not_spawned(
                StartupOutcome::Cancelled,
                "startup cancelled before spawn".into(),
            )),
            prepared = tokio::time::timeout_at(deadline, self.prepare_remote(spec, worker)) => {
                prepared.unwrap_or_else(|_| Err(not_spawned(
                    StartupOutcome::Timeout,
                    format!("{worker}: the startup deadline passed before spawn"),
                )))
            }
        };
        let PreparedRemote {
            link,
            target,
            overlay,
            instructions,
            mut pins,
        } = prepared?;
        let role = spec.tool_role();
        let (superkit, deadline) = super::startup::outside_stock_budget(deadline, async {
            tokio::select! {
                biased;
                () = super::startup::cancelled(cancel) => Err(not_spawned(
                    StartupOutcome::Cancelled,
                    "startup cancelled before spawn".into(),
                )),
                package = self.prepare_remote_superkit(&link, role) => Ok(package),
            }
        })
        .await?;
        super::startup::check_spawn_cancel(cancel)?;
        let argv = Launch {
            exe: &self.exe,
            model: &spec.model,
            thinking: spec.thinking.as_deref(),
            target: &target,
            overlay: &overlay,
            instructions: instructions.as_deref(),
            superkit: superkit.as_deref(),
            extra: &self.extra_flags,
            role,
        }
        .argv();
        // Only the worker's OMP profile and logins, with pins that outrank its own `.env`.
        pins.push(crate::omp::launch::superkit_pin(superkit.is_some()));
        Ok(RemoteLaunch {
            link,
            argv,
            env: worker_env(token, pins),
            workflow_package: superkit.filter(|_| role == crate::omp::tools::Role::Lane),
            deadline,
        })
    }

    /// What a start on `worker` runs. No session OMP runs yet, so a failure is a refusal.
    async fn prepare_remote(
        &self,
        spec: &StartSpec,
        worker: &str,
    ) -> Result<PreparedRemote, StartError> {
        let refused = |e: String| StartError::Refused(format!("{worker}: {e}"));
        let link = crate::worker::link::connect(worker)
            .await
            .map_err(refused)?;
        if let Some(identity) = &spec.workspace {
            link.verify_workspace(identity, &spec.cwd)
                .await
                .map_err(refused)?;
        }
        // The overlay and instructions go to the worker root's `settings`, under the same names.
        let there = |local: &Path| {
            link.root_path(&[
                std::ffi::OsStr::new("settings"),
                local.file_name().unwrap_or_default(),
            ])
        };
        let role = spec.tool_role();
        let overlay = crate::omp::launch::session_overlay(
            &self.state,
            role,
            &self.exe,
            &spec.cwd,
            Some((&link, spec.workspace.as_ref())),
        )
        .await;
        let (overlay_there, instructions_there) =
            (there(&overlay), spec.instructions.as_deref().map(there));
        let read = |local: &Path| {
            std::fs::read(local).map_err(|e| refused(format!("{}: {e}", local.display())))
        };
        // The pins come from the very overlay bytes the worker gets.
        let overlay_bytes = read(&overlay)?;
        let pins = crate::omp::launch::pins(&overlay, &overlay_bytes).ok_or_else(|| {
            refused(format!(
                "{}: not a complete hosted overlay",
                overlay.display()
            ))
        })?;
        link.write(&overlay_there.display().to_string(), &overlay_bytes)
            .await
            .map_err(refused)?;
        for (local, remote) in spec.instructions.iter().zip(instructions_there.iter()) {
            link.write(&remote.display().to_string(), &read(local)?)
                .await
                .map_err(refused)?;
        }
        let target = match &spec.target {
            Target::Fresh(dir) => {
                let remote = link.root_path(&[
                    std::ffi::OsStr::new("sessions"),
                    dir.file_name().unwrap_or_default(),
                ]);
                link.create_session_dir(&remote).await.map_err(refused)?;
                Target::Fresh(remote)
            }
            Target::Resume(file) => match crate::worker::split_remote(file) {
                Some((w, path)) if w == worker && link.path_is_absolute(path) => {
                    Target::Resume(PathBuf::from(path))
                }
                _ => return Err(refused("the session file is not on this worker".into())),
            },
        };
        Ok(PreparedRemote {
            link,
            target,
            overlay: overlay_there,
            instructions: instructions_there,
            pins,
        })
    }

    /// Verify the local package without spending the stock launch or recovery cleanup budget.
    async fn prepare_local_superkit(
        &self,
        spec: &StartSpec,
        deadline: tokio::time::Instant,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<(Option<superkit::Package>, tokio::time::Instant), StartError> {
        super::startup::outside_stock_budget(
            deadline,
            superkit::selected_for_omp(
                &self.store,
                &self.state,
                spec.tool_role(),
                &self.exe,
                &self.superkit_activation,
                cancel,
            ),
        )
        .await
    }

    /// Selection and worker preparation are optional and independently bounded.
    async fn prepare_remote_superkit(
        &self,
        link: &crate::worker::link::Link,
        role: crate::omp::tools::Role,
    ) -> Option<PathBuf> {
        let prepare = async {
            let Some(package) = superkit::selected(&self.store, &self.state, role).await else {
                return Ok(None);
            };
            link.prepare_superkit(&package).await.map(Some)
        };
        tokio::time::timeout(superkit::WORKER_PREPARE_LIMIT, prepare)
            .await
            .unwrap_or_else(|_| Err("the worker preparation deadline passed".into()))
            .inspect_err(|reason| {
                log::warn(
                    "starting worker OMP without managed Superkit",
                    &[("worker", &link.name), ("reason", reason)],
                );
            })
            .ok()
            .flatten()
    }
}

/// The required worker setup before optional package preparation.
struct PreparedRemote {
    link: Arc<crate::worker::link::Link>,
    target: Target,
    overlay: PathBuf,
    instructions: Option<PathBuf>,
    pins: Vec<(&'static str, String)>,
}

struct RemoteLaunch {
    link: Arc<crate::worker::link::Link>,
    argv: Vec<String>,
    env: Vec<(String, String)>,
    workflow_package: Option<PathBuf>,
    deadline: tokio::time::Instant,
}

/// The start error of a `spawn` that gave no attempt to talk to, with what its answer proves about
/// a process for the attempt token.
fn spawn_failed(worker: &str, error: crate::worker::link::SpawnError) -> StartError {
    use crate::worker::link::SpawnError;
    match error {
        SpawnError::Refused(why) => StartError::Refused(format!("{worker}: {why}")),
        SpawnError::Ended { detail, state } => StartError::Startup {
            stage: StartupStage::Spawn,
            outcome: StartupOutcome::Rejected,
            cleanup: super::lead::ownership::worker_cleanup(&state),
            detail: format!("{worker}: {detail} ({state:?})"),
        },
        SpawnError::Unanswered(why) => StartError::Startup {
            stage: StartupStage::Spawn,
            outcome: StartupOutcome::Rejected,
            cleanup: Cleanup::Unknown,
            detail: format!("{worker}: {why}; only the attempt token can tell whether OMP runs"),
        },
    }
}

/// A journal write failure must never change what the worker proved about the attempt.
fn record_remote_failure(
    mut error: StartError,
    owner: &super::lead::ownership::Ownership,
) -> StartError {
    let (cleanup, detail) = match &mut error {
        StartError::Startup {
            cleanup, detail, ..
        } => (*cleanup, detail),
        StartError::Refused(detail) => (Cleanup::NotSpawned, detail),
    };
    if let Err(why) = owner.finished(cleanup) {
        detail.push_str("; startup journal not saved: ");
        detail.push_str(&why);
    }
    error
}

/// The Superkit copy a session's process runs, fixed when it started.
enum WorkflowSource {
    /// The verified package Cataly passed to OMP.
    Managed(PathBuf),
    /// The owner's own copy, which OMP loaded by itself. The config names its folder.
    Local(watch::Receiver<Arc<Config>>),
}

/// Per-session settings that are not part of the start spec.
#[derive(Default)]
pub(crate) struct Settings {
    pub(crate) spend_phrases: Vec<String>,
    pub(crate) agent_start: Latency,
    /// The bridge registry, which carries the session's model query (HOST req. 27).
    pub(crate) links: Arc<Links>,
    deadline: Option<tokio::time::Instant>,
    cancel: Option<watch::Receiver<bool>>,
    ownership: Option<super::lead::ownership::Ownership>,
    /// The session store shared by model recovery and journal boundary tracking.
    model_store: Option<Store>,
    workflow_store: Option<Store>,
    workflow_source: Option<WorkflowSource>,
    workflow_flags: Vec<Workflow>,
}

impl Settings {
    /// An OMP that refuses the filter keeps sending every event, which the session ignores.
    fn events(&self) -> Vec<String> {
        let mut events: Vec<_> = SESSION_EVENTS.iter().map(|e| (*e).to_owned()).collect();
        if self.workflow_store.is_some() {
            events.push("available_commands_update".into());
        }
        events
    }
}

/// The one inbox wake still eligible for proof that OMP never invoked the lead.
struct PendingWake {
    request: String,
    delivery: String,
}

/// Only the live session knows how an opening maps back to OMP. Snapshots and events
/// carry just the public dialog, so a command copied earlier cannot follow a reused ID.
struct PendingDialog {
    public: Dialog,
    wire_id: Option<String>,
}

impl PendingDialog {
    fn new(mut public: Dialog, view: u64, opened: u64) -> Self {
        // Reserve this namespace even for other kinds: an OMP ID equal to a previous
        // public choice must not make that old command valid again.
        const PREFIX: &str = "cly-";
        public.opened = opened;
        let wire_id = (matches!(
            public.kind,
            DialogKind::Confirm | DialogKind::Select | DialogKind::Approval
        ) || public.id.starts_with(PREFIX))
        .then(|| {
            let id = format!("{PREFIX}{}-{view:x}-{opened:x}", super::random_hex(12));
            std::mem::replace(&mut public.id, id)
        });
        Self { public, wire_id }
    }

    fn wire_id(&self) -> &str {
        self.wire_id.as_deref().unwrap_or(&self.public.id)
    }
}

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct State {
    bound: Option<(String, String)>,
    latest: Option<ReadState>,
    fresh: bool,
    fault: Option<String>,
    /// What the model check at binding found, until a model change is confirmed (O11).
    model_check: Option<String>,
    pending: Option<Box<changes::Pending>>,
    stopping: bool,
    stop: Option<StopRecord>,
    dialogs: Vec<PendingDialog>,
    ring: Ring,
    turn: super::Turn,
    /// A run ended since the last idle readback; `Some(true)` requires a transcript even if none
    /// has existed yet. OMP can leave a first run with no durable assistant message as a draft.
    turn_done: Option<bool>,
    transcript_seen: bool,
    quota_blocked: Option<String>,
    /// OMP refused a request at the cost cap and it was told, until a model answer comes after it.
    cost_capped: bool,
    /// Inputs written to OMP so far, counted before each write: a run's end, read on the event
    /// task, always sees the inputs written before it, however soon after the write it comes.
    inputs: u64,
    pending_wake: Option<PendingWake>,
    /// A new command acknowledgement isn't recovery; the next agent start is.
    wake_refusal: Option<Arc<super::WakeRefusal>>,
    /// A follow-up may already be queued when the previous run fails. Its delivery
    /// distinguishes two failures even when they see the same write count.
    failure_told: Option<(u64, Option<String>)>,
    /// The fallback OMP moved to and the hub reported, until the requested model is back.
    fallback: Option<ActiveFallback>,
    /// OMP's latest fallback report, until a readback shows its model in use.
    fallback_report: Option<RetryFallbackAppliedEvent>,
    /// The launch selector until a verified model change replaces it.
    requested_model: String,
    /// What OMP resolved the expected selector to, as the bridge proved it.
    resolution: Option<Resolution>,
    /// The unexpected model already reported, so one model is reported once (DESIGN 6.1).
    unexpected: Option<String>,
    workflows: Vec<Workflow>,
    log: super::EventLog,
}

impl State {
    fn model_session(&self) -> Option<&ReadState> {
        self.latest.as_ref().filter(|s| {
            self.bound
                .as_ref()
                .is_some_and(|(id, _)| id == &s.session_id)
                && self.fault.is_none()
                && !self.stopping
                && self.stop.is_none()
        })
    }

    fn check_model_session(&self, target: ChangeTarget<'_>) -> Result<(), String> {
        target.check_session(self.model_session().map(|s| s.session_id.as_str()))
    }

    /// Whether the session is idle as the hub reads it: OMP's readback, or a turn its own interrupt
    /// ended while nothing streams and nothing is queued.
    fn idle(&self) -> bool {
        self.latest
            .as_ref()
            .is_some_and(|s| s.quiet() && (s.settled || self.turn.background()))
    }

    /// OMP's own reading: nothing runs, nothing is queued and OMP is settled. A turn the hub's own
    /// interrupt ended is over for input ([`State::idle`]), but the work it left running is not, so
    /// a close waits for this (HOST req. 62).
    fn settled(&self) -> bool {
        self.latest.as_ref().is_some_and(ReadState::idle)
    }

    fn background_pending(&self) -> bool {
        self.turn.background() && !self.settled()
    }

    fn idle_for_model(&self, target: Option<ChangeTarget<'_>>) -> Result<&ReadState, String> {
        if let Some(target) = target {
            self.check_model_session(target)?;
        }
        if self.stopping || self.stop.is_some() {
            return Err("the session is stopping".into());
        }
        if self.fault.is_some() || !self.dialogs.is_empty() {
            return Err("the session is held".into());
        }
        let state = self
            .latest
            .as_ref()
            .filter(|_| self.fresh)
            .ok_or("the session state changed; retry after a fresh readback")?;
        if self.idle() {
            return Ok(state);
        }
        let reason = if state.queued > 0 {
            "OMP still has queued messages"
        } else if state.foreground {
            "OMP is streaming or compacting"
        } else {
            "OMP has not reported settlement"
        };
        Err(format!(
            "the session is not idle ({reason}); retry the model change when the current turn and queued work have finished"
        ))
    }
}

/// The readback that confirmed a fallback, with base ID and upstream compared separately.
struct ActiveFallback {
    base: String,
    upstream: Option<String>,
    notice: OnFallback,
}

impl ActiveFallback {
    fn matches(&self, live: ModelState<'_>) -> bool {
        live.model == Some(self.base.as_str()) && live.upstream == self.upstream.as_deref()
    }
}

/// Who ended the child.
pub(crate) enum Proc {
    Child(Box<Attached>),
    /// OMP on a worker: the end of its channel's input closes it there by the same rule.
    Remote(Box<Remote>),
    /// Tests: the transport is in-process and ends with the fake.
    #[cfg(test)]
    Fake,
}

/// A session's OMP on a worker.
pub(crate) struct Remote {
    worker: String,
    channel: u32,
    /// Keeps the worker connection in use while the session lives.
    hold: crate::worker::link::LaneHold,
    /// The worker's acknowledgement once it reaped the OMP: the only proof it ended.
    exit: crate::worker::link::ExitWait,
}

impl Remote {
    /// How the worker says the OMP ended, its input already closed: the acknowledgement within the
    /// stop budget (end of input, 15 s, TERM, 5 s, KILL on the worker), else KILL from here and
    /// [`KILL_GRACE`] more. Returns the state and whether KILL was needed. A disconnect, an EOF or
    /// silence is never a reap.
    async fn reaped(&mut self) -> (crate::worker::attempt::AttemptState, bool) {
        // Reserve the stdin-shutdown second. Signal delivery and the final acknowledgement
        // consume the same remaining cleanup budget, never independent trailing timers.
        let until = tokio::time::Instant::now()
            + super::startup::STARTUP_CLEANUP_BUDGET.saturating_sub(Duration::from_secs(1));
        let grace = until - KILL_GRACE;
        if let Ok(state) = tokio::time::timeout_at(grace, self.exit.wait()).await {
            return (state, false);
        }
        let _ = tokio::time::timeout_at(until, self.hold.link().signal(self.channel, "KILL")).await;
        let state = tokio::time::timeout_at(until, self.exit.wait())
            .await
            .unwrap_or_else(|_| crate::worker::attempt::AttemptState::Unknown {
                reason: format!(
                    "no exit acknowledgement from {} within the cleanup budget",
                    self.worker
                ),
            });
        (state, true)
    }

    /// A startup failure after the spawn, once the worker answered for the attempt.
    async fn finish(mut self, failure: local_cleanup::Failure) -> StartError {
        let (state, _) = self.reaped().await;
        StartError::Startup {
            stage: failure.stage,
            outcome: failure.outcome,
            cleanup: super::lead::ownership::worker_cleanup(&state),
            detail: format!(
                "{} on {} (worker cleanup of attempt {}: {state:?})",
                failure.detail,
                self.worker,
                self.exit.attempt()
            ),
        }
    }
}

struct Inner {
    handle: String,
    role: Role,
    cwd: String,
    started_ms: i64,
    view: u64,
    pid: Option<u32>,
    /// The worker the OMP runs on: its session file is recorded as `worker:<name>:<path>`.
    worker: Option<String>,
    rpc: Rpc,
    proc: AsyncMutex<Option<Proc>>,
    state: Mutex<State>,
    snapshot: watch::Sender<Arc<Snapshot>>,
    events: broadcast::Sender<(u64, SessionEvent)>,
    busy: AsyncMutex<()>,
    /// Only one explicit switch may wait for the lead's turn to finish.
    model_change: AsyncMutex<()>,
    readback_gate: AsyncMutex<()>,
    readbacks: AtomicU64,
    readback_queued: AtomicBool,
    settings: Settings,
}

/// A headless session.
pub(crate) struct Session {
    inner: Arc<Inner>,
}

fn wire_name<'a, T: Deserialize<'a>>(name: &'a str) -> Result<T, serde_json::Error> {
    T::deserialize(StrDeserializer::new(name))
}

fn stop_reason(message: &Value) -> Option<StopReason> {
    wire_name(message["stopReason"].as_str()?).ok()
}

/// How a run OMP ended for good failed: its last assistant message stopped on an error (OMP's
/// retries and fallbacks are over once the run ends). `.0` is OMP's error, masked and on one line;
/// `.1` the inbox deliveries, not request tags quoted in their bodies; `.2` whether the provider
/// refused the turn or its content filter blocked it ([`filtered`]).
/// An interrupt or the cost cap ends a run `aborted`,
/// which is told elsewhere or not at all.
fn run_failure(frame: &Value) -> Option<(String, Vec<String>, bool)> {
    let messages = frame.get("messages")?.as_array()?;
    let last = messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))?;
    if stop_reason(last)? != StopReason::Error {
        return None;
    }
    let why = last
        .get("errorMessage")
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
        .unwrap_or("the model request failed");
    let inputs = messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .filter_map(|m| {
            let content = m.get("content")?;
            let text = content.as_str().or_else(|| {
                content
                    .as_array()?
                    .iter()
                    .find(|part| part.get("type").and_then(Value::as_str) == Some("text"))?
                    .get("text")?
                    .as_str()
            })?;
            // Managed workflows fence the original batch. Only its first marker counts.
            text.lines()
                .find_map(super::inbox::delivery_id)
                .filter(|id| id.len() <= 32)
                .map(str::to_owned)
        })
        .collect();
    let message = crate::jobs::event::one_line(
        &crate::sys::secrets::mask(why),
        crate::jobs::event::TEXT_MAX,
    );
    let refused = filtered(last, &message);
    Some((message, inputs, refused))
}

/// How OMP words a provider's refusal or content filter in `errorMessage`, lowercased: OpenAI-style
/// `finish_reason: content_filter` and `incomplete: content_filter`, Gemini's and Bedrock's
/// "blocked by content filters" and guardrails, Anthropic's "flagged by safety filters" and its
/// cyber safeguards. A refusal (`Refusal (cyber): ...`) starts with its own word.
const FILTERED: [&str; 7] = [
    "finish_reason: content_filter",
    "incomplete: content_filter",
    "blocked by content filter",
    "flagged by safety filter",
    "guardrail_intervened",
    "cyber_policy",
    "safeguards flagged",
];

/// Prefer OMP's structured reason. Match a provider outcome rather than an arbitrary mention
/// of a guardrail or filter in a configuration error.
fn filtered(message: &Value, why: &str) -> bool {
    if matches!(
        message.pointer("/stopDetails/type").and_then(Value::as_str),
        Some("content_filter" | "refusal")
    ) {
        return true;
    }
    let cause = super::fallback_cause(why);
    let kind = cause.split_once(" (").map_or(cause, |(kind, _)| kind);
    if kind.eq_ignore_ascii_case("refusal") || kind.eq_ignore_ascii_case("content_filter") {
        return true;
    }
    let why = why.to_ascii_lowercase();
    FILTERED.iter().any(|p| why.contains(p))
}

/// A provider code takes precedence over prose. Without one, match the *subject* of
/// the failure, not a suffix shared by context, disk and other local limits.
fn is_usage_limit(code: Option<&str>, message: Option<&str>) -> bool {
    static USAGE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?ix)
            (?:^|:\s*"?|[.!?]\s+)\s*(?:(?:http\s+)?(?:402|429)\s+)?
            (?:
                (?:your\s+)?(?:(?:provider|account|api|plan|usage|weekly|monthly)\s+)?
                (?:usage[\s_-]limit|quota|allowance|credits)
                (?:\s+(?:has\s+been|have\s+been|is|are))?[\s_-]+(?:reached|exceeded|exhausted)\b
              | (?:you(?:['’]ve|\s+have)?\s+)?(?:hit|reached|exceeded|exhausted)\s+
                (?:your|the)\s+(?:(?:current|plan|weekly|monthly)\s+)?
                (?:(?:chatgpt\s+)?usage[\s-]limit|quota|allowance|credits)\b
              | insufficient[\s_]+(?:quota|credits)\b
              | (?:your\s+)?credit\s+balance\s+is\s+too\s+low\b
              | usage[\s_-]limit\s*(?:$|[.!?:"])
            )"#,
        )
        .ok()
    });
    match code {
        Some(code) => matches!(
            code,
            "usage_limit"
                | "usage_limit_reached"
                | "usage_limit_exceeded"
                | "usage_not_included"
                | "quota_exceeded"
                | "quota_exhausted"
                | "insufficient_quota"
                | "insufficient_credits"
                | "credits_exhausted"
                | "allowance_exhausted"
        ),
        None => message.is_some_and(|text| USAGE.as_ref().is_none_or(|usage| usage.is_match(text))),
    }
}

/// Whether a fallback reason names a usage or rate limit of the model OMP left (`429
/// rate_limit_error`, `usage_limit_reached` read with spaces): the cooldown OMP then holds ends the
/// fallback (see [`OnFallback::limit`]).
fn limit_reached(reason: &str) -> bool {
    static RATE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?ix)
            (?:^|:\s*"?|[.!?]\s+)\s*(?:(?:http\s+)?429\s+)?
            (?:
                rate[\s_-]limit(?:[\s_-](?:error|exceeded|reached)\b|\s*(?:$|[.!?:"]))
              | too\s+many\s+requests\b
              | (?:this\s+request\s+would\s+exceed|you(?:['’]ve|\s+have)?\s+(?:hit|reached|exceeded))
                \s+your\s+(?:account['’]s\s+)?rate[\s-]limit\b
            )"#,
        )
        .ok()
    });
    is_usage_limit(None, Some(reason)) || RATE.as_ref().is_none_or(|rate| rate.is_match(reason))
}

fn state_reply(reply: omp_rpc::RpcResponse) -> Result<ReadState, String> {
    if !reply.success {
        return Err(format!(
            "OMP refused get_state: {}",
            reply.error.unwrap_or_default()
        ));
    }
    read_state(reply.data.as_ref())
        .ok_or_else(|| "get_state answered without a session identity".into())
}

enum BindFailure {
    Rpc(RpcError),
    Invalid(String),
    Cancelled,
}

impl Session {
    /// Runs the start handshake over a connected rpc stream (HOST req. 23-28) and starts the event
    /// task. On failure the child is closed.
    pub(crate) async fn bind(
        rpc: Rpc,
        events: mpsc::Receiver<Value>,
        proc: Proc,
        spec: StartSpec,
        settings: Settings,
    ) -> Result<(Arc<Self>, Started), StartError> {
        let (pid, worker) = match &proc {
            Proc::Child(c) => (c.pid(), None),
            Proc::Remote(r) => (None, Some(r.worker.clone())),
            #[cfg(test)]
            Proc::Fake => (None, None),
        };
        let now = now_ms();
        let inner = Arc::new(Inner {
            handle: spec.handle.clone(),
            role: spec.role,
            cwd: spec.cwd.display().to_string(),
            started_ms: now,
            view: super::next_view(),
            pid,
            worker,
            rpc,
            proc: AsyncMutex::new(Some(proc)),
            state: Mutex::new(State {
                requested_model: spec.model.clone(),
                quota_blocked: spec.quota_blocked.clone(),
                ..State::default()
            }),
            snapshot: Snapshot::channel(&spec, RuntimeKind::Headless, now),
            events: broadcast::channel(super::EVENT_KEEP).0,
            busy: AsyncMutex::new(()),
            model_change: AsyncMutex::new(()),
            readback_gate: AsyncMutex::new(()),
            readbacks: AtomicU64::new(0),
            readback_queued: AtomicBool::new(false),
            settings,
        });
        crate::sys::spawn_detached(event_loop(Arc::clone(&inner), events));
        let session = Arc::new(Self { inner });
        let deadline = session
            .inner
            .settings
            .deadline
            .unwrap_or_else(|| tokio::time::Instant::now() + STARTUP_BUDGET);
        let (_keep, never_cancel) = watch::channel(false);
        let mut cancel = session
            .inner
            .settings
            .cancel
            .clone()
            .unwrap_or(never_cancel);
        // The bridge can still be pending after both identity replies. An EOF or a lost
        // frame during that wait ends the attempt; it is not a missing model proof.
        let mut states = session.states();
        let bound = tokio::select! {
            biased;
            () = super::startup::cancelled(&mut cancel) => Err(BindFailure::Cancelled),
            Some(reason) = async {
                states.wait_for(|s| s.reason.is_some()).await.ok()?.reason.clone()
            } => Err(BindFailure::Invalid(reason)),
            result = tokio::time::timeout_at(deadline, session.handshake(&spec, deadline)) => result
                .unwrap_or(Err(BindFailure::Rpc(RpcError::Timeout("startup deadline")))),
        };
        let bound = bound.and_then(|started| {
            if tokio::time::Instant::now() < deadline {
                Ok(started)
            } else {
                Err(BindFailure::Rpc(RpcError::Timeout("startup deadline")))
            }
        });
        match bound {
            Ok(started) => Ok((session, started)),
            Err(failure) => {
                let (outcome, reason) = match failure {
                    BindFailure::Rpc(error) => (
                        if matches!(error, RpcError::Timeout(_)) {
                            StartupOutcome::Timeout
                        } else {
                            StartupOutcome::Rejected
                        },
                        error.to_string(),
                    ),
                    BindFailure::Invalid(reason) => (StartupOutcome::Rejected, reason),
                    BindFailure::Cancelled => (
                        StartupOutcome::Cancelled,
                        "startup cancelled; owned process closed".into(),
                    ),
                };
                session.inner.fault(&reason);
                let stopped = session.inner.end("failed", Some(reason.clone())).await;
                Err(StartError::Startup {
                    stage: StartupStage::Binding,
                    outcome,
                    cleanup: stopped.cleanup,
                    detail: reason,
                })
            }
        }
    }

    async fn initial_state(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<ReadState, BindFailure> {
        let inner = &self.inner;
        let remaining = || deadline.saturating_duration_since(tokio::time::Instant::now());
        let _ = inner
            .rpc
            .call(SetAskDialogCommand { enabled: true }, remaining())
            .await;
        let _ = inner
            .rpc
            .call(
                SetEventFilterCommand {
                    events: Some(inner.settings.events()),
                },
                remaining(),
            )
            .await;
        let state = async || {
            let reply = inner
                .rpc
                .call(GetStateCommand {}, remaining())
                .await
                .map_err(BindFailure::Rpc)?;
            state_reply(reply).map_err(BindFailure::Invalid)
        };
        let first = state().await?;
        let second = state().await?;
        if first.session_id != second.session_id || first.session_file != second.session_file {
            return Err(BindFailure::Invalid(
                "two get_state answers named different sessions".into(),
            ));
        }
        if first.model_state() != second.model_state() {
            return Err(BindFailure::Invalid(
                "two get_state answers named different model/thinking settings".into(),
            ));
        }
        let absolute = match inner.proc.lock().await.as_ref() {
            Some(Proc::Remote(remote)) => remote.hold.link().path_is_absolute(&first.session_file),
            Some(_) => Path::new(&first.session_file).is_absolute(),
            None => return Err(BindFailure::Rpc(RpcError::Closed)),
        };
        if !absolute {
            return Err(BindFailure::Invalid(
                "OMP reported a transcript path that is not absolute".into(),
            ));
        }
        Ok(first)
    }

    async fn handshake(
        &self,
        spec: &StartSpec,
        deadline: tokio::time::Instant,
    ) -> Result<Started, BindFailure> {
        let inner = &self.inner;
        let first = self.initial_state(deadline).await?;
        // A worker's session file is recorded with its worker; the worker resolved its paths.
        let reported_file = inner.recorded(&first.session_file).into_owned();
        if let (Some(expected), Target::Resume(file)) = (&spec.expected_id, &spec.target) {
            let same = if let Some(worker) = &inner.worker {
                let reported = crate::worker::split_remote(Path::new(&reported_file));
                crate::worker::split_remote(file)
                    .is_some_and(|(name, path)| name == worker && reported == Some((name, path)))
            } else {
                let reported = std::fs::canonicalize(&first.session_file).ok();
                reported.is_some() && reported == std::fs::canonicalize(file).ok()
            };
            if &first.session_id != expected || !same {
                return Err(BindFailure::Invalid(format!(
                    "OMP resumed a different session: expected {expected} at {}, got {} at {}",
                    file.display(),
                    first.session_id,
                    reported_file
                )));
            }
        }
        // What OMP makes of the selector, from the session's own bridge, within the same deadline
        // (HOST req. 23, 27), less the moment binding needs after it. A live headless session
        // whose bridge cannot tell or never connects binds with an unverified model (O11).
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let connect_by = deadline - BIND_MARGIN.min(left);
        let proof = inner
            .settings
            .links
            .resolve_model(
                &inner.handle,
                Selection::Resolve {
                    selector: &spec.model,
                    thinking: spec.thinking.as_deref(),
                },
                (connect_by, deadline),
            )
            .await
            .map_err(|e| {
                if tokio::time::Instant::now() >= deadline {
                    BindFailure::Rpc(RpcError::Timeout("startup deadline"))
                } else {
                    BindFailure::Invalid(format!("model resolution: {e}"))
                }
            })?;
        let pending = inner
            .pending_at_start(spec, &first, &reported_file, &proof)
            .await
            .map_err(BindFailure::Invalid)?;
        let started = Started {
            session_id: first.session_id.clone(),
            file: reported_file,
            model: first.model.clone(),
            pid: inner.pid,
            // A headless session keeps working on the model OMP runs; the check is status (O11).
            held: None,
        };
        {
            let mut st = inner.lock();
            // The proof and a stream failure may have become ready on the same poll.
            if let Some(reason) = &st.fault {
                return Err(BindFailure::Invalid(reason.clone()));
            }
            if inner.rpc.closed() {
                return Err(BindFailure::Rpc(RpcError::Closed));
            }
            st.bound = Some((first.session_id.clone(), started.file.clone()));
            st.transcript_seen = inner.worker.is_none() && Path::new(&first.session_file).is_file();
            st.model_check = proof.hold(first.model_state());
            st.pending = pending;
            if let Proof::Resolved(mut r) = proof {
                r.record_headless_start(&spec.model, first.model_state());
                inner.settings.links.resolved(&inner.handle, r.clone());
                st.resolution = Some(r);
            }
            st.latest = Some(first);
            st.fresh = true;
            inner.publish(&mut st);
        }
        Ok(started)
    }

    fn begin(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, String> {
        self.inner
            .busy
            .try_lock()
            .map_err(|_| super::CHANGE_IN_FLIGHT.into())
    }

    async fn deliver_now(&self, d: Delivery, workflow: Option<Workflow>) -> DeliverOutcome {
        let inner = &self.inner;
        // A readback the caller made after asking stands unless an event made it stale since.
        let fresh = d.fresh && inner.lock().fresh;
        if !fresh && let Err(why) = inner.readback().await {
            return DeliverOutcome::NotReady(
                Inner::status_of(&inner.lock()).0,
                format!("no fresh readback: {why}"),
            );
        }
        let idle = {
            let st = inner.lock();
            let status = Inner::status_of(&st).0;
            if let Err(why) = ready_for(&st, &d.expected_session) {
                return DeliverOutcome::NotReady(status, why);
            }
            if let Err(outcome) = d.check(status, workflow) {
                return outcome;
            }
            status == Status::Idle
        };
        if idle && !d.steer {
            if let Err(reason) = self.leave_fallback().await {
                return DeliverOutcome::NotReady(self.snapshot().status, reason);
            }
            let st = inner.lock();
            if let Err(reason) = ready_for(&st, &d.expected_session) {
                return DeliverOutcome::NotReady(Inner::status_of(&st).0, reason);
            }
            if !st.fresh || !st.idle() {
                return DeliverOutcome::wrong_timing(Inner::status_of(&st).0);
            }
        }
        self.write_input(d, workflow, idle).await
    }

    async fn write_input(
        &self,
        d: Delivery,
        workflow: Option<Workflow>,
        idle: bool,
    ) -> DeliverOutcome {
        let inner = &self.inner;
        // Read only the original leading marker, before a managed workflow fences the batch.
        let wake = if inner.role == Role::Lead && idle && !d.steer {
            super::inbox::delivery_id(&d.text)
                .filter(|id| id.len() <= 32)
                .map(str::to_owned)
        } else {
            None
        };
        let marked = wake.is_some();
        let text = delivery_text(d.text, workflow, inner.settings.workflow_source.as_ref());
        let command = if d.steer {
            inner.rpc.prepare(&SteerCommand {
                message: text,
                images: None,
            })
        } else if idle {
            inner.rpc.prepare(&PromptCommand {
                message: text,
                images: None,
                streaming_behavior: Some(StreamingBehavior::FollowUp),
            })
        } else {
            inner.rpc.prepare(&FollowUpCommand {
                message: text,
                images: None,
            })
        };
        let prompt = command.kind == PromptCommand::NAME;
        // Keep the refusal from the write gate: a later snapshot may be idle for another reason.
        let mut withdrawn = None;
        let (result, written) = inner
            .rpc
            .call_at(command, RESPONSE_TIMEOUT, |request| {
                let mut st = inner.lock();
                if d.steer && d.timing == super::Timing::Working {
                    let status = Inner::status_of(&st).0;
                    if let Err(reason) = ready_for(&st, &d.expected_session) {
                        withdrawn = Some(DeliverOutcome::NotReady(status, reason));
                    } else if status != Status::Working {
                        withdrawn = Some(DeliverOutcome::wrong_timing(status));
                    }
                } else {
                    let current = inner.snapshot.borrow();
                    if !d.timing.permits(&current, d.steer) {
                        withdrawn = Some(DeliverOutcome::wrong_timing(current.status));
                    }
                }
                if withdrawn.is_some() {
                    return false;
                }
                // OMP may end the run it starts before the reply is read here.
                st.inputs += 1;
                st.pending_wake = wake.map(|delivery| PendingWake {
                    request: request.to_owned(),
                    delivery,
                });
                true
            })
            .await;
        if let Some(outcome) = withdrawn {
            return outcome;
        }
        let outcome = result.and_then(|reply| {
            if !reply.success {
                return Ok(DeliverOutcome::Refused(
                    reply
                        .error
                        .unwrap_or_else(|| "OMP refused the input".into()),
                ));
            }
            // Local dispatch is admitted but starts no turn. Older OMP acknowledges
            // ordinary prompts without data; a malformed ack is never safe to resend.
            let turn_started = prompt
                && PromptCommand::decode(reply.data)
                    .map_err(|_| RpcError::Protocol("malformed OMP prompt acknowledgement".into()))?
                    .agent_invoked
                    != Some(false);
            if turn_started {
                let mut st = inner.lock();
                // A terminal event or agent start can beat the acknowledgement.
                if !marked || st.pending_wake.is_some() {
                    st.turn.wake_written = written;
                }
            }
            Ok(DeliverOutcome::Delivered {
                turn_started,
                written,
            })
        });
        match outcome {
            Ok(outcome) => outcome,
            Err(RpcError::TooLarge) => DeliverOutcome::TooLarge("over OMP's frame limit".into()),
            Err(e) if written.is_none() && matches!(e, RpcError::Closed) => {
                DeliverOutcome::NotReady(Status::Error, format!("nothing was written: {e}"))
            }
            Err(e) => {
                let reason = format!("delivery unconfirmed, do not resend: {e}");
                inner.fault(&reason);
                DeliverOutcome::InDoubt(reason)
            }
        }
    }

    async fn interrupt_turn(&self, turn: Option<i64>) -> Result<bool, String> {
        let _busy = self.begin()?;
        let inner = &self.inner;
        inner.readback().await?;
        {
            let mut st = inner.lock();
            if !st.latest.as_ref().is_some_and(|s| s.foreground)
                || turn.is_some_and(|t| st.turn.started_ms != Some(t))
            {
                return Ok(false);
            }
            st.turn.interrupted = true;
        }
        match inner.rpc.call(AbortCommand {}, RESPONSE_TIMEOUT).await {
            Ok(reply) if reply.success => {}
            Ok(reply) => {
                inner.lock().turn.interrupted = false;
                return Err(reply.error.unwrap_or_else(|| "OMP refused abort".into()));
            }
            Err(e) => {
                inner.fault(&format!("abort unconfirmed: {e}"));
                return Err("abort sent, outcome unknown".into());
            }
        }
        let stopped = inner.readback().await.is_ok()
            && !inner.lock().latest.as_ref().is_some_and(|s| s.foreground);
        if stopped {
            Ok(true)
        } else {
            let mut st = inner.lock();
            inner.emit(&mut st, SessionEvent::InterruptUnconfirmed);
            Err("abort sent, stop unconfirmed".into())
        }
    }

    async fn prepare_model(&self, selector: &str) -> Result<(), String> {
        super::model::validate_selector(selector)?;
        self.inner.readback().await
    }

    fn model_commands(
        r: &Resolution,
        live: ModelState<'_>,
    ) -> Result<(bool, Option<SetThinkingLevelCommand>), String> {
        let switch_model = !r.matches_model(live);
        if switch_model {
            r.check_headless_switch()?;
        }
        let effort = if let Some(level) = r.requested.as_deref().filter(|level| {
            switch_model
                || live.configured != Some(*level)
                || live.reported_effort(level) != Some(*level)
        }) {
            let level = wire_name(level).map_err(|_| format!("unsupported OMP effort: {level}"))?;
            Some(SetThinkingLevelCommand { level })
        } else {
            None
        };
        Ok((switch_model, effort))
    }

    /// Moves the session to what OMP resolves `selector` to (HOST req. 27): the base model, then
    /// the level its suffix requests, each read back. A bridge that cannot resolve it changes
    /// nothing.
    async fn change_model(
        &self,
        selector: &str,
        target: Option<ChangeTarget<'_>>,
        switch: &Switch,
    ) -> Result<Resolution, String> {
        let inner = &self.inner;
        let exact = target.is_some() || matches!(switch, Switch::Recover { .. });
        inner.lock().idle_for_model(target)?;
        let r = inner
            .model_proof(Selection::Change { selector, exact })
            .await?
            .require()
            .map_err(|why| format!("{why}; nothing was changed"))?;
        // A turn can start while the bridge resolves even a CLI selector.
        inner.readback().await?;
        self.apply_model(r, target, switch).await
    }

    async fn apply_model(
        &self,
        mut r: Resolution,
        target: Option<ChangeTarget<'_>>,
        switch: &Switch,
    ) -> Result<Resolution, String> {
        let inner = &self.inner;
        // Do not settle a fallback or publish an unexpected model between its model and effort
        // writes. A fresh readback after both writes confirms the selection before pinning it.
        let gate = inner.readback_gate.lock().await;
        let current = inner.lock().idle_for_model(target)?.clone();
        let live = current.model_state();
        let (switch_model, effort) = Self::model_commands(&r, live)?;
        let model = switch_model.then(|| {
            inner.rpc.prepare(&SetModelCommand {
                provider: r.provider.clone(),
                model_id: r.id.clone(),
                thinking_level: None,
                role: None,
            })
        });
        let effort = effort.map(|command| inner.rpc.prepare(&command));
        if switch.accepting() && (model.is_some() || effort.is_some()) {
            return Err("the current model changed before confirmation".into());
        }
        if let Some(target) = target {
            target.authorize()?;
        }
        let change = inner
            .journal(&current, &r, switch, target.is_some())
            .await?;
        for (index, request) in model.into_iter().chain(effort).enumerate() {
            let kind = request.kind;
            if let Err(e) = inner.before_model_write(index == 0, target) {
                // A frame can invalidate the readback while the intent commits. No RPC
                // was attempted yet on the first check, so retire a new intent rather
                // than blocking all later input. Recovery inherited an earlier hold.
                if index == 0
                    && !matches!(switch, Switch::Recover { .. })
                    && let Some(change) = change.as_ref()
                {
                    drop(gate);
                    inner.complete(change, true).await?;
                }
                return Err(e);
            }
            let mut wait = changes::InFlight(Some(inner));
            let (result, _) = inner.rpc.call_at(request, RESPONSE_TIMEOUT, |_| true).await;
            wait.0 = None;
            match result {
                Ok(reply) if reply.success => {}
                Ok(reply) => {
                    // A refusal is harmless only if no earlier write succeeded and a fresh
                    // readback proves that even the refused command changed nothing.
                    let refreshed = inner.readback_locked(None).await.is_ok();
                    let unchanged = refreshed
                        && inner
                            .lock()
                            .idle_for_model(target)
                            .is_ok_and(|s| s.model_state() == live);
                    if unchanged
                        && index == 0
                        && matches!(switch, Switch::Explicit)
                        && let Some(change) = change.as_ref()
                    {
                        drop(gate);
                        inner.complete(change, true).await?;
                    }
                    return Err(reply.error.unwrap_or_else(|| format!("OMP refused {kind}")));
                }
                Err(e) => {
                    inner.fault(&format!("model change unconfirmed: {e}"));
                    return Err("model change unconfirmed; check the current model".into());
                }
            }
        }
        {
            let mut st = inner.lock();
            if let Some(target) = target {
                st.check_model_session(target)?;
            }
            st.fresh = false;
            inner.publish(&mut st);
        }
        inner.readback_locked(Some(&mut r)).await?;
        drop(gate);
        if let Some(target) = target {
            target.authorize()?;
        }
        if let Some(change) = change {
            if change.persist {
                r.change = Some(Box::new(change));
            } else {
                inner.complete(&change, false).await?;
            }
        }
        Ok(r)
    }

    /// A failed return must not send a prompt on the temporary model. OMP owns limit cooldowns.
    async fn leave_fallback(&self) -> Result<(), String> {
        let primary = {
            let st = self.inner.lock();
            if st.fallback.as_ref().is_none_or(|f| f.notice.limit) {
                return Ok(());
            }
            st.resolution.clone()
        };
        let result = if let Some(primary) = primary {
            self.apply_model(primary, None, &Switch::Fallback).await
        } else {
            let requested = self.snapshot();
            self.prepare_model(&requested.requested_model).await?;
            self.change_model(&requested.requested_model, None, &Switch::Fallback)
                .await
        };
        result.map(|_| ()).map_err(|e| {
            log::warn(
                "the requested model is not back from a fallback",
                &[("handle", &self.inner.handle), ("error", &e)],
            );
            format!("fallback return unconfirmed: {e}")
        })
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A session file OMP reported, as the hub records it: a worker's carries its name.
    fn recorded<'a>(&self, file: &'a str) -> std::borrow::Cow<'a, str> {
        match &self.worker {
            Some(worker) => crate::worker::remote_path(worker, file).into(),
            None => file.into(),
        }
    }

    /// The package every workflow's skill must come from, while the owner's current choices let
    /// this process run any. An unreadable choice allows none.
    async fn workflow_package(&self) -> Result<PathBuf, &'static str> {
        const OFF: &str = "managed Superkit is not enabled for this session";
        let settings = &self.settings;
        let (Some(store), Some(source)) = (&settings.workflow_store, &settings.workflow_source)
        else {
            return Err(OFF);
        };
        let enabled = superkit::enabled(store).await;
        match source {
            WorkflowSource::Managed(package) => {
                (enabled == Ok(true)).then(|| package.clone()).ok_or(OFF)
            }
            WorkflowSource::Local(_) if enabled != Ok(false) => {
                Err("the local Superkit copy runs workflows only while managed Superkit is off")
            }
            WorkflowSource::Local(config) => {
                let config = config.borrow();
                config
                    .sessions
                    .superkit_local_path
                    .clone()
                    .ok_or("the local Superkit copy is no longer configured")
            }
        }
    }

    /// The workflows OMP lists as commands and the bridge proves come from `package`.
    async fn admitted_workflows(&self, package: &Path) -> Vec<Workflow> {
        let (session, registered) = {
            let st = self.lock();
            let Some((session, _)) = st.bound.as_ref().filter(|_| st.stop.is_none()) else {
                return Vec::new();
            };
            (session.clone(), st.workflows.clone())
        };
        let proven = self
            .settings
            .links
            .inspect_workflows(
                &self.handle,
                &session,
                package,
                tokio::time::Instant::now() + Duration::from_secs(2),
            )
            .await;
        proven
            .into_iter()
            .filter(|w| registered.contains(w))
            .collect()
    }

    async fn model_proof(&self, selection: Selection<'_>) -> Result<Proof, String> {
        let until = tokio::time::Instant::now() + RESPONSE_TIMEOUT;
        self.settings
            .links
            .resolve_model(&self.handle, selection, (until, until))
            .await
    }

    fn status_of(st: &State) -> (Status, bool) {
        dialogs::status(Facts {
            bound: st.bound.is_some(),
            state: st
                .latest
                .as_ref()
                .filter(|_| st.fresh)
                .map(|s| s.activity(st.turn.background())),
            fault: st.fault.is_some(),
            held: st.pending.is_some(),
            stopping: st.stopping || st.stop.is_some(),
            dialogs: !st.dialogs.is_empty(),
        })
    }

    fn publish(&self, st: &mut State) {
        let (status, input_blocked) = Self::status_of(st);
        let identity = st.bound.as_ref().filter(|_| st.fault.is_none());
        let latest = st.latest.as_ref().filter(|_| identity.is_some());
        let snapshot = Snapshot {
            handle: self.handle.clone(),
            role: self.role,
            runtime: "headless",
            cwd: self.cwd.clone(),
            started_ms: self.started_ms,
            updated_ms: now_ms(),
            status,
            input_blocked,
            fresh: st.fresh,
            pid: self.pid.filter(|_| st.stop.is_none()),
            session_id: identity.map(|(id, _)| id.clone()),
            session_file: identity.map(|(_, file)| file.clone()),
            goal: latest.map(|s| s.goal.clone()),
            model: latest.and_then(|s| s.model.clone()),
            upstream: latest.and_then(|s| s.upstream.clone()),
            thinking: latest.and_then(|s| s.thinking.clone()),
            progress: latest.and_then(|s| s.progress.clone()),
            requested_model: st.requested_model.clone(),
            turn_started_ms: st.turn.started_ms,
            turn_ended_ms: st.turn.ended_ms,
            activity: match latest.filter(|_| st.fresh) {
                Some(s) if s.streaming => Activity::Streaming,
                Some(s) if st.turn.awaiting && s.quiet() && s.async_pending != Some(false) => {
                    Activity::Awaiting
                }
                Some(s) if s.idle() && s.async_pending != Some(true) => Activity::Settled,
                _ => Activity::Other,
            },
            background_pending: st.background_pending(),
            reason: st
                .fault
                .clone()
                .or_else(|| st.pending.as_ref().map(|p| p.reason(st))),
            quota_blocked: st.quota_blocked.clone(),
            wake_refusal: st.wake_refusal.clone(),
            fallback: st.fallback.as_ref().map(|f| f.notice.clone()),
            dialogs: st.dialogs.iter().map(|d| d.public.clone()).collect(),
            recent: st.ring.recent(),
            view: self.view,
            stop: st.stop.clone(),
            last_event: st.log.last(),
        };
        self.snapshot.send_replace(Arc::new(snapshot));
    }

    fn emit(&self, st: &mut State, event: SessionEvent) {
        st.log.emit(&self.events, event);
    }

    /// Faults the session: its status becomes error and nothing more is delivered (HOST req. 33).
    fn fault(&self, reason: &str) {
        self.fault_locked(&mut self.lock(), reason);
    }

    fn fault_locked(&self, st: &mut State, reason: &str) {
        if st.fault.is_some() {
            return;
        }
        log::warn(
            "session faulted",
            &[("handle", &self.handle), ("reason", &reason)],
        );
        st.fault = Some(reason.to_string());
        self.emit(
            st,
            SessionEvent::Fault {
                reason: reason.to_string(),
            },
        );
        self.publish(st);
    }

    /// A fresh readback, shared with callers that were already waiting for one (HOST req. 5).
    async fn readback(&self) -> Result<(), String> {
        let seen = self.readbacks.load(Ordering::Acquire);
        let _gate = self.readback_gate.lock().await;
        // A readback that started after this caller asked and finished while it waited is shared,
        // unless an event made the state stale again since. One already in flight when it asked
        // may hold a reply from before the event that asked, so it is not shared.
        if self.readbacks.load(Ordering::Acquire) != seen && self.lock().fresh {
            return Ok(());
        }
        self.readback_locked(None).await
    }

    async fn readback_locked(&self, mut selection: Option<&mut Resolution>) -> Result<(), String> {
        // An agent_end can reach the event task after the abort reply. When a turn
        // overtakes get_state, take the event's readback here under the same gate
        // and deadline. The waiting event task shares it; RPC errors aren't retried.
        let start = Instant::now();
        while let Some(within) = RESPONSE_TIMEOUT.checked_sub(start.elapsed()) {
            let since = self.lock().log.last();
            self.readbacks.fetch_add(1, Ordering::AcqRel);
            let state = self
                .rpc
                .call(GetStateCommand {}, within)
                .await
                .map_err(|e| format!("get_state: {e}"))
                .and_then(state_reply)
                .inspect_err(|e| {
                    if self.rpc.closed() || e.contains("rpc protocol") {
                        self.fault(e);
                    }
                })?;
            if self.apply(state, selection.as_deref_mut(), since)? {
                return Ok(());
            }
        }
        Err("get_state: the turn kept changing".into())
    }

    /// Compares a readback with the bound identity. False
    /// means a turn boundary superseded this reply before we could publish it.
    fn apply(
        &self,
        state: ReadState,
        selection: Option<&mut Resolution>,
        since: u64,
    ) -> Result<bool, String> {
        let confirmed = {
            let mut st = self.lock();
            let mut fault = None;
            let settled = state.idle();
            if let Some((id, file)) = &st.bound
                && (id != &state.session_id || self.recorded(&state.session_file) != file.as_str())
            {
                fault = Some(format!(
                    "OMP switched transcripts: bound {id}, now {} at {}",
                    state.session_id, state.session_file
                ));
            } else if st.log.turn_changed(since) {
                return Ok(false);
            } else if settled
                && let Some(required) = st.turn_done.take()
                && self.worker.is_none()
            {
                if Path::new(&state.session_file).is_file() {
                    st.transcript_seen = true;
                } else if required || st.transcript_seen {
                    fault = Some("the transcript is missing after a completed turn".into());
                }
            }
            if state.streaming {
                st.pending_wake = None;
            }
            if settled || (st.turn.background() && state.quiet()) {
                st.turn.idle();
            }
            if settled {
                st.turn.settled();
            }
            let changed = st.latest.as_ref().is_some_and(|previous| {
                previous.model.is_some()
                    && (previous.model != state.model || previous.upstream != state.upstream)
            });
            st.latest = Some(state);
            st.fresh = true;
            let confirmed = match selection {
                Some(r) if fault.is_none() => self.confirm_model(&mut st, r),
                _ => Ok(()),
            };
            self.track_model(&mut st, changed);
            // Publish the completed readback with its fault, never ready under the old binding.
            if let Some(reason) = fault {
                self.fault_locked(&mut st, &reason);
                return Err(reason);
            }
            self.publish(&mut st);
            confirmed
        };
        confirmed.map(|()| true)
    }

    fn before_model_write(
        &self,
        first: bool,
        target: Option<ChangeTarget<'_>>,
    ) -> Result<(), String> {
        if let Some(target) = target {
            target.authorize()?;
        }
        let mut st = self.lock();
        if first {
            st.idle_for_model(target)?;
        } else if let Some(target) = target {
            st.check_model_session(target)?;
        } else if st.fault.is_some() || st.stopping || st.stop.is_some() {
            return Err("the session changed".into());
        }
        // Once a write is possible the previous state is no longer an option to accept as current.
        st.fresh = false;
        self.publish(&mut st);
        Ok(())
    }

    fn confirm_model(&self, st: &mut State, r: &mut Resolution) -> Result<(), String> {
        if st.fault.is_some() || st.stopping || st.stop.is_some() {
            return Err("the session changed".into());
        }
        let live = st.latest.as_ref().map_or_default(ReadState::model_state);
        if let Some(reason) = r.judge(live) {
            return Err(format!("model readback: {reason}"));
        }
        r.record_readback(live);
        r.launch_mode = st.resolution.as_ref().and_then(|r| r.launch_mode);
        if let Some(pending) = &mut st.pending {
            pending.confirmed = Some(r.clone());
        } else {
            self.install_model(st, r.clone());
        }
        Ok(())
    }

    fn install_model(&self, st: &mut State, r: Resolution) {
        st.fallback_report = None;
        st.model_check = None;
        st.requested_model = r.model();
        self.settings.links.resolved(&self.handle, r.clone());
        st.resolution = Some(r);
    }

    /// Model events from what readbacks show (HOST req. 77): one `ModelChanged` per change, one
    /// `Fallback` per change OMP reported as a fallback (a repeated report of the same move adds
    /// nothing), one `FallbackRecovered` when the requested model is back, and one
    /// `ModelUnexpected` when a turn is over on a model nobody asked for and OMP did not report as a
    /// fallback (DESIGN 6.1; OMP reports a fallback during the turn, so judging at the turn's end
    /// never mistakes a move whose report is still on its way).
    fn track_model(&self, st: &mut State, changed: bool) {
        if changed
            && let Some(model) = st
                .latest
                .as_ref()
                .and_then(|s| s.model_state().routed_model())
        {
            self.emit(st, SessionEvent::ModelChanged { model });
        }
        if st.fallback.is_some() || st.fallback_report.is_some() {
            self.settle_fallback(st);
        }
        let live = st.latest.as_ref().map_or_default(ReadState::model_state);
        if live.model.is_none() || !st.idle() {
            return;
        }
        // The requested route is not a surprise while its pin is being saved. An
        // unexpected-model alert would itself wake the lead as soon as the hold lifts.
        let expected = Self::expects(st, live)
            || st.pending.as_ref().is_some_and(|p| p.targets(live))
            || st.fallback.as_ref().is_some_and(|f| f.matches(live));
        if expected {
            st.unexpected = None;
        } else if let Some(model) = live.routed_model()
            && st.unexpected.as_deref() != Some(model.as_str())
        {
            let requested = st
                .resolution
                .as_ref()
                .map_or(st.requested_model.as_str(), |r| r.selector.as_str())
                .to_owned();
            st.unexpected = Some(model.clone());
            self.emit(st, SessionEvent::ModelUnexpected { model, requested });
        }
    }

    /// Whether `model` is the one the hub expects: what OMP resolved the selector to once the
    /// bridge proved it (HOST req. 27), else the selector read as `provider/id[:level]`.
    fn expects(st: &State, live: ModelState<'_>) -> bool {
        match &st.resolution {
            Some(r) => r.matches_model(live),
            None => live.matches_legacy_selector(&st.requested_model),
        }
    }

    /// Matches a pending fallback report against the model in use.
    fn settle_fallback(&self, st: &mut State) {
        let live = st.latest.as_ref().map_or_default(ReadState::model_state);
        let (Some(base), Some(model)) = (live.model, live.routed_model()) else {
            return;
        };
        let reported = st
            .fallback_report
            .as_ref()
            .is_some_and(|r| live.matches_fallback(&r.to));
        let on_primary = Self::expects(st, live)
            && st
                .resolution
                .as_ref()
                .and_then(|r| r.requested.as_deref())
                .is_none_or(|level| live.reported_effort(level) == Some(level));
        if on_primary {
            if reported && st.fresh {
                st.fallback_report = None;
            }
            if st.fallback.take().is_some() {
                self.emit(st, SessionEvent::FallbackRecovered { model });
            }
            return;
        }
        if !reported {
            return;
        }
        let Some(report) = st.fallback_report.take() else {
            return;
        };
        if st.fallback.as_ref().is_some_and(|f| f.matches(live)) {
            return;
        }
        let reason = report.reason.unwrap_or_default();
        let limit = limit_reached(&reason);
        st.fallback = Some(ActiveFallback {
            base: base.to_owned(),
            upstream: live.upstream.map(str::to_owned),
            notice: OnFallback {
                model,
                reason: reason.clone(),
                limit,
            },
        });
        self.emit(
            st,
            SessionEvent::Fallback {
                from: report.from,
                to: report.to,
                reason,
                limit,
            },
        );
    }

    /// Ends the child: end of input, 15 s, TERM, 5 s, KILL (decision 8), and writes the stop record.
    async fn end(&self, how: &str, detail: Option<String>) -> StopRecord {
        if let Some(record) = self.lock().stop.clone() {
            return record;
        }
        self.lock().stopping = true;
        self.rpc.end_input().await;
        self.reap(how, detail).await
    }

    async fn reap(&self, how: &str, detail: Option<String>) -> StopRecord {
        let proc = self.proc.lock().await.take();
        // A remote session keeps its worker connection in use until its end is recorded below:
        // a worker counts as idle only once the hub holds no unproven attempt on it.
        let mut ended = None;
        let (how, detail, cleanup) = match proc {
            Some(Proc::Child(child)) => {
                let (exit, step) = child.close(CLOSE_WAIT, KILL_GRACE).await;
                let cleanup = if exit == Exit::Unknown {
                    Cleanup::Unknown
                } else {
                    Cleanup::LocalReaped
                };
                let (how, detail) = match (step, exit) {
                    (Step::Input, Exit::Code(0)) => (how.to_string(), detail),
                    (Step::Input, exit) => ("exited".into(), Some(format!("{exit:?}"))),
                    #[cfg(unix)]
                    (Step::Term, exit) => ("term".into(), Some(format!("needed TERM ({exit:?})"))),
                    (Step::Kill, exit) => ("kill".into(), Some(format!("needed KILL ({exit:?})"))),
                };
                (how, detail, cleanup)
            }
            Some(Proc::Remote(mut remote)) => {
                // The worker closes its OMP by the same rule once its input ended and acknowledges
                // the reap; the end of its output proves no exit.
                let (state, killed) = remote.reaped().await;
                let cleanup = super::lead::ownership::worker_cleanup(&state);
                if !cleanup.confirmed() {
                    let state = format!("{state:?}");
                    log::warn(
                        "remote session exit not acknowledged",
                        &[
                            ("handle", &self.handle),
                            ("attempt", &remote.exit.attempt()),
                            ("state", &state),
                        ],
                    );
                }
                let worker = remote.worker.clone();
                ended = Some(remote);
                if killed {
                    (
                        "kill".into(),
                        Some(format!("needed KILL on {worker}")),
                        cleanup,
                    )
                } else {
                    (how.to_string(), detail, cleanup)
                }
            }
            #[cfg(test)]
            Some(Proc::Fake) => (how.to_string(), detail, Cleanup::LocalReaped),
            None => (how.to_string(), detail, Cleanup::Unknown),
        };
        let record = self.record_stop(how, detail, cleanup);
        drop(ended);
        record
    }

    fn record_stop(&self, how: String, detail: Option<String>, cleanup: Cleanup) -> StopRecord {
        let mut st = self.lock();
        if let Some(record) = st.stop.clone() {
            return record;
        }
        if let Some(ownership) = &self.settings.ownership
            && let Err(error) = ownership.finished(cleanup)
        {
            log::warn(
                "startup ownership receipt not persisted",
                &[("error", &error)],
            );
        }
        let record = StopRecord {
            cleanup,
            how,
            detail,
            session_id: st.bound.as_ref().map(|(id, _)| id.clone()),
            at_ms: now_ms(),
        };
        st.stop = Some(record.clone());
        st.dialogs.clear();
        self.emit(
            &mut st,
            SessionEvent::Stopped {
                record: record.clone(),
            },
        );
        self.publish(&mut st);
        record
    }

    fn queue_readback(self: &Arc<Self>) {
        if self.readback_queued.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = Arc::clone(self);
        crate::sys::spawn_detached(async move {
            me.readback_queued.store(false, Ordering::Release);
            let _ = me.readback().await;
        });
    }

    fn terminal_requires_file(frame: &Value) -> bool {
        // OMP defers its first file until it has a durable assistant message.
        // Unknown/legacy events still require the transcript.
        frame
            .get("messages")
            .and_then(Value::as_array)
            .is_none_or(|messages| {
                messages.iter().any(|message| {
                    message.get("role").and_then(Value::as_str) == Some("assistant")
                        && !matches!(
                            stop_reason(message),
                            Some(StopReason::Error | StopReason::Aborted)
                        )
                })
            })
    }

    /// Register an ambiguous journal boundary before announcing the end to subscribers.
    /// OMP sends no persisted entry ID in its RPC events, so identify the assistant using
    /// the message identity in both the event and the file, not the file's tail at read time.
    fn note_turn_end(&self, frame: &Value, continuing: bool) {
        let Some(store) = &self.settings.model_store else {
            return;
        };
        if self.worker.is_some() {
            return;
        }
        let Some(last) = frame
            .get("messages")
            .and_then(Value::as_array)
            .and_then(|messages| {
                messages
                    .iter()
                    .rev()
                    .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
            })
        else {
            return;
        };
        let Some(message) = super::AssistantMessage::of(last) else {
            return;
        };
        if continuing && !matches!(message.stop.as_str(), "error" | "aborted") {
            return;
        }
        // A final answer already marks its own boundary in the journal. Only an
        // ambiguous end needs a journal scan and a durable outcome.
        if crate::omp::transcript::final_text(last).is_some() {
            return;
        }
        let Some(file) = self.lock().bound.as_ref().map(|(_, path)| path.clone()) else {
            return;
        };
        let pending = store.recording_turn(&file);
        let store = store.clone();
        crate::sys::spawn_detached(async move {
            Self::record_turn_end(&store, file, message, continuing).await;
            drop(pending);
        });
    }

    async fn record_turn_end(
        store: &Store,
        file: String,
        message: super::AssistantMessage,
        continuing: bool,
    ) {
        use crate::store::lead::TurnBoundary;
        let path = PathBuf::from(&file);
        let boundary =
            crate::sys::blocking(move || crate::omp::transcript::ended_message(&path, &message))
                .await;
        match boundary {
            Ok(Ok(Some((entry, unanswered)))) => {
                let outcome = if continuing {
                    TurnBoundary::Continued
                } else if unanswered {
                    TurnBoundary::EndedWithoutAnswer
                } else {
                    TurnBoundary::Answered
                };
                if let Err(why) = store
                    .lead(crate::store::lead::LeadWrite::TurnEnd {
                        file,
                        entry,
                        outcome,
                    })
                    .await
                {
                    log::warn("turn end not recorded", &[("error", &why)]);
                }
            }
            Ok(Ok(None)) => log::warn("no journal entry for the OMP turn end", &[("file", &file)]),
            Ok(Err(why)) => log::warn("turn end not read", &[("file", &file), ("error", &why)]),
            Err(why) => log::warn(
                "turn end read task failed",
                &[("file", &file), ("error", &why)],
            ),
        }
    }

    fn on_agent_end(self: &Arc<Self>, frame: &Value) {
        let awaiting = frame.get("awaitingAsyncWork") == Some(&Value::Bool(true));
        let will_continue = frame.get("isTerminal") == Some(&Value::Bool(false)) || awaiting;
        // The lead's first background result can still answer the request. A work
        // session posts background results in its own thread.
        self.note_turn_end(
            frame,
            will_continue && (!awaiting || self.role == Role::Lead),
        );
        let mut st = self.lock();
        st.fresh = false;
        st.pending_wake = None;
        st.turn.awaiting = awaiting;
        st.turn_done = (!will_continue).then(|| Self::terminal_requires_file(frame));
        if !will_continue
            && let Some((message, inputs, filtered)) = run_failure(frame)
            && st.failure_told.as_ref().is_none_or(|(count, last)| {
                *count != st.inputs || (!inputs.is_empty() && inputs.last() != last.as_ref())
            })
        {
            st.failure_told = Some((st.inputs, inputs.last().cloned()));
            self.emit(
                &mut st,
                SessionEvent::TurnFailed {
                    message,
                    inputs,
                    filtered,
                },
            );
        }
        self.emit(
            &mut st,
            SessionEvent::TurnEnded {
                will_continue,
                awaiting,
                at_ms: now_ms(),
            },
        );
        if !st.settled() {
            self.watch_settle(&mut st.turn);
        }
        self.publish_and_read_back(st);
    }

    async fn on_frame(self: &Arc<Self>, frame: Value) {
        // Decode only the events we subscribe to, with their generated OMP payloads.
        // Preserve journal roles, exact timestamps and unknown dialogs on older servers.
        match frame_type(&frame) {
            "agent_end" => self.on_agent_end(&frame),
            "message_end" => self.on_message(&frame),
            "extension_ui_request" => self.on_ui(&frame).await,
            "rpc_frame_error" => {
                self.fault("OMP lost a frame (rpc_frame_error); trust in the stream ended");
            }
            "agent_start" => {
                let mut st = self.lock();
                st.fresh = false;
                // Only a retry keeps its interrupt token. After a yield the next run
                // can start without an intervening settled readback.
                let continuing = st.turn_done.is_none() && !st.turn.awaiting;
                st.pending_wake = None;
                st.wake_refusal = None;
                st.turn.start(continuing, &self.settings.agent_start);
                self.emit(&mut st, SessionEvent::TurnStarted);
                self.publish_and_read_back(st);
            }
            "available_commands_update" if self.settings.workflow_store.is_some() => {
                if let Ok(update) = AvailableCommandsUpdateEvent::deserialize(frame) {
                    self.lock().workflows =
                        advertised_workflows(&update.commands, &self.settings.workflow_flags);
                }
            }
            "command_output" => {
                if let Ok(output) = CommandOutputEvent::deserialize(frame)
                    && let Some(entry) = dialogs::ring_entry(EntryKind::Output, &output.text)
                {
                    let mut st = self.lock();
                    st.ring.push(entry);
                    self.publish(&mut st);
                }
            }
            "prompt_result" => self.on_prompt_result(&frame),
            "session_settled" => {
                let mut st = self.lock();
                st.fresh = false;
                self.emit(&mut st, SessionEvent::Quiet);
                self.publish_and_read_back(st);
            }
            "retry_fallback_applied" => {
                if let Ok(report) = RetryFallbackAppliedEvent::deserialize(frame) {
                    let mut st = self.lock();
                    st.fallback_report = Some(report);
                    st.fresh = false;
                    self.settle_fallback(&mut st);
                    self.publish_and_read_back(st);
                }
            }
            "model_changed" => {
                // OMP 19.1.1 sends this frame without the model; the readback names it.
                let mut st = self.lock();
                st.fresh = false;
                self.publish_and_read_back(st);
            }
            "notice" => {
                if let Ok(notice) = NoticeEvent::deserialize(frame) {
                    self.on_notice(&notice);
                }
            }
            _ => {}
        }
        if self.rpc.dropped_events() > 0 {
            self.fault("session events were dropped; trust in the stream ended");
        }
    }

    fn publish_and_read_back(self: &Arc<Self>, mut st: MutexGuard<'_, State>) {
        self.publish(&mut st);
        drop(st);
        self.queue_readback();
    }

    fn on_message(&self, frame: &Value) {
        let Some(message) = frame.get("message") else {
            return;
        };
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if role != "assistant" && role != "user" {
            return;
        }
        // A model answer proves requests go out again: the cost cap, if any, was raised.
        let answered = role == "assistant"
            && matches!(
                stop_reason(message),
                Some(StopReason::Stop | StopReason::ToolUse | StopReason::Length)
            );
        {
            let mut st = self.lock();
            // Even a user message with no displayable text contradicts non-invocation.
            st.pending_wake = None;
            if answered {
                st.cost_capped = false;
                st.failure_told = None;
            }
        }
        let final_text = if role == "assistant" {
            crate::omp::transcript::final_text(message)
        } else {
            None
        };
        let final_answer = final_text.is_some();
        let Some(visible) = dialogs::message_text(message).filter(|t| !t.trim().is_empty()) else {
            return;
        };
        let (text, truncated) = super::cut_message(final_text.as_deref().unwrap_or(&visible));
        let entry = if role == "assistant" && message["content"].is_array() {
            dialogs::ring_entry(EntryKind::Assistant, &visible)
        } else {
            None
        };
        let mut st = self.lock();
        if let Some(entry) = entry {
            st.ring.push(entry);
        }
        self.emit(
            &mut st,
            SessionEvent::Message {
                role: role.to_string(),
                text,
                truncated,
                final_answer,
                assistant: super::AssistantMessage::of(message),
            },
        );
        self.publish(&mut st);
    }

    async fn on_ui(&self, frame: &Value) {
        match dialogs::ui_frame(frame) {
            UiFrame::Open(dialog) if dialog.matches_owner_phrase(&self.settings.spend_phrases) => {
                self.cancel_offer(dialog).await;
            }
            UiFrame::Open(dialog) => {
                let mut st = self.lock();
                let index = self
                    .remove_dialog(&mut st, &dialog.id)
                    .unwrap_or(st.dialogs.len());
                let pending = PendingDialog::new(dialog, self.view, st.log.last() + 1);
                let dialog = pending.public.clone();
                st.dialogs.insert(index, pending);
                self.emit(&mut st, SessionEvent::DialogOpened { dialog });
                self.publish(&mut st);
            }
            UiFrame::Cancel(id) => self.close_dialog(&id),
            UiFrame::Notice(entry) => {
                let mut st = self.lock();
                st.ring.push(entry);
                self.publish(&mut st);
            }
            UiFrame::Ignore => {}
        }
    }

    /// A replacement takes the old slot, with only the final snapshot published.
    fn remove_dialog(&self, st: &mut State, wire_id: &str) -> Option<usize> {
        let index = st.dialogs.iter().position(|d| d.wire_id() == wire_id)?;
        let id = st.dialogs.remove(index).public.id;
        self.emit(st, SessionEvent::DialogClosed { id });
        Some(index)
    }

    fn close_dialog(&self, wire_id: &str) {
        let mut st = self.lock();
        if self.remove_dialog(&mut st, wire_id).is_some() {
            self.publish(&mut st);
        }
    }

    /// An owner-configured match requests cancellation, never a remembered choice.
    async fn cancel_offer(&self, dialog: Dialog) {
        // A replacement invalidates the previous opening before any answer can race the cancel.
        self.close_dialog(&dialog.id);
        if let Err(e) = self.rpc.send(&dialogs::cancel(&dialog.id)).await {
            self.fault(&format!("a dialog could not be cancelled: {e}"));
            return;
        }
        let mut st = self.lock();
        self.emit(&mut st, SessionEvent::SpendOffer);
        self.publish(&mut st);
    }

    /// OMP's cost gate warns separately from a refusal, including in a goal's own turn.
    fn on_notice(&self, notice: &NoticeEvent) {
        if notice.source.as_deref() != Some(COST_GATE) {
            return;
        }
        match notice.level {
            NotifyType::Error => self.cost_capped(&mut self.lock(), Some(&notice.message)),
            NotifyType::Warning if self.role == Role::Lane => {
                let message = crate::jobs::event::one_line(
                    &crate::sys::secrets::mask(&notice.message),
                    crate::jobs::event::TEXT_MAX,
                );
                self.emit(&mut self.lock(), SessionEvent::CostWarning { message });
            }
            _ => {}
        }
    }

    /// OMP refused a request at the cost cap. Every later one is refused too until the cap is
    /// raised, so it is told once, until a model answer after it shows requests going out again
    /// or the session restarts.
    fn cost_capped(&self, st: &mut State, message: Option<&str>) {
        if !st.cost_capped {
            st.cost_capped = true;
            let message = message.unwrap_or("cost cap reached").to_string();
            self.emit(st, SessionEvent::CostCapped { message });
        }
    }

    /// Consume the first matching terminal, even if malformed. Only the SDK's full outcome
    /// can prove non-invocation; neither a local acknowledgement nor settlement does.
    fn finish_wake(
        &self,
        st: &mut State,
        frame: &Value,
        result: Option<&PromptResultEvent>,
    ) -> Option<String> {
        let id = match result {
            Some(result) => result.id.as_deref(),
            None => frame.get("id").and_then(Value::as_str),
        }?;
        let wake = st.pending_wake.take_if(|wake| wake.request == id)?;
        let result = result?;
        if result.status != PromptStatus::Error
            || result.agent_invoked
            || st.fault.is_some()
            || self.rpc.dropped_events() != 0
        {
            return None;
        }
        let masked = crate::sys::secrets::mask_all(&result.error.as_ref()?.message);
        let reason = crate::jobs::event::one_line(
            masked
                .trim()
                .lines()
                .next()
                .unwrap_or("OMP refused the prompt"),
            crate::jobs::event::TEXT_MAX,
        );
        st.turn.wake_written = None;
        st.wake_refusal = Some(Arc::new(super::WakeRefusal {
            delivery: wake.delivery,
            reason: reason.clone(),
        }));
        Some(reason)
    }

    fn on_prompt_result(self: &Arc<Self>, frame: &Value) {
        let result = PromptResultEvent::deserialize(frame).ok();
        let mut st = self.lock();
        let refusal = self.finish_wake(&mut st, frame, result.as_ref());
        // The SDK knows the cost cap, but provider-specific codes can also be on the wire.
        let code = frame.pointer("/error/code").and_then(Value::as_str);
        let (status, message) = if let Some(result) = result {
            (result.status, result.error.map(|e| e.message))
        } else {
            // Pre-v2 responses can omit settlement flags and carry provider quota codes.
            let Some(status) = frame
                .get("status")
                .and_then(|s| PromptStatus::deserialize(s).ok())
            else {
                return;
            };
            (
                status,
                frame
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            )
        };
        st.fresh = false;
        // Classify the original error, but publish only the short reason for a refused wake.
        let capped = status == PromptStatus::Error && code == Some("cost_cap");
        let quota = status == PromptStatus::Error
            && !capped
            && st.quota_blocked.is_none()
            && is_usage_limit(code, message.as_deref());
        let message = refusal.or(message);
        if capped {
            self.cost_capped(&mut st, message.as_deref());
        } else if quota {
            let text = message
                .clone()
                .unwrap_or_else(|| "usage limit reached".into());
            st.quota_blocked = Some(text.clone());
            self.emit(&mut st, SessionEvent::QuotaBlocked { message: text });
        } else if status == PromptStatus::Completed {
            // Not the cost cap's end: a prompt answered locally (a slash command) or a late result
            // of a turn answered before the cap completes too. Only a model answer re-arms it.
            st.quota_blocked = None;
        }
        self.emit(
            &mut st,
            SessionEvent::Settled {
                status: status.as_str().into(),
                error: message,
            },
        );
        self.publish_and_read_back(st);
    }
}

impl Settle for Inner {
    async fn poll_background(&self) -> bool {
        {
            let mut st = self.lock();
            if !st.background_pending() || st.stop.is_some() || st.fault.is_some() {
                st.turn.polling = false;
                return false;
            }
        }
        let _ = self.readback().await;
        true
    }
}

/// The delivery checks of HOST req. 50 that read the session state, in order.
fn ready_for(st: &State, expected: &str) -> Result<(), String> {
    let Some((id, _)) = &st.bound else {
        return Err("not bound".into());
    };
    if id != expected {
        return Err(format!("the session is {id}, not the expected {expected}"));
    }
    if let Some(reason) = st.fault.as_ref() {
        return Err(reason.clone());
    }
    if st.pending.is_some() {
        return Err("model change pending; delivery paused".into());
    }
    if st.stopping || st.stop.is_some() {
        return Err("stopping".into());
    }
    if !st.dialogs.is_empty() {
        return Err("a dialog is pending".into());
    }
    if let Some(why) = super::goal_block(st.latest.as_ref().map(|s| &s.goal)) {
        return Err(why.into());
    }
    Ok(())
}

/// Applies every event in order. When OMP's output ends without a close request, the child is
/// reaped and the stop record reports an exit (HOST req. 70). It may still be finishing its session.
async fn event_loop(inner: Arc<Inner>, mut events: mpsc::Receiver<Value>) {
    while let Some(frame) = events.recv().await {
        inner.on_frame(frame).await;
    }
    // If EOF wins a race with retirement, keep the local child claimed through
    // record_stop. A second reaper must see its exit proof, not an empty slot.
    let mut proc = inner.proc.lock().await;
    {
        let mut st = inner.lock();
        if st.stopping {
            return;
        }
        // Until the handshake commits, bind owns cleanup and must return its evidence.
        // Decide under the same lock as the binding so neither side misses the exit.
        if st.bound.is_none() {
            inner.fault_locked(&mut st, "OMP output closed during startup");
            return;
        }
    }
    let (detail, cleanup) = match proc.take() {
        Some(Proc::Child(child)) => {
            inner.rpc.end_input().await;
            let (exit, _) = child.close(CLOSE_WAIT, KILL_GRACE).await;
            (
                format!("{exit:?}"),
                if exit == Exit::Unknown {
                    Cleanup::Unknown
                } else {
                    Cleanup::LocalReaped
                },
            )
        }
        Some(Proc::Remote(mut remote)) => {
            drop(proc);
            // The worker reaps an OMP whose output ended, and acknowledges it.
            let (state, _) = remote.reaped().await;
            (
                format!("output closed on {}", remote.worker),
                super::lead::ownership::worker_cleanup(&state),
            )
        }
        #[cfg(test)]
        Some(Proc::Fake) => ("output closed".into(), Cleanup::LocalReaped),
        None => ("output closed".into(), Cleanup::Unknown),
    };
    log::warn(
        "session child exited",
        &[("handle", &inner.handle), ("detail", &detail)],
    );
    inner.record_stop("exited".into(), Some(detail), cleanup);
}

impl Control for Session {
    fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.inner.snapshot.borrow())
    }

    fn states(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.inner.snapshot.subscribe()
    }

    fn subscribe(&self) -> broadcast::Receiver<(u64, SessionEvent)> {
        self.inner.events.subscribe()
    }

    fn events_after(&self, after: u64, limit: usize) -> EventPage {
        self.inner.lock().log.page(after, limit)
    }

    fn alive(&self) -> bool {
        self.inner.lock().stop.is_none()
    }

    async fn refresh(&self) -> Result<(), String> {
        self.inner.readback().await
    }

    async fn subagents(&self) -> Result<Vec<crate::proto::WorkSubagent>, String> {
        self.inner.read_subagents().await
    }

    async fn deliver(&self, delivery: Delivery) -> DeliverOutcome {
        let _busy = match self.begin() {
            Ok(b) => b,
            Err(reason) => return DeliverOutcome::Refused(reason),
        };
        self.deliver_now(delivery, None).await
    }

    async fn workflows(&self) -> Vec<Workflow> {
        match self.inner.workflow_package().await {
            Ok(package) => self.inner.admitted_workflows(&package).await,
            Err(_) => Vec::new(),
        }
    }

    async fn deliver_workflow(&self, delivery: Delivery, workflow: Workflow) -> DeliverOutcome {
        let _busy = match self.begin() {
            Ok(b) => b,
            Err(reason) => return DeliverOutcome::NotReady(self.snapshot().status, reason),
        };
        let package = match self.inner.workflow_package().await {
            Ok(package) => package,
            Err(why) => return DeliverOutcome::Refused(why.into()),
        };
        if !self
            .inner
            .admitted_workflows(&package)
            .await
            .contains(&workflow)
        {
            return DeliverOutcome::Refused(format!(
                "the session does not currently admit {}",
                workflow.name()
            ));
        }
        self.deliver_now(delivery, Some(workflow)).await
    }

    async fn interrupt(&self, turn: Option<i64>) -> Result<String, String> {
        if self.interrupt_turn(turn).await? {
            Ok("interrupted; background jobs are not targeted".into())
        } else {
            Err(super::NOTHING_TO_INTERRUPT.into())
        }
    }

    async fn interrupt_for_model(&self, turn: i64) -> Result<bool, String> {
        if super::running_turn(&self.snapshot()) != Some(turn) {
            return Ok(false);
        }
        self.interrupt_turn(Some(turn)).await
    }

    async fn check_model_switch(&self, selector: &str) -> Result<CheckedChange, String> {
        let inner = &self.inner;
        super::model::validate_selector(selector)?;
        let r = inner
            .model_proof(Selection::Change {
                selector,
                exact: true,
            })
            .await?
            .require()?;
        // The current route can change while OMP resolves the selector. An effort-only
        // change on the live route need not be selectable by the headless model command.
        inner.readback().await?;
        let st = inner.lock();
        let current = st
            .latest
            .as_ref()
            .filter(|_| st.fresh && !st.stopping && st.stop.is_none() && st.fault.is_none())
            .ok_or("the session changed during model preflight")?;
        Self::model_commands(&r, current.model_state())?;
        Ok(CheckedChange {
            resolution: r,
            view: inner.view,
            generation: None,
        })
    }

    async fn set_checked_model(&self, checked: CheckedChange) -> Result<Resolution, String> {
        let inner = &self.inner;
        if checked.view != inner.view {
            return Err("the session changed".into());
        }
        let _switch = inner
            .model_change
            .try_lock()
            .map_err(|_| super::CHANGE_IN_FLIGHT)?;
        let _busy = self.begin()?;
        inner.readback().await?;
        self.apply_model(checked.resolution, None, &Switch::Explicit)
            .await
    }

    fn place(&self) -> crate::worker::Place {
        crate::worker::Place::of(self.inner.worker.as_deref())
    }

    async fn model_choices(&self, query: &str) -> Result<super::model::Choices, String> {
        let inner = &self.inner;
        let (session, cmd) = {
            let st = inner.lock();
            let current = st.model_session().ok_or("the session changed")?;
            // The extension sees the worker's own path, not the hub's worker: prefix.
            let cmd = serde_json::Map::from_iter([
                ("op".into(), "model.resolve".into()),
                ("catalog".into(), true.into()),
                ("file".into(), current.session_file.as_str().into()),
            ]);
            (current.session_id.clone(), cmd)
        };
        let until = tokio::time::Instant::now() + RESPONSE_TIMEOUT;
        let reply = inner
            .settings
            .links
            .inspect(&inner.handle, &session, cmd, until)
            .await?;
        inner.lock().model_session().ok_or("the session changed")?;
        super::model::Choices::from_reply(&reply, query)
    }

    async fn model_picker(&self, limit: usize) -> Vec<super::model::PickerModel> {
        let command = omp_rpc::GetModelPickerCommand {
            query: None,
            limit: i64::try_from(limit).ok(),
        };
        let reply = self.inner.rpc.call(command, Duration::from_secs(2)).await;
        let Some(picker) = reply
            .ok()
            .filter(|r| r.success)
            .and_then(|r| omp_rpc::GetModelPickerCommand::decode(r.data).ok())
        else {
            return Vec::new();
        };
        picker
            .rows
            .into_iter()
            .take(limit)
            .filter(|row| row.over_context != Some(true))
            .map(|row| super::model::PickerModel {
                selector: format!("{}/{}", row.provider, row.id),
                thinking: row
                    .thinking
                    .into_iter()
                    .flatten()
                    .map(omp_rpc::ConfiguredThinkingLevel::as_str)
                    .filter(|level| crate::config::session::THINKING.contains(level))
                    .map(str::to_owned)
                    .collect(),
            })
            .collect()
    }

    async fn resolve_model(
        &self,
        selector: &str,
        thinking: Option<&str>,
    ) -> Result<Resolution, String> {
        self.inner
            .model_proof(Selection::Resolve { selector, thinking })
            .await?
            .require()
    }

    fn model_recovery(&self) -> Option<super::model::Recovery> {
        self.inner.lock().recovery()
    }

    async fn finish_model(&self, change: &super::model::ChangeReceipt) -> Result<(), String> {
        self.inner.complete(change, false).await
    }

    async fn set_model_for(
        &self,
        selector: &str,
        target: Option<ChangeTarget<'_>>,
    ) -> Result<Resolution, String> {
        let _switch = self
            .inner
            .model_change
            .try_lock()
            .map_err(|_| super::CHANGE_IN_FLIGHT)?;
        let busy = self.begin()?;
        let switch = self
            .inner
            .lock()
            .switch(selector, self.inner.role == Role::Lane && target.is_none())?;
        let selector = switch.selector(selector);
        self.prepare_model(selector).await?;
        // A lane caller already holds its turn lock and must not wait.
        if self.inner.role != Role::Lead
            || !matches!(self.snapshot().status, Status::Working | Status::Unknown)
        {
            return self.change_model(selector, target, &switch).await;
        }
        if let Some(target) = target {
            self.inner.lock().check_model_session(target)?;
            target.authorize()?;
        }
        // Wait on this request, not in a background queue. Leave interrupt, answers and
        // shutdown available. The subscription includes the latest state even if we raced it.
        drop(busy);
        let mut states = self.states();
        let until = tokio::time::Instant::now() + RESPONSE_TIMEOUT;
        match tokio::time::timeout_at(
            until,
            states.wait_for(|s| {
                s.stop.is_some()
                    || matches!(s.status, Status::Idle | Status::Blocked | Status::Error)
            }),
        )
        .await
        {
            Ok(Err(_)) => return Err("the session stopped".into()),
            Ok(Ok(s)) if s.stop.is_some() => return Err("the session stopped".into()),
            Ok(Ok(s)) if s.status != Status::Idle => return Err("the session is held".into()),
            _ => {}
        }
        // An interrupt can publish idle before its abort reply and final readback. Only
        // this already admitted switch can wait for the slot, within the same deadline.
        let _busy = tokio::time::timeout_at(until, self.inner.busy.lock())
            .await
            .map_err(|_| super::CHANGE_IN_FLIGHT)?;
        if !self.alive() {
            return Err("the session stopped".into());
        }
        // Even on timeout, trust a live readback rather than the last notification.
        self.inner.readback().await?;
        self.change_model(selector, target, &switch).await
    }

    async fn goal(&self, op: &str, objective: Option<&str>) -> Result<dialogs::Goal, String> {
        let _busy = self.begin()?;
        let inner = &self.inner;
        let operation =
            wire_name::<GoalOp>(op).map_err(|_| format!("unsupported OMP goal operation: {op}"))?;
        if operation == GoalOp::Get {
            return dialogs::refresh_goal(self).await;
        }
        if !matches!(operation, GoalOp::Pause | GoalOp::Drop) && inner.lock().pending.is_some() {
            return Err("model change pending; goal paused".into());
        }
        let command = GoalCommand {
            op: operation,
            objective: objective.map(str::to_owned),
            token_budget: None,
        };
        match inner.rpc.call(command, RESPONSE_TIMEOUT).await {
            Ok(reply) if reply.success => {}
            Ok(reply) => {
                return Err(reply
                    .error
                    .unwrap_or_else(|| format!("OMP refused goal {op}")));
            }
            Err(e) => return Err(format!("goal {op} unconfirmed: {e}")),
        }
        {
            let mut st = inner.lock();
            st.fresh = false;
            inner.publish(&mut st);
        }
        dialogs::refresh_goal(self).await
    }

    async fn answer_at(
        &self,
        opening: &super::DialogOpening,
        answer: &Value,
    ) -> Result<(), String> {
        let _busy = self.begin()?;
        let inner = &self.inner;
        let frame = {
            let mut st = inner.lock();
            if st.fault.is_some() {
                return Err("the session is faulted".into());
            }
            if st.pending.is_some() {
                return Err("model change pending; answers paused".into());
            }
            let id = st.bound.as_ref().map(|(id, _)| id.as_str());
            let (index, dialog) = st
                .dialogs
                .iter()
                .enumerate()
                .find(|(_, d)| opening.matches(inner.view, id, &d.public))
                .ok_or("no such pending dialog")?;
            let Some(frame) = dialogs::wire_answer(&dialog.public, dialog.wire_id(), answer) else {
                return Err("this answer is not allowed for the dialog".into());
            };
            // Removed before the write (HOST req. 48).
            let id = st.dialogs.remove(index).public.id;
            inner.emit(&mut st, SessionEvent::DialogClosed { id });
            inner.publish(&mut st);
            frame
        };
        if let Err(e) = inner.rpc.send(&frame).await {
            inner.fault(&format!("answer unconfirmed: {e}"));
            return Err("ambiguous; do not resend".into());
        }
        Ok(())
    }

    /// A headless session is never held for its model (O11), so there is nothing to accept.
    fn accept_model(&self) -> Result<(), String> {
        Err("the session is not held for a model mismatch or an unverified model".into())
    }

    fn model_check(&self) -> Option<String> {
        self.inner.lock().model_check.clone()
    }

    async fn retire(&self) -> Result<StopRecord, String> {
        let inner = &self.inner;
        inner.settings.links.revoke_handle(&inner.handle, inner.pid);
        Ok(inner.end("clean", None).await)
    }

    async fn close(&self, force: bool) -> Result<StopRecord, String> {
        let _busy = self.begin()?;
        let inner = &self.inner;
        if let Some(record) = inner.lock().stop.clone() {
            return Ok(record);
        }
        let faulted = inner.lock().fault.is_some();
        if !faulted {
            let refreshed = inner.readback().await;
            if !force {
                refreshed?;
                let closed = inner
                    .rpc
                    .end_input_if(|| {
                        let mut st = inner.lock();
                        if !st.fresh || !st.settled() || !st.dialogs.is_empty() {
                            return false;
                        }
                        st.stopping = true;
                        true
                    })
                    .await;
                if !closed {
                    return Err(if inner.lock().dialogs.is_empty() {
                        "the session is working; close with force to interrupt it".into()
                    } else {
                        "a dialog is pending; answer it first".into()
                    });
                }
                return Ok(inner.reap("clean", None).await);
            }
            let (idle, dialogs) = {
                let st = inner.lock();
                (st.settled(), !st.dialogs.is_empty())
            };
            if dialogs {
                return Err("a dialog is pending; answer it first".into());
            }
            if !idle {
                // The hub's own interrupt (HOST req. 62): a turn it ends that only waits for
                // background work is over.
                inner.lock().turn.interrupted = true;
                let _ = inner.rpc.call(AbortCommand {}, RESPONSE_TIMEOUT).await;
                let deadline = Instant::now() + FORCE_IDLE_WAIT;
                loop {
                    let _ = inner.readback().await;
                    let (dialog, done) = {
                        let st = inner.lock();
                        (!st.dialogs.is_empty(), st.settled())
                    };
                    if dialog {
                        return Err("a dialog appeared while stopping; answer it first".into());
                    }
                    if done || Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
        Ok(inner.end("forced", None).await)
    }
}

/// A remote worker's launch environment: nothing of this machine's, then the overlay's policy pins
/// last so they outrank the worker's own `.env` files (DESIGN 12.2 A13).
fn worker_env(token: &str, pins: Vec<(&'static str, String)>) -> Vec<(String, String)> {
    let mut env = vec![
        ("PI_NOTIFICATIONS".to_string(), "off".to_string()),
        ("CATALY_LAUNCH".to_string(), token.to_string()),
    ];
    env.extend(pins.into_iter().map(|(k, v)| (k.to_string(), v)));
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::testing::{Fake, spec};
    use crate::host::{DialogOpening, MESSAGE_CUT, Timing, cut_message};
    use serde_json::json;

    /// A run the provider refused or its content filter blocked is told as filtered, in each way
    /// OMP words or marks it; any other model error is not.
    #[test]
    fn a_refused_or_filtered_run_is_told_as_filtered() {
        let run = |message: Value| {
            run_failure(&json!({"messages": [
                {"role": "user", "content": [{"type": "text", "text": "[cataly:ab12] from owner"}]},
                message]}))
            .unwrap()
        };
        let error = |why: &str| json!({"role": "assistant", "content": [], "stopReason": "error", "errorMessage": why});
        for why in [
            "Provider finish_reason: content_filter",
            "incomplete: content_filter",
            "Refusal (cyber): Cyber safeguards flagged this message.",
            "Refusal (no details provided)",
            "Request failed: Refusal (safety): unavailable",
            "Content flagged by safety filters",
            "Generation was blocked by content filters (SAFETY)",
            "Response blocked by Amazon Bedrock guardrail (stop reason: guardrail_intervened).",
        ] {
            let (message, inputs, filtered) = run(error(why));
            assert!(filtered, "{why}");
            assert_eq!(message, why);
            assert_eq!(inputs, ["ab12"]);
        }
        let mut marked = error("Anthropic stop reason: unknown");
        marked["stopDetails"] = json!({"type": "refusal", "category": null});
        assert!(run(marked).2, "OMP's own mark");
        let mut blocked = error("");
        blocked["stopDetails"] = json!({"type": "content_filter"});
        assert!(run(blocked).2);
        for why in [
            "overloaded_error: Overloaded",
            "You have hit your usage limit",
            "Guardrail identifier missing",
            "Invalid content filter configuration",
            "Refusal endpoint unavailable",
            "",
        ] {
            assert!(!run(error(why)).2, "{why}");
        }
    }

    /// A private key whose header falls before the clip still never reaches the kept words: the
    /// message is masked whole before its last units are kept.
    #[test]
    fn a_clipped_message_never_keeps_a_key_body() {
        let body = "QUJD".repeat(MESSAGE_CUT);
        let (begin, end) = ("-----BEGIN ", "-----END ");
        let kind = "PRIVATE KEY-----";
        let text = format!("here:\n{begin}{kind}\n{body}\n{end}{kind}\ndone");
        let (kept, truncated) = cut_message(&text);
        assert!(!kept.contains("QUJD"), "{kept}");
        assert!(!truncated, "{kept}");
        assert_eq!(kept, "here:\n[masked]\ndone");
    }

    #[test]
    fn worker_env_ends_with_the_policy_pins() {
        use crate::config::session::MemoryBackend;
        use crate::omp::tools::{Eval, Role as ToolRole};
        for (eval, value) in [(Eval::Deny, "0"), (Eval::Ask, "1"), (Eval::On, "1")] {
            for role in [ToolRole::Lead, ToolRole::Lane] {
                let overlay =
                    crate::omp::launch::overlay(None, role, eval, MemoryBackend::default());
                let path = crate::omp::launch::overlay_path(Path::new("/state"), role);
                let pins = crate::omp::launch::pins(&path, overlay.to_string().as_bytes()).unwrap();
                let env = worker_env("PI_PY=1", pins);
                let tail: Vec<(&str, &str)> = env[env.len() - 2..]
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                assert_eq!(tail, [("PI_PY", value), ("PI_JS", value)], "{role:?}");
            }
        }
    }

    /// A failed remote spawn says what its answer proves: a refusal started nothing, a recorded
    /// failure carries the worker's state, and no answer is unknown ownership.
    #[test]
    fn remote_spawn_failures_carry_what_they_prove() {
        use crate::worker::attempt::{AttemptState, Reaped};
        use crate::worker::link::SpawnError;
        assert_eq!(
            spawn_failed("box", SpawnError::Refused("busy".into())),
            StartError::Refused("box: busy".into())
        );
        let ended = |state| SpawnError::Ended {
            detail: "no pipes".into(),
            state,
        };
        let cleanup = |error| match spawn_failed("box", error) {
            StartError::Startup {
                stage: StartupStage::Spawn,
                cleanup,
                ..
            } => cleanup,
            other => panic!("{other:?}"),
        };
        let reaped = |exit| AttemptState::Reaped {
            exit,
            lease: super::super::lead::Lease::Unknown,
        };
        assert_eq!(
            cleanup(ended(reaped(Reaped::NotSpawned))),
            Cleanup::NotSpawned
        );
        assert_eq!(
            cleanup(ended(reaped(Reaped::Signal(9)))),
            Cleanup::WorkerReaped
        );
        let unreaped = AttemptState::Unknown {
            reason: "the worker could not reap its OMP after KILL".into(),
        };
        assert_eq!(cleanup(ended(unreaped)), Cleanup::Unknown);
        assert_eq!(
            cleanup(SpawnError::Unanswered("spawn took longer than 30 s".into())),
            Cleanup::Unknown
        );
    }

    #[test]
    fn failed_remote_journal_write_cannot_prove_the_writer_never_spawned() {
        let root = crate::sys::fs::tests::scratch("remote-journal");
        let owner = super::super::lead::ownership::Ownership::prepare(&root, "attempt").unwrap();
        let journal = root.join("startup/attempt.json");
        std::fs::remove_file(&journal).unwrap();
        std::fs::create_dir(&journal).unwrap();
        let unanswered = crate::worker::link::SpawnError::Unanswered("connection ended".into());
        let error = record_remote_failure(spawn_failed("box", unanswered), &owner);
        assert!(
            matches!(
                &error,
                StartError::Startup {
                    cleanup: Cleanup::Unknown,
                    ..
                }
            ),
            "{error}"
        );
        assert!(
            error.to_string().contains("startup journal not saved"),
            "{error}"
        );
    }

    /// A remote session's OMP counts as ended only by the worker's acknowledgement of its reap; a
    /// disconnect before it stays unknown, and is not taken for a timeout needing KILL.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_remote_stop_is_proven_only_by_the_workers_acknowledgement() {
        use crate::worker::attempt::{AttemptState, Reaped};
        let root = crate::sys::fs::tests::scratch("headless-remote");
        let cwd = root.display().to_string();
        let (link, _serving) = crate::worker::link::tests::served(&root);
        let argv = ["omp".into(), "-c".into(), "exec cat >/dev/null".into()];
        let spawned = link
            .spawn(&argv, &cwd, &[], "r1", None, None)
            .await
            .unwrap();
        // The stream's end is the end of the OMP's input, as `end` closes it.
        drop(spawned.stream);
        let mut acknowledged = Remote {
            worker: "box".into(),
            channel: spawned.channel,
            hold: spawned.hold,
            exit: spawned.exit,
        };
        let (state, killed) = acknowledged.reaped().await;
        assert!(!killed);
        assert!(matches!(
            state,
            AttemptState::Reaped {
                exit: Reaped::Code(0),
                ..
            }
        ));
        assert_eq!(
            super::super::lead::ownership::worker_cleanup(&state),
            Cleanup::WorkerReaped
        );
        let argv = ["omp".into(), "-c".into(), "exec sleep 30".into()];
        let spawned = link
            .spawn(&argv, &cwd, &[], "r2", None, None)
            .await
            .unwrap();
        let mut dropped = Remote {
            worker: "box".into(),
            channel: spawned.channel,
            hold: spawned.hold,
            exit: spawned.exit,
        };
        link.mux.close();
        let (state, killed) = dropped.reaped().await;
        assert!(!killed, "a disconnect answers at once");
        assert_eq!(
            super::super::lead::ownership::worker_cleanup(&state),
            Cleanup::Unknown
        );
        drop(spawned.stream);
    }

    /// Waits for a snapshot the watcher's readback publishes: longer than [`Fake::wait_for`],
    /// which a settle tick can outlast.
    async fn wait_for(session: &Session, f: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let snapshot = session.snapshot();
                if f(&snapshot) {
                    return snapshot;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the settle readback never came")
    }

    async fn started(fake: &Fake) -> Arc<Session> {
        let (session, started) = fake.bind(spec("h1", None)).await.unwrap();
        assert_eq!(started.session_id, fake.session_id());
        assert_eq!(started.held, None);
        session
    }

    #[tokio::test]
    async fn handshake_binds_identity_and_delivers_a_wake() {
        let fake = Fake::start();
        let session = started(&fake).await;
        assert_eq!(session.snapshot().status, Status::Idle);
        // The handshake asks OMP to filter the session subscription.
        assert_eq!(
            fake.seen("set_event_filter")
                .first()
                .map(|f| f["events"].clone()),
            Some(json!(SESSION_EVENTS))
        );
        let outcome = session
            .deliver(Delivery {
                expected_session: fake.session_id(),
                text: "/help me".into(),
                timing: Timing::Any,
                steer: false,
                fresh: false,
            })
            .await;
        assert!(
            matches!(
                outcome,
                DeliverOutcome::Delivered {
                    turn_started: true,
                    written: Some(_)
                }
            ),
            "{outcome:?}"
        );
        let prompt = fake.seen("prompt").pop().unwrap();
        assert_eq!(prompt["streamingBehavior"], "followUp");
        assert!(
            prompt["message"]
                .as_str()
                .unwrap()
                .starts_with("[message]\n/help")
        );
        let wrong = session
            .deliver(Delivery {
                expected_session: "other".into(),
                text: "x".into(),
                timing: Timing::Any,
                steer: false,
                fresh: false,
            })
            .await;
        assert!(matches!(wrong, DeliverOutcome::NotReady(..)), "{wrong:?}");
    }

    #[tokio::test]
    async fn local_prompt_ack_does_not_start_a_turn_and_bad_ack_is_ambiguous() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.answer_prompts = false);
        for (n, invoked) in [(1, json!(false)), (2, json!("false"))] {
            let delivery = session.deliver(Delivery {
                expected_session: fake.session_id(),
                text: "input".into(),
                timing: Timing::Any,
                steer: false,
                fresh: false,
            });
            let ack = async {
                let prompt = fake.wait_seen("prompt", n).await;
                fake.push(
                    json!({"type":"response","command":"prompt","id":prompt["id"],
                    "success":true,"data":{"agentInvoked":invoked}}),
                );
            };
            let (outcome, ()) = tokio::join!(delivery, ack);
            if n == 1 {
                assert!(matches!(
                    outcome,
                    DeliverOutcome::Delivered {
                        turn_started: false,
                        written: Some(_)
                    }
                ));
            } else {
                assert!(matches!(outcome, DeliverOutcome::InDoubt(_)));
                assert_eq!(session.snapshot().status, Status::Error);
            }
        }
    }

    fn marked_wake(fake: &Fake) -> Delivery {
        Delivery {
            expected_session: fake.session_id(),
            text: "[cataly:batch] from hub\nnotice".into(),
            timing: Timing::Idle,
            steer: false,
            fresh: false,
        }
    }

    fn wake_error(id: &Value) -> Value {
        json!({"type":"prompt_result", "id":id, "status":"error",
            "agentInvoked":false, "sessionSettled":true,
            "error":{"message":"Unavailable: token=test-only\n\nUse /login for details", "retryable":false}})
    }

    fn prompt_ack(id: &Value) -> Value {
        json!({"type":"response", "command":"prompt", "id":id, "success":true})
    }

    #[tokio::test]
    async fn wake_refusal_can_beat_the_ack_and_survives_until_an_agent_starts() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.answer_prompts = false);
        let mut events = session.subscribe();
        let input = session.deliver_now(marked_wake(&fake), Some(Workflow::Super));
        let reply = async {
            let prompt = fake.wait_seen("prompt", 1).await;
            // Neither an unrelated result nor an unkeyed one can use up this wake.
            for id in [json!("other"), Value::Null] {
                session.inner.on_frame(wake_error(&id)).await;
                assert!(session.snapshot().wake_refusal.is_none());
                assert!(matches!(
                    events.try_recv().unwrap().1,
                    SessionEvent::Settled { .. }
                ));
            }
            fake.push(wake_error(&prompt["id"]));
            fake.wait_for(&session, |s| s.wake_refusal.is_some()).await;
            fake.push(prompt_ack(&prompt["id"]));
        };
        let (outcome, ()) = tokio::join!(input, reply);
        assert!(matches!(outcome, DeliverOutcome::Delivered { .. }));
        let snapshot = session.snapshot();
        let refusal = snapshot.wake_refusal.as_ref().unwrap();
        assert_eq!(refusal.delivery, "batch");
        assert_eq!(refusal.reason, "Unavailable: token=[masked]");
        assert!(matches!(
            events.try_recv().unwrap().1,
            SessionEvent::Settled { error: Some(error), .. } if error == refusal.reason
        ));

        let (outcome, ()) = tokio::join!(session.deliver(marked_wake(&fake)), async {
            let prompt = fake.wait_seen("prompt", 2).await;
            fake.push(prompt_ack(&prompt["id"]));
        });
        assert!(matches!(outcome, DeliverOutcome::Delivered { .. }));
        assert!(session.snapshot().wake_refusal.is_some());
        fake.push(json!({"type":"agent_start"}));
        fake.wait_for(&session, |s| s.wake_refusal.is_none()).await;
    }

    #[tokio::test]
    async fn wake_refusal_requires_the_exact_prompt_and_a_typed_uninvoked_error() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.answer_prompts = false);
        let mut invoked = wake_error(&Value::Null);
        invoked["agentInvoked"] = json!(true);
        let mut aborted = wake_error(&Value::Null);
        aborted["status"] = json!("aborted");
        let mut malformed = wake_error(&Value::Null);
        malformed["error"] = json!({"message":"missing retryable"});
        let mut missing = wake_error(&Value::Null);
        missing["error"] = Value::Null;
        for (n, mut first) in [
            invoked,
            aborted,
            malformed,
            missing,
            json!({"type":"prompt_result","status":"error","error":{"message":"legacy"}}),
            json!({"type":"message_end","message":{"role":"user","content":[]}}),
            json!({"type":"agent_start"}),
            json!({"type":"agent_end","messages":[]}),
        ]
        .into_iter()
        .enumerate()
        {
            let (outcome, id) = tokio::join!(session.deliver(marked_wake(&fake)), async {
                let prompt = fake.wait_seen("prompt", n + 1).await;
                fake.push(prompt_ack(&prompt["id"]));
                prompt["id"].clone()
            });
            assert!(matches!(outcome, DeliverOutcome::Delivered { .. }));
            assert!(session.snapshot().wake_refusal.is_none());
            if first["type"] == "prompt_result" {
                first["id"] = id.clone();
            }
            session.inner.on_frame(first).await;
            // A contradictory duplicate terminal cannot resurrect a retired wake.
            session.inner.on_frame(wake_error(&id)).await;
            assert!(session.snapshot().wake_refusal.is_none(), "case {n}");
        }
    }

    #[tokio::test]
    async fn goal_get_reads_the_live_state_without_a_goal_command() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.goal = Some("paused"));
        let goal = session.goal("get", None).await.unwrap();
        assert_eq!(goal.status, dialogs::GoalStatus::Paused);
        assert_eq!(fake.seen("goal"), Vec::<Value>::new());
        assert!(session.close(false).await.is_ok());
    }

    /// A paused goal refuses delivery, and the outcome names the goal, not the idle status.
    #[tokio::test]
    async fn a_paused_goal_is_named_as_the_reason() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.goal = Some("paused"));
        let outcome = session
            .deliver(Delivery {
                expected_session: fake.session_id(),
                text: "x".into(),
                timing: Timing::Any,
                steer: false,
                fresh: false,
            })
            .await;
        assert_eq!(
            outcome,
            DeliverOutcome::NotReady(Status::Idle, "the goal is paused".into())
        );
        assert_eq!(fake.seen("prompt").len(), 0);
    }

    /// `agent_start` alone (no manual refresh) makes the session a fresh `Working` and busy.
    #[tokio::test]
    async fn agent_start_reads_back_a_working_status() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.streaming = true);
        fake.push(json!({"type": "agent_start"}));
        let snap = fake
            .wait_for(&session, |s| s.status == Status::Working)
            .await;
        assert!(snap.busy().is_some(), "{snap:?}");
    }

    /// The turn-start readback still in flight when the turn ends answers `Working`; the turn-end
    /// readback does not share it, so the session ends `Idle`.
    #[tokio::test]
    async fn a_turn_end_does_not_share_the_turn_start_readback() {
        let fake = Fake::start();
        let session = started(&fake).await;
        std::fs::write(fake.file(), "").unwrap();
        let mut events = session.subscribe();
        let asked = fake.seen("get_state").len();
        fake.set(|s| {
            s.streaming = true;
            s.hold_states = true;
        });
        fake.push(json!({"type": "agent_start"}));
        fake.wait_seen("get_state", asked + 1).await;
        fake.set(|s| {
            s.streaming = false;
            s.hold_states = false;
        });
        fake.push(json!({"type": "agent_end", "isTerminal": true}));
        while !matches!(
            events.recv().await.unwrap().1,
            SessionEvent::TurnEnded { .. }
        ) {}
        // The turn-end readback task runs and waits on the gate before the old reply lands.
        tokio::task::yield_now().await;
        fake.release_states();
        let snap = fake.wait_for(&session, |s| s.status == Status::Idle).await;
        assert!(snap.busy().is_none(), "{snap:?}");
        assert_eq!(fake.seen("get_state").len(), asked + 2);
    }

    #[tokio::test]
    async fn a_refresh_overtaken_by_a_yield_confirms_the_new_state() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let mut events = session.subscribe();
        let asked = fake.seen("get_state").len();
        fake.set(|s| {
            s.streaming = true;
            s.hold_states = true;
        });
        let yield_turn = async {
            fake.wait_seen("get_state", asked + 1).await;
            fake.set(|s| {
                s.streaming = false;
                s.awaiting = true;
                s.hold_states = false;
            });
            fake.push(json!({"type":"agent_end", "awaitingAsyncWork":true}));
            while !matches!(
                events.recv().await.unwrap().1,
                SessionEvent::TurnEnded { .. }
            ) {}
            fake.release_states();
        };
        let (result, ()) = tokio::join!(session.refresh(), yield_turn);
        result.unwrap();
        let snapshot = session.snapshot();
        assert_eq!(snapshot.activity, Activity::Awaiting);
        assert_eq!(snapshot.status, Status::Working);
        assert!(snapshot.fresh && !snapshot.settled_idle());
    }

    #[tokio::test]
    async fn a_model_interrupt_survives_a_retry_but_not_an_async_yield() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.streaming = true);
        let start = json!({"type": "agent_start"});
        session.inner.on_frame(start.clone()).await;
        let original = session.snapshot().turn_started_ms.unwrap();

        fake.set(|s| {
            s.streaming = false;
            s.awaiting = true;
        });
        session
            .inner
            .on_frame(json!({"type":"agent_end", "isTerminal":false, "awaitingAsyncWork":true}))
            .await;
        session.refresh().await.unwrap();
        assert_eq!(session.snapshot().activity, Activity::Awaiting);

        fake.set(|s| {
            s.awaiting = false;
            s.streaming = true;
        });
        session.inner.on_frame(start.clone()).await;
        session.refresh().await.unwrap();
        let resumed = session.snapshot().turn_started_ms.unwrap();
        assert!(!session.interrupt_for_model(original).await.unwrap());
        assert_eq!(fake.seen("abort"), Vec::<Value>::new());

        session
            .inner
            .on_frame(json!({"type":"agent_end", "isTerminal":false}))
            .await;
        session.inner.on_frame(start).await;
        assert!(session.interrupt_for_model(resumed).await.unwrap());
        assert_eq!(fake.seen("abort").len(), 1);
    }

    #[tokio::test]
    async fn a_nonterminal_end_does_not_fence_a_session_whose_first_turn_is_still_a_draft() {
        let fake = Fake::start();
        let session = started(&fake).await;
        assert!(!fake.file().exists());

        session
            .inner
            .on_frame(json!({"type": "agent_end", "isTerminal": false}))
            .await;
        session.refresh().await.unwrap();
        assert_eq!(session.snapshot().status, Status::Idle);

        session
            .inner
            .on_frame(json!({"type": "agent_end", "isTerminal": true}))
            .await;
        fake.wait_for(&session, |s| s.status == Status::Error).await;
    }

    #[tokio::test]
    async fn an_unsaved_failed_first_turn_does_not_look_like_a_lost_transcript() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let failed = json!({
            "type": "agent_end",
            "isTerminal": true,
            "messages": [{"role": "assistant", "stopReason": "error"}]
        });
        assert!(!fake.file().exists());
        session.inner.on_frame(failed.clone()).await;
        session.refresh().await.unwrap();
        assert_eq!(session.snapshot().status, Status::Idle);

        std::fs::write(fake.file(), "{\"type\":\"session\"}\n").unwrap();
        session.inner.on_frame(failed.clone()).await;
        session.refresh().await.unwrap();
        std::fs::remove_file(fake.file()).unwrap();
        session.inner.on_frame(failed).await;
        fake.wait_for(&session, |s| s.status == Status::Error).await;
    }

    /// Change the live state after delivery checks pass but before the RPC can write.
    #[tokio::test]
    async fn a_steer_waiting_for_the_writer_uses_the_state_at_write_time() {
        let cases = [
            (true, false, false),
            (true, true, false),
            (true, false, true),
            (true, true, true),
            (false, false, false),
            (false, true, false),
            (false, false, true),
            (false, true, true),
        ];
        for &(ended, paused, switched) in cases.iter().chain(cases.iter().rev()) {
            let fake = Fake::start();
            let session = started(&fake).await;
            let inner = &session.inner;
            let idle = inner.lock().latest.clone().unwrap();
            fake.set(|s| s.streaming = true);
            session.refresh().await.unwrap();
            assert_eq!(session.snapshot().status, Status::Working);
            let steer = Delivery {
                expected_session: fake.session_id(),
                text: "change course".into(),
                timing: Timing::Working,
                steer: true,
                fresh: true,
            };
            let writer = inner.rpc.hold_writer().await;
            let (out, ()) = tokio::join!(
                biased;
                session.deliver(steer),
                async {
                    let mut state = if ended {
                        idle
                    } else {
                        inner.lock().latest.clone().unwrap()
                    };
                    if paused {
                        state.goal.status = dialogs::GoalStatus::Paused;
                    }
                    if switched {
                        state.session_id = "another session".into();
                    }
                    inner.lock().fresh = false;
                    let since = inner.lock().log.last();
                    assert_eq!(inner.apply(state, None, since).is_err(), switched);
                    let snap = session.snapshot();
                    assert!(snap.fresh);
                    assert_eq!(snap.status == Status::Error, switched);
                    assert_eq!(snap.session_id.is_none(), switched);
                    assert_eq!(inner.lock().settled(), ended);
                    drop(writer);
                }
            );
            let sent = !ended && !paused && !switched;
            assert_eq!(fake.seen("steer").len(), usize::from(sent), "{out:?}");
            assert_eq!(matches!(out, DeliverOutcome::Delivered { .. }), sent);
            assert_eq!(
                out == DeliverOutcome::wrong_timing(Status::Idle),
                ended && !paused && !switched,
                "{out:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_steer_waiting_at_agent_end_does_not_assume_idle_before_readback() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.streaming = true);
        session.refresh().await.unwrap();
        let writer = session.inner.rpc.hold_writer().await;
        let (out, ()) = tokio::join!(
            biased;
            session.deliver(Delivery {
                expected_session: fake.session_id(),
                text: "change course".into(),
                timing: Timing::Working,
                steer: true,
                fresh: true,
            }),
            async {
                fake.set(|s| s.streaming = false);
                session.inner.on_agent_end(&json!({"type":"agent_end", "isTerminal":true}));
                drop(writer);
            }
        );
        assert_eq!(out, DeliverOutcome::wrong_timing(Status::Unknown));
        assert_eq!(fake.seen("steer"), Vec::<Value>::new());
    }

    #[tokio::test]
    async fn a_busy_session_gets_a_follow_up_and_steer_needs_a_turn() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let steer = session
            .deliver(Delivery {
                expected_session: fake.session_id(),
                text: "x".into(),
                timing: Timing::Any,
                steer: true,
                fresh: false,
            })
            .await;
        assert_eq!(
            steer,
            DeliverOutcome::Refused("no running turn to steer".into())
        );
        fake.set(|s| s.streaming = true);
        let follow = session
            .deliver(Delivery {
                expected_session: fake.session_id(),
                text: "second".into(),
                timing: Timing::Any,
                steer: false,
                fresh: false,
            })
            .await;
        assert!(
            matches!(
                follow,
                DeliverOutcome::Delivered {
                    turn_started: false,
                    ..
                }
            ),
            "{follow:?}"
        );
        assert_eq!(fake.seen("follow_up").len(), 1);
        let idle_only = session
            .deliver(Delivery {
                expected_session: fake.session_id(),
                text: "x".into(),
                timing: Timing::Idle,
                steer: false,
                fresh: false,
            })
            .await;
        assert_eq!(idle_only, DeliverOutcome::wrong_timing(Status::Working));
    }

    /// Acceptance check 6: a transcript switch and an `rpc_frame_error` each fence the session and
    /// nothing is delivered afterwards; a model mismatch at start is only reported (O11).
    #[tokio::test]
    async fn switch_and_frame_error_fence_a_mismatch_is_reported() {
        let deliver = |session: Arc<Session>, id: String| async move {
            session
                .deliver(Delivery {
                    expected_session: id,
                    text: "hello".into(),
                    timing: Timing::Any,
                    steer: false,
                    fresh: false,
                })
                .await
        };
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.session_id = "switched".into());
        let outcome = deliver(Arc::clone(&session), fake.session_id()).await;
        assert!(
            matches!(outcome, DeliverOutcome::NotReady(Status::Error, _)),
            "{outcome:?}"
        );
        assert!(
            session
                .snapshot()
                .reason
                .clone()
                .unwrap()
                .contains("switched transcripts")
        );
        assert_eq!(fake.seen("prompt").len(), 0);

        let fake = Fake::start();
        fake.set(|s| s.model = ("other".into(), "m".into()));
        let (session, bound) = fake.bind(spec("h2", None)).await.unwrap();
        assert_eq!(bound.held, None);
        let check = session.model_check().unwrap();
        assert!(check.contains("model mismatch"), "{check}");
        let snapshot = session.snapshot();
        assert!(
            snapshot.reason.is_none() && !snapshot.input_blocked,
            "{snapshot:?}"
        );

        let fake = Fake::start();
        let session = started(&fake).await;
        fake.push(json!({"type": "rpc_frame_error", "error": "too large"}));
        let snapshot = fake.wait_for(&session, |s| s.status == Status::Error).await;
        assert!(snapshot.reason.clone().unwrap().contains("rpc_frame_error"));
        let outcome = deliver(Arc::clone(&session), fake.session_id()).await;
        assert!(
            matches!(outcome, DeliverOutcome::NotReady(Status::Error, _)),
            "{outcome:?}"
        );
        assert_eq!(fake.seen("prompt").len(), 0);
    }

    #[tokio::test]
    async fn repeated_ordinary_questions_still_allow_answers_and_delivery() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let id = fake.session_id();
        for (n, label) in [
            "Use reset() to clear the form?",
            "Use reset to clear the form?",
            "Apply a reset to clear the form?",
            "Add credits to the README for contributors?",
            "Add credits for the authors?",
        ]
        .into_iter()
        .enumerate()
        {
            fake.push(
                json!({"type":"extension_ui_request", "id":"form", "method":"confirm",
                "title":"Form validation", "message":label}),
            );
            let pending = fake.wait_for(&session, |s| !s.dialogs.is_empty()).await;
            session
                .answer(&id, &pending.dialogs[0].id, &json!({"confirmed":true}))
                .await
                .unwrap();
            let response = fake.wait_seen("extension_ui_response", 2 * n + 1).await;
            assert_eq!(response["confirmed"], true);

            fake.push(
                json!({"type":"extension_ui_request", "id":"form", "method":"select",
                "title":"How should Cancel work?", "options":[label, "Preserve input"]}),
            );
            let pending = fake.wait_for(&session, |s| !s.dialogs.is_empty()).await;
            session
                .answer(&id, &pending.dialogs[0].id, &json!({"value":label}))
                .await
                .unwrap();
            let response = fake.wait_seen("extension_ui_response", 2 * n + 2).await;
            assert_eq!(response["value"], label);
        }
        let outcome = session.deliver(marked_wake(&fake)).await;
        assert!(
            matches!(outcome, DeliverOutcome::Delivered { .. }),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn repeated_offers_wait_for_the_owner_and_reject_stale_answers() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let id = fake.session_id();
        let mut events = session.subscribe();
        fake.push(
            json!({"type":"extension_ui_request", "id":"same", "method":"confirm",
            "title":"Review overage policy?"}),
        );
        let pending = fake.wait_for(&session, |s| !s.dialogs.is_empty()).await;
        let opening = DialogOpening::new(pending.view, &id, &pending.dialogs[0]);
        for n in 1..=3 {
            fake.push(
                json!({"type":"extension_ui_request", "id":"same", "method":"confirm",
                "title":"Continue?", "message":"Enable paid overage?"}),
            );
            let pending = fake
                .wait_for(&session, |s| {
                    s.dialogs
                        .first()
                        .is_some_and(|d| d.message.as_deref() == Some("Enable paid overage?"))
                })
                .await;
            assert_eq!(pending.status, Status::Blocked);
            assert!(
                session
                    .answer_at(&opening, &json!({"confirmed":true}))
                    .await
                    .is_err()
            );
            assert_eq!(fake.seen("extension_ui_response").len(), n - 1);
            session
                .answer(&id, &pending.dialogs[0].id, &json!({"confirmed":false}))
                .await
                .unwrap();
            let response = fake.wait_seen("extension_ui_response", n).await;
            assert_eq!(response["confirmed"], false);
            assert!(response.get("cancelled").is_none());
        }
        for (n, title, choice) in [
            (4, "Usage limit reached", "Redeem saved reset"),
            (5, "Quota exceeded", "Use reset"),
            (6, "Quota exceeded", "Use reset"),
        ] {
            fake.push(
                json!({"type":"extension_ui_request", "id":"same", "method":"select",
                "title":title, "options":[choice, "Wait"]}),
            );
            let pending = fake.wait_for(&session, |s| !s.dialogs.is_empty()).await;
            assert_eq!(fake.seen("extension_ui_response").len(), n - 1);
            session
                .answer(&id, &pending.dialogs[0].id, &json!({"value":"Wait"}))
                .await
                .unwrap();
            let response = fake.wait_seen("extension_ui_response", n).await;
            assert_eq!(response["value"], "Wait");
            assert!(response.get("cancelled").is_none());
        }
        assert_ne!(session.snapshot().status, Status::Error);
        while let Ok((_, event)) = events.try_recv() {
            assert!(!matches!(event, SessionEvent::SpendOffer));
        }
    }

    #[tokio::test]
    async fn configured_cancellations_report_each_repeat_without_fencing() {
        let fake = Fake::start();
        let settings = Settings {
            spend_phrases: vec!["saved reset".into()],
            ..Settings::default()
        };
        let (session, _) = fake
            .bind_with_settings(spec("h1", None), settings)
            .await
            .unwrap();
        let mut events = session.subscribe();
        for n in 1..=3 {
            fake.push(
                json!({"type":"extension_ui_request", "id":"same", "method":"select",
                "title":"Usage limit reached", "options":["Redeem saved reset", "Wait"]}),
            );
            let cancel = fake.wait_seen("extension_ui_response", n).await;
            assert_eq!(cancel["cancelled"], true);
            assert_eq!(cancel["id"], "same");
            assert!(cancel.get("value").is_none());
        }
        // An unrelated offer synchronizes the event stream and remains answerable.
        fake.push(
            json!({"type":"extension_ui_request", "id":"other", "method":"confirm",
            "title":"Buy credits?"}),
        );
        let pending = fake
            .wait_for(&session, |s| s.status == Status::Blocked)
            .await;
        assert_eq!(pending.dialogs.len(), 1);
        session
            .answer(
                &fake.session_id(),
                &pending.dialogs[0].id,
                &json!({"cancelled":true}),
            )
            .await
            .unwrap();
        assert_eq!(
            fake.wait_seen("extension_ui_response", 4).await,
            json!({"type":"extension_ui_response", "id":"other", "cancelled":true})
        );
        let mut offers = 0;
        while let Ok((_, event)) = events.try_recv() {
            if matches!(event, SessionEvent::SpendOffer) {
                offers += 1;
            }
        }
        assert_eq!(offers, 3);
    }

    /// A prompt OMP refuses at the session's cost cap is told once, not once per refused prompt; it
    /// is no usage-limit block. A completed prompt does not re-arm it: a slash command answered
    /// locally completes with no model call, and OMP's late `completed` for a turn answered before
    /// the cap (its answer, then the next goal turn's refusal, then that result) comes after the
    /// cap was told. Only a model answer after the notice does.
    #[tokio::test]
    async fn a_cost_cap_is_told_once_until_a_model_answers_after_it() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let mut events = session.subscribe();
        let capped = json!({"type": "prompt_result", "id": "c", "agentInvoked": true, "status": "error",
            "error": {"message": "Session cost limit reached ($5.00)", "retryable": false, "code": "cost_cap"},
            "sessionSettled": true});
        let local = json!({"type": "prompt_result", "id": "u", "agentInvoked": false,
            "status": "completed", "sessionSettled": true});
        let late = json!({"type": "prompt_result", "id": "p", "agentInvoked": true,
            "status": "completed", "sessionSettled": false});
        let answer = json!({"type": "message_end", "message": {"role": "assistant",
            "stopReason": "stop", "content": [{"type": "text", "text": "the answer"}]}});
        let refused = json!({"type": "notice", "level": "error", "source": "cost-gate",
            "message": "Cost cap reached: spent $5.00 of its $5.00 cap"});
        for frame in [
            capped.clone(),
            capped.clone(),
            local,
            capped.clone(),
            answer,
            refused,
            late,
            capped,
        ] {
            fake.push(frame);
        }
        let mut seen = Vec::new();
        while seen
            .iter()
            .filter(|e| matches!(e, SessionEvent::Settled { .. }))
            .count()
            < 6
        {
            let (_, event) = tokio::time::timeout(Duration::from_secs(3), events.recv())
                .await
                .expect("the six results never settled")
                .unwrap();
            if matches!(
                event,
                SessionEvent::Settled { .. }
                    | SessionEvent::CostCapped { .. }
                    | SessionEvent::QuotaBlocked { .. }
            ) {
                seen.push(event);
            }
        }
        let told: Vec<&str> = seen
            .iter()
            .map(|e| match e {
                SessionEvent::CostCapped { .. } => "capped",
                SessionEvent::Settled { status, .. } => status.as_str(),
                _ => "quota",
            })
            .collect();
        assert_eq!(
            told,
            [
                "capped",
                "error",
                "error",
                "completed",
                "error",
                "capped",
                "completed",
                "error"
            ],
            "{seen:?}"
        );
        assert!(
            matches!(&seen[0], SessionEvent::CostCapped { message } if message.contains("cost limit"))
        );
        assert_eq!(session.snapshot().quota_blocked, None);
    }

    /// A goal's own turns answer no prompt, so OMP's cost-gate error notice tells the cap there:
    /// once, not for a cost warning or another error notice, and again only after a model answer
    /// showed requests going out (a stop before the model call is no answer).
    #[tokio::test]
    async fn a_cost_gate_notice_in_a_goal_turn_is_told_once_until_a_model_answers() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let mut events = session.subscribe();
        let notice = |level: &str, source: &str, message: &str| json!({"type": "notice", "level": level, "source": source, "message": message});
        let refused = notice(
            "error",
            "cost-gate",
            "Cost cap reached: spent $1.00 of its $1.00 cap",
        );
        let assistant = |stop: &str, text: &str| {
            json!({"type": "message_end", "message": {"role": "assistant", "stopReason": stop,
                "content": [{"type": "text", "text": text}]}})
        };
        let end = json!({"type": "agent_end", "messages": []});
        for frame in [
            json!({"type": "agent_start"}),
            notice(
                "warning",
                "cost-gate",
                "Cost warning: past its $0.50 warning threshold",
            ),
            notice("error", "session-persistence", "could not save"),
            refused.clone(),
            assistant("aborted", "stopped before the model call"),
            end.clone(),
            json!({"type": "agent_start"}),
            refused.clone(),
            end.clone(),
            json!({"type": "agent_start"}),
            assistant("stop", "answered after the cap was raised"),
            refused,
            end,
        ] {
            fake.push(frame);
        }
        let mut told = Vec::new();
        let mut ended = 0;
        while ended < 3 {
            let (_, event) = tokio::time::timeout(Duration::from_secs(3), events.recv())
                .await
                .expect("the three goal turns never ended")
                .unwrap();
            match event {
                SessionEvent::TurnEnded { .. } => ended += 1,
                SessionEvent::CostCapped { message } => told.push((ended, message)),
                _ => {}
            }
        }
        assert_eq!(told.len(), 2, "{told:?}");
        assert_eq!(told[0].0, 0, "{told:?}");
        assert!(told[0].1.starts_with("Cost cap reached"), "{told:?}");
        assert_eq!(told[1].0, 2, "told again only after the answer: {told:?}");
        assert_eq!(session.snapshot().quota_blocked, None);
    }

    /// OMP's frames, read until `turns` runs ended: the failures told meanwhile.
    async fn read(
        fake: &Fake,
        events: &mut broadcast::Receiver<(u64, SessionEvent)>,
        frames: Vec<Value>,
        turns: usize,
    ) -> Vec<(String, Vec<String>)> {
        for frame in frames {
            fake.push(frame);
        }
        let (mut ended, mut failed) = (0, Vec::new());
        while ended < turns {
            let (_, event) = tokio::time::timeout(Duration::from_secs(3), events.recv())
                .await
                .expect("the runs never ended")
                .unwrap();
            match event {
                SessionEvent::TurnEnded { .. } => ended += 1,
                SessionEvent::TurnFailed {
                    message, inputs, ..
                } => failed.push((message, inputs)),
                _ => {}
            }
        }
        failed
    }

    /// A run OMP ends for good on a model error is told, in OMP's words on one line, once until
    /// new input or a model answer: a goal or background turn failing again by itself is not told
    /// again. A retry inside the run and an interrupt are no failure.
    #[tokio::test]
    async fn a_failed_run_is_told_once_until_new_input_or_a_model_answer() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let mut events = session.subscribe();
        let ended = |stop: &str, why: &str, terminal: bool| {
            json!({"type": "agent_end", "isTerminal": terminal, "messages": [
                {"role": "user", "content": [{"type": "text", "text": "do it"}]},
                {"role": "assistant", "content": [], "stopReason": stop, "errorMessage": why}]})
        };
        let answer = json!({"type": "message_end", "message": {"role": "assistant",
            "stopReason": "stop", "content": [{"type": "text", "text": "the answer"}]}});
        let mut failed = read(
            &fake,
            &mut events,
            vec![
                ended("error", "overloaded, retrying", false),
                ended("error", "Provider finish_reason:\ncontent_filter", true),
                ended("error", "the same again by itself", true),
                ended("aborted", "interrupted", true),
                answer,
                ended("error", "", true),
            ],
            5,
        )
        .await;
        let outcome = session
            .deliver(Delivery {
                expected_session: fake.session_id(),
                text: "try once more".into(),
                timing: Timing::Any,
                steer: false,
                fresh: false,
            })
            .await;
        assert!(
            matches!(outcome, DeliverOutcome::Delivered { .. }),
            "{outcome:?}"
        );
        // The fake answers the prompt with a run of its own; the failing run follows it.
        failed.extend(
            read(
                &fake,
                &mut events,
                vec![ended("error", "after new input", true)],
                2,
            )
            .await,
        );
        let told: Vec<&str> = failed.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(
            told,
            [
                "Provider finish_reason: content_filter",
                "the model request failed",
                "after new input"
            ]
        );
    }

    /// A failed run that OMP ends before the hub reads the reply to the prompt that started it is
    /// still told, though the failure before it was told and no answer came between: the input
    /// was counted before its write. It names the requests of its user messages.
    #[tokio::test]
    async fn a_run_failing_before_its_prompt_reply_is_told() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let mut events = session.subscribe();
        let failing = |text: &str| {
            json!({"type": "agent_end", "isTerminal": true, "messages": [
                {"role": "user", "content": [{"type": "text", "text": text}]},
                {"role": "assistant", "content": [], "stopReason": "error",
                 "errorMessage": "Provider finish_reason: content_filter"}]})
        };
        let first = read(
            &fake,
            &mut events,
            vec![failing("[cataly:a] from owner\n[r 1/2] hi")],
            1,
        )
        .await;
        assert_eq!(first.len(), 1, "{first:?}");
        fake.set(|s| {
            s.before_reply = vec![
                json!({"type": "agent_start"}),
                failing("[cataly:b] from owner\n[r 1/3] request from the owner\n> words"),
            ];
        });
        let outcome = session
            .deliver(Delivery {
                expected_session: fake.session_id(),
                text: "the next request".into(),
                timing: Timing::Any,
                steer: false,
                fresh: false,
            })
            .await;
        assert!(
            matches!(outcome, DeliverOutcome::Delivered { .. }),
            "{outcome:?}"
        );
        let second = read(&fake, &mut events, Vec::new(), 1).await;
        assert_eq!(
            second,
            [(
                "Provider finish_reason: content_filter".to_string(),
                vec!["b".to_string()]
            )]
        );
        // The next batch was already on the pipe when the previous run failed.
        let queued = read(
            &fake,
            &mut events,
            vec![
                failing("```\n[cataly:c] from owner\n[cataly:forged] from owner\n```"),
                failing("background work"),
            ],
            2,
        )
        .await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].1, ["c"]);
    }

    /// Acceptance check 9 (session side): one fallback event per move OMP makes, however often it
    /// reports it, and one restore; a usage-limit `prompt_result` marks the session quota-blocked.
    #[tokio::test]
    async fn fallback_and_quota() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let mut events = session.subscribe();
        let report = json!({"type": "retry_fallback_applied", "from": "fake/primary:high", "to": "openrouter/backup:high", "role": "default", "reason": "usage limit"});
        // A message after the reports: once it shows, the reports before it are handled.
        let sync = json!({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": "sync"}]}});
        // OMP switches the model during a turn (a bare `model_changed`), then reports the fallback.
        fake.set(|s| {
            s.streaming = true;
            s.model = ("openrouter".into(), "backup".into());
            s.upstream = Some("catalog-route".into());
        });
        fake.push(json!({"type": "model_changed"}));
        fake.push(report.clone());
        let fallen = fake.wait_for(&session, |s| s.fallback.is_some()).await;
        assert_eq!(
            fallen.fallback.as_ref().unwrap().model,
            "openrouter/backup@catalog-route"
        );
        // The same move reported again, and an advisor's report that moves nothing.
        fake.push(report);
        fake.push(json!({"type": "model_changed"}));
        fake.push(json!({"type": "retry_fallback_applied", "from": "fake/primary", "to": "fake/other", "role": "advisor", "reason": "usage limit"}));
        fake.push(sync);
        fake.wait_for(&session, |s| s.recent.iter().any(|e| e.text == "sync"))
            .await;
        // OMP restores the requested model; the turn ends.
        fake.set(|s| {
            s.streaming = false;
            s.model = ("fake".into(), "primary".into());
            s.upstream = None;
        });
        fake.push(json!({"type": "model_changed"}));
        fake.wait_for(&session, |s| s.model.as_deref() == Some("fake/primary"))
            .await;
        fake.push(json!({"type": "prompt_result", "id": "x", "agentInvoked": true, "status": "error",
            "error": {"message": "You have hit your usage limit", "retryable": false}, "sessionSettled": true}));
        let snapshot = fake.wait_for(&session, |s| s.quota_blocked.is_some()).await;
        assert!(
            snapshot
                .quota_blocked
                .clone()
                .unwrap()
                .contains("usage limit")
        );
        let mut kinds = Vec::new();
        while let Ok((_, event)) = events.try_recv() {
            if matches!(
                event,
                SessionEvent::Fallback { .. }
                    | SessionEvent::FallbackRecovered { .. }
                    | SessionEvent::ModelChanged { .. }
                    | SessionEvent::QuotaBlocked { .. }
                    | SessionEvent::ModelUnexpected { .. }
            ) {
                kinds.push(event);
            }
        }
        assert_eq!(kinds.len(), 5, "{kinds:?}");
        assert!(
            matches!(&kinds[0], SessionEvent::ModelChanged { model } if model == "openrouter/backup@catalog-route")
        );
        assert!(
            matches!(&kinds[1], SessionEvent::Fallback { from, to, .. } if from == "fake/primary:high" && to == "openrouter/backup:high")
        );
        assert!(
            matches!(&kinds[2], SessionEvent::ModelChanged { model } if model == "fake/primary")
        );
        assert!(matches!(&kinds[3], SessionEvent::FallbackRecovered { .. }));
        assert!(matches!(&kinds[4], SessionEvent::QuotaBlocked { .. }));
    }

    #[tokio::test]
    async fn preconfigured_extra_usage_does_not_fault_or_start_a_turn() {
        let fake = Fake::start();
        fake.set(|s| s.extra_usage = true);
        let session = started(&fake).await;
        assert_eq!(session.snapshot().status, Status::Idle);
        assert_eq!(fake.seen("prompt"), [] as [Value; 0]);
        assert_eq!(fake.seen("extension_ui_response"), [] as [Value; 0]);
    }

    /// OMP moves a turn to the fallback over `reason`, as stock OMP 19.4 reports it (`Request
    /// failed: <error>`), then the hub delivers the owner's next message. Returns the session, the
    /// fake, the session's events and the model and input commands the hub sent, in order.
    async fn next_turn_after_fallback(
        reason: &str,
    ) -> (
        Arc<Session>,
        Fake,
        broadcast::Receiver<(u64, SessionEvent)>,
        Vec<Value>,
    ) {
        let fake = Fake::start();
        let session = started(&fake).await;
        let mut events = session.subscribe();
        fake.set(|s| s.model = ("fake".into(), "backup".into()));
        fake.push(json!({"type": "model_changed"}));
        fake.push(
            json!({"type": "retry_fallback_applied", "from": "fake/primary",
            "to": "fake/backup", "role": "default", "reason": format!("Request failed: {reason}")}),
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            while !matches!(events.recv().await, Ok((_, SessionEvent::Fallback { .. }))) {}
        })
        .await
        .unwrap();
        let outcome = session
            .deliver(Delivery {
                expected_session: fake.session_id(),
                text: "next".into(),
                timing: Timing::Any,
                steer: false,
                fresh: false,
            })
            .await;
        assert!(
            matches!(
                outcome,
                DeliverOutcome::Delivered {
                    turn_started: true,
                    ..
                }
            ),
            "{outcome:?}"
        );
        let mut sent: Vec<Value> = ["set_model", "set_thinking_level", "prompt"]
            .iter()
            .flat_map(|k| fake.seen(k))
            .collect();
        // Ids are `cataly-<n>`, numbered in sending order.
        sent.sort_by_key(|f| {
            f["id"].as_str().unwrap()["cataly-".len()..]
                .parse::<u64>()
                .unwrap()
        });
        (session, fake, events, sent)
    }

    /// A refusal is about one message: OMP keeps its fallback for good, so the hub returns to the
    /// requested model before the next turn it starts, and says so once.
    #[tokio::test]
    async fn a_refusal_fallback_ends_before_the_next_turn() {
        let (session, fake, mut events, sent) =
            next_turn_after_fallback("Refusal (cyber): Cyber safeguards flagged this message.")
                .await;
        let kinds: Vec<&str> = sent.iter().map(|f| f["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["set_model", "prompt"], "{sent:?}");
        assert_eq!(
            (&sent[0]["provider"], &sent[0]["modelId"]),
            (&json!("fake"), &json!("primary"))
        );
        fake.wait_for(&session, |s| s.model.as_deref() == Some("fake/primary"))
            .await;
        let mut recovered = 0;
        while let Ok((_, event)) = events.try_recv() {
            if matches!(event, SessionEvent::FallbackRecovered { ref model } if model == "fake/primary")
            {
                recovered += 1;
            }
        }
        assert_eq!(recovered, 1);
    }

    #[tokio::test]
    async fn settlement_before_the_first_model_write_does_not_strand_the_next_turn() {
        let (store, _writer, _dir) = crate::store::tests::open_temp("settling-fallback");
        let fake = Fake::start();
        let settings = Settings {
            model_store: Some(store),
            ..Settings::default()
        };
        let (session, _) = fake
            .bind_with_settings(spec("h1", None), settings)
            .await
            .unwrap();
        fake.set(|s| s.model = ("fake".into(), "backup".into()));
        session
            .inner
            .on_frame(json!({
                "type": "retry_fallback_applied", "from": "fake/primary",
                "to": "fake/backup", "role": "default", "reason": "Request failed: temporary error"
            }))
            .await;
        fake.wait_for(&session, |s| s.fresh && s.fallback.is_some())
            .await;
        let delivery = || Delivery {
            expected_session: fake.session_id(),
            text: "next".into(),
            timing: Timing::Idle,
            steer: false,
            fresh: true,
        };

        // The journal publishes the hold before yielding to the writer. Deliver
        // the previous turn's last frame in that gap, without a timing delay.
        let (first, ()) = tokio::join!(
            biased;
            session.deliver(delivery()),
            async {
                assert!(session.inner.lock().pending.is_some());
                session.inner.on_frame(json!({"type": "session_settled"})).await;
            }
        );
        assert!(matches!(first, DeliverOutcome::NotReady(..)), "{first:?}");
        assert_eq!(fake.seen("set_model"), Vec::<Value>::new());
        assert_eq!(fake.seen("prompt"), Vec::<Value>::new());

        session.refresh().await.unwrap();
        assert!(!session.snapshot().input_blocked);
        let next = session.deliver(delivery()).await;
        assert!(matches!(next, DeliverOutcome::Delivered { .. }), "{next:?}");
        assert_eq!(fake.seen("set_model").len(), 1);
        assert_eq!(fake.seen("prompt").len(), 1);
        assert_eq!(session.snapshot().model.as_deref(), Some("fake/primary"));
    }

    #[tokio::test]
    async fn a_same_model_fallback_tracks_the_observed_route_until_recovery() {
        const BASE: &str = "openrouter/family:tag@literal";
        let fake = Fake::start();
        fake.set(|s| {
            s.catalog.insert(BASE.into(), Some("first".into()));
            s.model = ("openrouter".into(), "family:tag@literal".into());
            s.upstream = Some("first".into());
            s.thinking = Some("low".into());
        });
        let mut start = spec("h1", None);
        start.model = format!("{BASE}@first");
        start.thinking = Some("low".into());
        let (session, started) = fake.bind(start).await.unwrap();
        assert_eq!(started.held, None);

        let report = |to: String| {
            json!({"type": "retry_fallback_applied", "from": format!("{BASE}@first:low"),
            "to": to, "role": "default", "reason": "Refusal"})
        };
        fake.set(|s| {
            s.upstream = Some("second".into());
            s.thinking = Some("high".into());
            s.streaming = true;
        });
        fake.push(report(format!("{BASE}@unrelated:high")));
        let moving = fake
            .wait_for(&session, |s| s.upstream.as_deref() == Some("second"))
            .await;
        assert!(moving.fallback.is_none());

        fake.set(|s| s.streaming = false);
        fake.push(report(format!("{BASE}@second:high")));
        let fallen = fake
            .wait_for(&session, |s| s.fresh && s.fallback.is_some())
            .await;
        assert_eq!(fallen.model.as_deref(), Some(BASE));
        assert_eq!(
            fallen.fallback.as_ref().unwrap().model,
            format!("{BASE}@second")
        );

        let delivery = || Delivery {
            expected_session: fake.session_id(),
            text: "next".into(),
            timing: Timing::Idle,
            steer: false,
            fresh: false,
        };
        fake.set(|s| s.refuse_model = true);
        assert!(matches!(
            session.deliver(delivery()).await,
            DeliverOutcome::NotReady(Status::Idle, why)
                if why.contains("fallback return unconfirmed: model not available")
        ));
        let still_fallen = fake
            .wait_for(&session, |s| s.fresh && s.status == Status::Idle)
            .await;
        assert_eq!(still_fallen.upstream.as_deref(), Some("second"));
        assert!(still_fallen.fallback.is_some());

        fake.set(|s| s.refuse_model = false);
        assert!(matches!(
            session.deliver(delivery()).await,
            DeliverOutcome::Delivered { .. }
        ));
        let back = session.snapshot();
        assert_eq!(back.upstream.as_deref(), Some("first"));
        assert_eq!(back.thinking.as_deref(), Some("low"));
        assert!(back.fallback.is_none());
        let events = session.events_after(0, 100).events;
        let route_events: Vec<_> = events
            .iter()
            .filter_map(|(_, e)| match e {
                SessionEvent::Fallback { to, .. } => Some(to.as_str()),
                SessionEvent::FallbackRecovered { model } => Some(model.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            route_events,
            [format!("{BASE}@second:high"), format!("{BASE}@first")]
        );
        assert!(
            !events
                .iter()
                .any(|(_, e)| matches!(e, SessionEvent::ModelUnexpected { .. }))
        );
    }

    /// A usage or rate limit makes the requested model unavailable: the fallback stays until OMP
    /// ends it with the limit's cooldown, and the hub sends no model change.
    #[tokio::test]
    async fn a_rate_limit_fallback_keeps_its_cooldown() {
        let (session, fake, _events, sent) = next_turn_after_fallback(
            r#"429 {"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed your account's rate limit. Please try again later."}} retry-after-ms=42604000"#,
        )
        .await;
        let kinds: Vec<&str> = sent.iter().map(|f| f["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["prompt"], "{sent:?}");
        fake.wait_for(&session, |s| s.status == Status::Idle).await;
        assert_eq!(session.snapshot().model.as_deref(), Some("fake/backup"));
    }

    #[test]
    fn only_provider_exhaustion_counts_as_a_usage_limit() {
        for reason in [
            "Context length limit exceeded",
            "Disk quota exceeded",
            "Session time limit reached",
            "CPU usage limit reached",
            "Frame rate limit exceeded",
            "Quota reporting unavailable",
            "Limit exceeded",
        ] {
            assert!(!is_usage_limit(None, Some(reason)), "{reason}");
            assert!(
                !limit_reached(&format!("Request failed: {reason}")),
                "{reason}"
            );
        }
        for reason in [
            "Quota exhausted",
            "You've exceeded your current quota, please check your plan.",
            "You have hit your usage limit for this plan",
            "You have hit your ChatGPT usage limit",
            "Your allowance has been exhausted",
            "Insufficient credits",
            r#"429 {"error":{"code":"usage_limit_reached"}}"#,
        ] {
            assert!(is_usage_limit(None, Some(reason)), "{reason}");
            assert!(
                limit_reached(&format!("Request failed: {reason}")),
                "{reason}"
            );
        }
        assert!(limit_reached("Request failed: 429 rate_limit_error"));
        assert!(limit_reached("Too many requests"));
        assert!(limit_reached(
            "This request would exceed your account's rate limit."
        ));
    }

    #[tokio::test]
    async fn unrelated_prompt_limits_do_not_quota_block() {
        let fake = Fake::start();
        let session = started(&fake).await;
        for error in [
            json!({"message":"Context length limit exceeded", "retryable":false}),
            json!({"message":"disk quota exceeded", "retryable":false}),
            json!({"code":"context_length_exceeded", "message":"Usage limit reached", "retryable":false}),
        ] {
            session
                .inner
                .on_frame(json!({"type":"prompt_result", "status":"error",
                "agentInvoked":true, "sessionSettled":true, "error":error}))
                .await;
            assert!(session.snapshot().quota_blocked.is_none());
        }
    }

    #[tokio::test]
    async fn provider_quota_blocks_once_until_completion_with_or_without_a_code() {
        let fake = Fake::start();
        let session = started(&fake).await;
        for error in [
            json!({"code":"insufficient_quota", "message":"Not available", "retryable":false}),
            json!({"code":"usage_not_included", "message":"Not included", "retryable":false}),
            // Stock Codex can send only the formatted provider message.
            json!({"message":"You have hit your ChatGPT usage limit (plus plan). Try again in 15 min.", "retryable":false}),
        ] {
            let mut events = session.subscribe();
            for _ in 0..2 {
                session
                    .inner
                    .on_frame(
                        json!({"type":"prompt_result", "status":"error", "agentInvoked":true,
                    "sessionSettled":true, "error":error}),
                    )
                    .await;
            }
            assert_eq!(
                session.snapshot().quota_blocked.as_deref(),
                error["message"].as_str()
            );
            session
                .inner
                .on_frame(json!({"type":"prompt_result", "status":"completed",
                "agentInvoked":true, "sessionSettled":true}))
                .await;
            assert!(session.snapshot().quota_blocked.is_none());
            let mut blocked = 0;
            while let Ok((_, event)) = events.try_recv() {
                if matches!(event, SessionEvent::QuotaBlocked { .. }) {
                    blocked += 1;
                }
            }
            assert_eq!(blocked, 1);
        }
    }

    #[tokio::test]
    async fn output_ring_distinguishes_command_output_from_other_text() {
        let fake = Fake::start();
        let session = started(&fake).await;
        for frame in [
            json!({"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"user"}]}}),
            json!({"type":"message_end","message":{"role":"assistant","content":"legacy"}}),
            json!({"type":"agent_start"}),
            json!({"type":"command_output","text":" \n"}),
            json!({"type":"command_output","text":"done"}),
        ] {
            session.inner.on_frame(frame).await;
        }
        let snapshot = session.snapshot();
        let shown: Vec<_> = snapshot
            .recent
            .iter()
            .map(|entry| (entry.kind, entry.text.as_str()))
            .collect();
        assert_eq!(shown, [(EntryKind::Output, "done")]);
    }

    #[tokio::test]
    async fn only_final_words_are_relayable_but_other_messages_are_still_visible() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let mut events = session.subscribe();
        let commentary = json!({"type":"text", "phase":"commentary", "text":"working"});
        let text = json!({"type":"text", "text":"done"});
        for (role, content, expected, relay) in [
            ("user", json!([text]), "done", false),
            ("assistant", json!([commentary]), "working", false),
            (
                "assistant",
                json!([text, {"type":"toolCall"}]),
                "done",
                false,
            ),
            ("assistant", json!([commentary, text]), "done", true),
        ] {
            session.inner.on_message(&json!({"type":"message_end",
                "message":{"role":role, "stopReason":"stop", "content":content}}));
            let (_, event) = events.try_recv().unwrap();
            let SessionEvent::Message {
                text, final_answer, ..
            } = event
            else {
                panic!("{event:?}");
            };
            assert_eq!((text.as_str(), final_answer), (expected, relay));
        }
        let snapshot = session.snapshot();
        let recent: Vec<_> = snapshot.recent.iter().map(|e| e.text.as_str()).collect();
        assert!(
            recent.ends_with(&["working", "done", "workingdone"]),
            "{recent:?}"
        );
    }

    #[tokio::test]
    async fn a_selected_dialog_cannot_answer_an_identical_replacement() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let question = json!({"type":"extension_ui_request", "id":"again", "method":"confirm"});
        fake.push(question.clone());
        let first = fake.wait_for(&session, |s| !s.dialogs.is_empty()).await;
        let id = fake.session_id();
        let opening = DialogOpening::new(first.view, &id, &first.dialogs[0]);
        // The command is waiting outside the host. It has only the ID copied from
        // status, and won't select a dialog until after the replacement arrives.
        let delayed = async {
            session
                .answer(&id, &first.dialogs[0].id, &json!({"confirmed":true}))
                .await
        };
        fake.push(question);
        let next = fake
            .wait_for(&session, |s| {
                s.dialogs
                    .first()
                    .is_some_and(|d| d.opened != opening.opened)
            })
            .await;
        let answer = json!({"confirmed": true});
        assert!(delayed.await.is_err());
        assert!(session.answer_at(&opening, &answer).await.is_err());
        assert!(session.answer(&id, "again", &answer).await.is_err());
        session
            .answer(&id, &next.dialogs[0].id, &json!({"confirmed":false}))
            .await
            .unwrap();
        assert_eq!(
            fake.wait_seen("extension_ui_response", 1).await,
            json!({"type":"extension_ui_response", "id":"again", "confirmed":false})
        );
    }

    #[tokio::test]
    async fn a_select_replacement_closes_the_public_id_and_answers_the_wire_id() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let id = fake.session_id();
        let mut events = session.subscribe();
        let request = json!({"type":"extension_ui_request", "id":"color", "method":"select",
            "options":["Red", "Blue"]});
        fake.push(request.clone());
        let first = fake.wait_for(&session, |s| !s.dialogs.is_empty()).await;
        let old = &first.dialogs[0];
        fake.push(request);
        let next = fake
            .wait_for(&session, |s| s.last_event > first.last_event)
            .await;
        let current = &next.dialogs[0];
        let answer = json!({"value":"Blue"});
        assert!(session.answer(&id, &old.id, &answer).await.is_err());
        assert!(session.answer(&id, "color", &answer).await.is_err());
        session.answer(&id, &current.id, &answer).await.unwrap();
        assert_eq!(
            fake.wait_seen("extension_ui_response", 1).await,
            json!({"type":"extension_ui_response", "id":"color", "value":"Blue"})
        );
        for expected in [old, current] {
            let (n, event) = events.try_recv().unwrap();
            assert_eq!(n, expected.opened);
            assert_eq!(
                event,
                SessionEvent::DialogOpened {
                    dialog: expected.clone()
                }
            );
            assert_eq!(
                events.try_recv().unwrap().1,
                SessionEvent::DialogClosed {
                    id: expected.id.clone()
                }
            );
        }
    }

    #[tokio::test]
    async fn cross_kind_replacements_and_cancels_use_the_original_request_id() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let id = fake.session_id();
        let cancel = json!({"cancelled":true});
        let input = json!({"type":"extension_ui_request", "id":"same", "method":"input"});
        fake.push(input.clone());
        let first = fake.wait_for(&session, |s| !s.dialogs.is_empty()).await;
        assert_eq!(first.dialogs[0].id, "same");
        let confirm = json!({"type":"extension_ui_request", "id":"same", "method":"confirm"});
        fake.push(confirm.clone());
        let next = fake
            .wait_for(&session, |s| s.last_event > first.last_event)
            .await;
        assert_eq!(next.dialogs.len(), 1);
        let choice = &next.dialogs[0].id;
        assert!(session.answer(&id, "same", &cancel).await.is_err());
        fake.push(input);
        let text = fake
            .wait_for(&session, |s| s.last_event > next.last_event)
            .await;
        assert_eq!(text.dialogs.len(), 1);
        assert_eq!(text.dialogs[0].id, "same");
        assert!(session.answer(&id, choice, &cancel).await.is_err());
        fake.push(confirm);
        let pending = fake
            .wait_for(&session, |s| s.last_event > text.last_event)
            .await;
        let mut events = session.subscribe();
        fake.push(
            json!({"type":"extension_ui_request", "id":"notice", "method":"cancel",
            "targetId":"same"}),
        );
        fake.wait_for(&session, |s| s.dialogs.is_empty()).await;
        assert_eq!(
            events.try_recv().unwrap().1,
            SessionEvent::DialogClosed {
                id: pending.dialogs[0].id.clone()
            }
        );
        // An input whose raw ID copies a closed choice cannot revive its command.
        fake.push(json!({"type":"extension_ui_request", "id":choice, "method":"input"}));
        let pending = fake.wait_for(&session, |s| !s.dialogs.is_empty()).await;
        assert!(session.answer(&id, choice, &cancel).await.is_err());
        session
            .answer(&id, &pending.dialogs[0].id, &cancel)
            .await
            .unwrap();
        assert_eq!(
            fake.wait_seen("extension_ui_response", 1).await,
            json!({"type":"extension_ui_response", "id":choice, "cancelled":true})
        );
    }

    #[tokio::test]
    async fn dialogs_are_answered_once_and_close_refuses_while_pending() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.push(
            json!({"type": "extension_ui_request", "id": "a1", "method": "select",
            "title": "Run bash?", "options": ["Approve Once", "Approve for this session", "Deny"]}),
        );
        let blocked = fake
            .wait_for(&session, |s| s.status == Status::Blocked)
            .await;
        let opening = &blocked.dialogs.first().unwrap().id;
        assert!(session.close(false).await.unwrap_err().contains("dialog"));
        let id = fake.session_id();
        assert!(
            session
                .answer(&id, opening, &json!({"value": "Approve for this session"}))
                .await
                .is_err()
        );
        assert!(
            session
                .answer("other", opening, &json!({"value": "Deny"}))
                .await
                .is_err()
        );
        session
            .answer(&id, opening, &json!({"value": "Deny"}))
            .await
            .unwrap();
        assert_eq!(
            fake.wait_seen("extension_ui_response", 1).await,
            json!({"type":"extension_ui_response", "id":"a1", "value":"Deny"})
        );
        assert!(
            session
                .answer(&id, opening, &json!({"value": "Deny"}))
                .await
                .is_err()
        );
        let record = session.close(false).await.unwrap();
        assert_eq!(record.how, "clean");
        assert_eq!(record.session_id, Some(id));
        assert!(!session.alive());
    }

    /// #486: the hub's own interrupt of a turn that left background work running ends the turn for
    /// input, but the work is not cut off: stop without force is refused, and sleep, rollover and a
    /// work session's close wait for OMP to settle, while the inbox still goes out.
    #[tokio::test]
    async fn an_interrupted_turn_awaiting_background_work_is_busy_until_omp_settles() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.streaming = true);
        fake.push(json!({"type": "agent_start"}));
        fake.wait_for(&session, |s| s.status == Status::Working)
            .await;
        fake.set(|s| s.abort_awaits = true);
        assert!(
            session
                .interrupt(None)
                .await
                .unwrap()
                .starts_with("interrupted")
        );
        let waiting = fake
            .wait_for(&session, |s| {
                s.status == Status::Idle && s.background_pending
            })
            .await;
        assert_eq!(waiting.busy(), Some(super::super::Busy::Working));
        // The turn is over; only its work runs, so it is no turn (a relay's typing stops) while
        // stop and update still see it busy.
        assert!(!waiting.in_turn(), "{waiting:?}");
        assert!(!waiting.settled_idle(), "OMP has not settled: {waiting:?}");
        // It takes input, but an orderly close waits for OMP.
        assert!(waiting.takes_input());
        assert!(session.close(false).await.unwrap_err().contains("working"));
        // The inbox goes out all the same: a wake starts a turn at once.
        let delivered = session
            .deliver(Delivery {
                expected_session: fake.session_id(),
                text: "[cataly:aaaaaaa1] after the interrupt".into(),
                timing: Timing::Idle,
                steer: false,
                fresh: false,
            })
            .await;
        assert!(
            matches!(
                delivered,
                DeliverOutcome::Delivered {
                    turn_started: true,
                    ..
                }
            ),
            "{delivered:?}"
        );
        // That turn ends settled, as OMP does once the background work is done.
        let settled = fake
            .wait_for(&session, |s| {
                s.status == Status::Idle && !s.background_pending
            })
            .await;
        assert_eq!(settled.busy(), None);
        assert!(settled.settled_idle(), "{settled:?}");
        assert!(session.close(false).await.is_ok());
    }

    /// #486: OMP can settle without a turn after the interrupt (the job's result is folded in
    /// without starting one), and no event says so. The session is then idle with nothing pending,
    /// so stop, update, sleep and a close go ahead, and a second interrupt is refused as idle.
    #[tokio::test]
    async fn an_interrupted_turn_awaiting_background_work_settles_without_a_turn() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.streaming = true);
        fake.push(json!({"type": "agent_start"}));
        fake.wait_for(&session, |s| s.status == Status::Working)
            .await;
        fake.set(|s| s.abort_awaits = true);
        session.interrupt(None).await.unwrap();
        fake.wait_for(&session, |s| {
            s.status == Status::Idle && s.background_pending
        })
        .await;
        assert_eq!(
            session.interrupt(None).await.unwrap_err(),
            "nothing to interrupt",
            "a second interrupt aborts nothing and must not release the work"
        );
        let waiting = session.snapshot();
        assert_eq!(waiting.busy(), Some(super::super::Busy::Working));
        // The job ends and OMP settles: no agent_start, no agent_end, nothing but the readback.
        fake.set(|s| s.awaiting = false);
        let settled = wait_for(&session, |s| {
            s.fresh && s.status == Status::Idle && !s.background_pending
        })
        .await;
        assert_eq!(settled.busy(), None, "{settled:?}");
        assert!(settled.settled_idle(), "{settled:?}");
        assert!(session.close(false).await.is_ok());
    }

    /// `Snapshot::in_turn` follows the turn OMP runs, not a status that is merely not idle: a goal
    /// blocked by its budget with no turn running is none, an open dialog is one, a fault ends one.
    #[tokio::test]
    async fn only_a_running_turn_or_an_open_dialog_is_a_turn() {
        let fake = Fake::start();
        let session = started(&fake).await;
        // A completed turn needs its transcript, else the readback faults the session.
        std::fs::write(fake.file(), "{\"type\":\"session\"}\n").unwrap();
        assert!(!session.snapshot().in_turn(), "idle");
        fake.set(|s| s.streaming = true);
        fake.push(json!({"type": "agent_start"}));
        let running = fake
            .wait_for(&session, |s| s.turn_started_ms.is_some())
            .await;
        assert!(running.in_turn(), "a turn runs: {running:?}");
        fake.set(|s| {
            s.streaming = false;
            s.goal = Some("budget-limited");
        });
        fake.push(json!({"type": "agent_end", "isTerminal": true}));
        let blocked = fake
            .wait_for(&session, |s| {
                s.status == Status::Blocked && s.turn_started_ms.is_none()
            })
            .await;
        assert!(!blocked.in_turn(), "blocked by its budget, no turn runs");
        fake.push(
            json!({"type": "extension_ui_request", "id": "a1", "method": "select",
            "title": "Run bash?", "options": ["Approve Once", "Deny"]}),
        );
        let asking = fake.wait_for(&session, |s| !s.dialogs.is_empty()).await;
        assert!(asking.in_turn(), "a dialog waits for its answer");
        fake.push(json!({"type": "rpc_frame_error"}));
        let faulted = fake.wait_for(&session, |s| s.status == Status::Error).await;
        assert!(!faulted.in_turn(), "a fault ends it");
    }

    /// A turn that ends on a model nobody asked for and OMP never reported as a fallback is
    /// reported once, urgent for the owner (DESIGN 6.1); a model the hub asked for is not.
    #[tokio::test]
    async fn an_unreported_model_is_reported_once() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let mut events = session.subscribe();
        let sync = |text: &str| json!({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}});
        fake.set(|s| s.model = ("fake".into(), "other".into()));
        fake.push(json!({"type": "model_changed"}));
        fake.wait_for(&session, |s| s.model.as_deref() == Some("fake/other"))
            .await;
        fake.push(json!({"type": "model_changed"}));
        fake.push(sync("one"));
        fake.wait_for(&session, |s| s.recent.iter().any(|e| e.text == "one"))
            .await;
        assert_eq!(
            session.set_model("fake/backup").await.unwrap().model(),
            "fake/backup"
        );
        fake.push(json!({"type": "model_changed"}));
        fake.push(sync("two"));
        fake.wait_for(&session, |s| s.recent.iter().any(|e| e.text == "two"))
            .await;
        let mut unexpected = Vec::new();
        while let Ok((_, event)) = events.try_recv() {
            if let SessionEvent::ModelUnexpected { model, requested } = event {
                unexpected.push((model, requested));
            }
        }
        assert_eq!(
            unexpected,
            [("fake/other".to_string(), "fake/primary".to_string())]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_chat_switch_waits_for_the_queue_and_rechecks_its_authority() {
        let fake = Fake::start();
        let (session, started) = fake.bind(spec("chat", None)).await.unwrap();
        for allowed in [false, true] {
            fake.set(|s| s.follow_ups.push("next".into()));
            let owner = AtomicBool::new(true);
            let target = ChangeTarget {
                session_id: &started.session_id,
                authorized: &|| owner.load(Ordering::Acquire),
            };
            let switch = session.set_model_for("fake/other:low", Some(target));
            tokio::pin!(switch);
            let mut states = session.states();
            tokio::select! {
                result = &mut switch => panic!("switched before settlement: {result:?}"),
                _ = states.wait_for(|s| s.status == Status::Working) => {}
            }
            assert_eq!(fake.seen("set_model"), Vec::<Value>::new());
            assert_eq!(
                session.set_model("fake/third").await.unwrap_err(),
                super::super::CHANGE_IN_FLIGHT
            );
            owner.store(allowed, Ordering::Release);
            fake.set(|s| s.follow_ups.clear());
            fake.push(json!({"type":"session_settled"}));
            let result = tokio::time::timeout(Duration::from_secs(1), switch)
                .await
                .unwrap();
            if allowed {
                assert_eq!(result.unwrap().model(), "fake/other");
                assert_eq!(fake.seen("set_model").len(), 1);
                assert_eq!(session.snapshot().thinking.as_deref(), Some("low"));
            } else {
                assert!(result.unwrap_err().contains("no longer authorized"));
                assert_eq!(fake.seen("set_model"), Vec::<Value>::new());
                assert_eq!(fake.seen("set_thinking_level"), Vec::<Value>::new());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_chat_switch_can_finish_when_idle_precedes_the_interrupt_reply() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.streaming = true);
        let switch = session.set_model("fake/other");
        tokio::pin!(switch);
        let mut states = session.states();
        tokio::select! {
            result = &mut switch => panic!("switch ended during the turn: {result:?}"),
            _ = states.wait_for(|s| s.status == Status::Working) => {}
        }

        // The event reader sees settlement while the interrupt still owns the change slot.
        let interrupt = session.begin().unwrap();
        fake.set(|s| s.streaming = false);
        session.refresh().await.unwrap();
        assert_eq!(session.snapshot().status, Status::Idle);
        tokio::select! {
            result = &mut switch => panic!("switch raced the interrupt: {result:?}"),
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
        assert_eq!(fake.seen("set_model"), Vec::<Value>::new());
        drop(interrupt);
        assert_eq!(switch.await.unwrap().model(), "fake/other");
        assert_eq!(fake.seen("set_model").len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_chat_switch_never_writes_while_unsettled_or_after_refusal() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| s.awaiting = true);
        let start = tokio::time::Instant::now();
        let error = session.set_model("fake/other").await.unwrap_err();
        assert!(error.contains("not idle"), "{error}");
        assert!(start.elapsed() >= RESPONSE_TIMEOUT);
        fake.set(|s| s.awaiting = false);
        session.refresh().await.unwrap();
        assert_eq!(session.snapshot().status, Status::Idle);
        assert_eq!(fake.seen("set_model"), Vec::<Value>::new());
    }

    #[tokio::test]
    async fn interrupt_and_model_change_read_back() {
        let fake = Fake::start();
        let session = started(&fake).await;
        assert_eq!(
            session.interrupt(None).await.unwrap_err(),
            "nothing to interrupt"
        );
        fake.set(|s| s.streaming = true);
        // A turn other than the one named is never aborted, checked after the readback.
        assert_eq!(
            session.interrupt(Some(1)).await.unwrap_err(),
            "nothing to interrupt"
        );
        assert_eq!(fake.seen("abort").len(), 0);
        assert!(
            session
                .interrupt(None)
                .await
                .unwrap()
                .starts_with("interrupted")
        );
        assert_eq!(fake.seen("abort").len(), 1);
        assert_eq!(
            session.set_model("fake/primary").await.unwrap().model(),
            "fake/primary"
        );
        assert_eq!(fake.seen("set_model").len(), 0);
        assert_eq!(
            session.set_model("fake/other").await.unwrap().model(),
            "fake/other"
        );
        assert!(session.set_model("bad model").await.is_err());
    }

    /// HOST req. 27 with selectors: `x:high` binds the base model at high; a clamped level and a
    /// bridge older than the hub (at once) are reported by the model check, and the session keeps
    /// taking input (O11); a suffixed change sets the base model and the level separately.
    #[tokio::test]
    async fn selectors_are_verified_by_what_omp_resolved() {
        let high = || {
            let mut s = spec("h1", None);
            s.model = "fake/primary:high".into();
            s
        };
        let fake = Fake::start();
        fake.set(|s| s.thinking = Some("high".into()));
        let (session, _) = fake.bind(high()).await.unwrap();
        assert_eq!(session.model_check(), None);
        assert!(!session.snapshot().input_blocked);

        let fake = Fake::start();
        fake.set(|s| s.thinking = Some("medium".into()));
        let (session, bound) = fake.bind(high()).await.unwrap();
        assert_eq!(bound.held, None);
        assert!(!session.snapshot().input_blocked);
        let held = session.model_check().unwrap();
        assert!(
            held.contains("thinking high requested, OMP reports medium"),
            "{held}"
        );

        let fake = Fake::start();
        fake.set(|s| s.resolution_version = None);
        let began = tokio::time::Instant::now();
        let (session, bound) = fake.bind(high()).await.unwrap();
        assert_eq!(bound.held, None);
        let held = session.model_check().unwrap();
        assert!(began.elapsed() < Duration::from_secs(5));
        assert!(
            held.starts_with("model unverified") && held.contains("older than the hub"),
            "{held}"
        );
        assert!(!session.snapshot().input_blocked);
        let refused = session.set_model("fake/other:low").await.unwrap_err();
        assert!(refused.contains("nothing was changed"), "{refused}");
        assert_eq!(fake.seen("set_model"), Vec::<Value>::new());

        let fake = Fake::start();
        let session = started(&fake).await;
        let changed = session.set_model("fake/other:low").await.unwrap();
        assert_eq!(changed.model(), "fake/other");
        assert_eq!(changed.observed.as_deref(), Some("low"));
        assert_eq!(fake.seen("set_model")[0]["modelId"], "other");
        assert_eq!(fake.seen("set_thinking_level")[0]["level"], "low");
        assert_eq!(session.snapshot().thinking.as_deref(), Some("low"));
    }

    #[tokio::test]
    async fn model_choices_require_a_live_catalog_and_do_not_touch_the_pin() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let links = &session.inner.settings.links;
        let pin = links.resolution("h1");
        assert!(
            session
                .model_choices("fake")
                .await
                .unwrap_err()
                .contains("extension")
        );

        let (tx, mut rx) = mpsc::channel(1);
        let hello = json!({"session":fake.session_id(), "model_catalog":true});
        links.connect("h1", Role::Lead, "new", &fake.session_id());
        links.open_query("h1", "new", &hello, tx);
        let bridge = async {
            let cmd = rx.recv().await.unwrap().item.unwrap()["cmd"].clone();
            assert_eq!(cmd["session"], fake.session_id());
            assert_eq!(cmd["file"], json!(fake.file()));
            links.answer(
                "h1",
                "new",
                &json!({
                    "n":cmd["n"], "model_catalog":[["fake/primary",null],["fake/second",null]]
                }),
            );
        };
        let (found, ()) = tokio::join!(session.model_choices("fake"), bridge);
        assert_eq!(found.unwrap().models, ["fake/primary", "fake/second"]);
        let moved = async {
            let cmd = rx.recv().await.unwrap().item.unwrap()["cmd"].clone();
            links.observe(
                "h1",
                "new",
                &json!({"session":"other", "kind":"session_switch"}),
            );
            links.observe(
                "h1",
                "new",
                &json!({"session":fake.session_id(), "kind":"session_switch"}),
            );
            links.answer(
                "h1",
                "new",
                &json!({
                    "n":cmd["n"], "model_catalog":[["fake/second",null]]
                }),
            );
        };
        let (stale, ()) = tokio::join!(session.model_choices("fake"), moved);
        assert_eq!(stale.unwrap_err(), "the session changed");
        assert_eq!(links.resolution("h1"), pin);
        assert_eq!(fake.seen("set_model"), Vec::<Value>::new());
        assert_eq!(fake.seen("abort"), Vec::<Value>::new());
    }

    #[tokio::test]
    async fn live_model_preflight_checks_routes_without_writing_or_aborting() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.set(|s| {
            s.streaming = true;
            s.catalog
                .insert("openrouter/base".into(), Some("first".into()));
        });
        fake.push(json!({"type": "agent_start"}));
        let running = fake
            .wait_for(&session, |s| s.status == Status::Working)
            .await;
        let turn = running.turn_started_ms.unwrap();
        let refused = session
            .check_model_switch("openrouter/base@second:high")
            .await
            .unwrap_err();
        assert!(refused.contains("upstream"), "{refused}");
        session
            .check_model_switch("openrouter/base@first:high")
            .await
            .unwrap();
        assert_eq!(session.snapshot().model, running.model);
        assert_eq!(session.snapshot().turn_started_ms, Some(turn));
        assert_eq!(fake.seen("set_model"), Vec::<Value>::new());
        assert_eq!(fake.seen("set_thinking_level"), Vec::<Value>::new());
        assert!(!session.interrupt_for_model(turn - 1).await.unwrap());
        assert_eq!(fake.seen("abort"), Vec::<Value>::new());
        assert!(session.interrupt_for_model(turn).await.unwrap());
        assert!(!session.interrupt_for_model(turn).await.unwrap());
        assert_eq!(fake.seen("abort").len(), 1);
    }

    #[tokio::test]
    async fn headless_model_changes_require_the_catalog_route_before_switching() {
        let fake = Fake::start();
        fake.set(|state| {
            state
                .catalog
                .insert("openrouter/base".into(), Some("first".into()));
        });
        let (session, started) = fake.bind(spec("h1", None)).await.unwrap();
        assert_eq!(started.held, None);
        let target = ChangeTarget {
            session_id: &started.session_id,
            authorized: &|| true,
        };
        let refused = session
            .set_model_for("openrouter/base@second:high", Some(target))
            .await
            .unwrap_err();
        assert!(refused.contains("upstream"), "{refused}");
        assert_eq!(fake.seen("set_model"), Vec::<Value>::new());
        assert_eq!(fake.seen("set_thinking_level"), Vec::<Value>::new());

        fake.set(|state| state.catalog_proof = false);
        let unknown = session
            .set_model_for("openrouter/base@first:low", Some(target))
            .await
            .unwrap_err();
        assert!(unknown.contains("upstream"), "{unknown}");
        assert_eq!(session.snapshot().model.as_deref(), Some("fake/primary"));
        assert_eq!(fake.seen("set_model"), Vec::<Value>::new());
        assert_eq!(fake.seen("set_thinking_level"), Vec::<Value>::new());

        fake.set(|state| state.catalog_proof = true);
        let confirmed = session
            .set_model_for("openrouter/base@first:low", Some(target))
            .await
            .unwrap();
        assert_eq!(confirmed.model(), "openrouter/base@first");
        assert_eq!(confirmed.observed_upstream.as_deref(), Some("first"));
        assert_eq!(confirmed.configured.as_deref(), Some("low"));
        assert_eq!(session.snapshot().upstream.as_deref(), Some("first"));

        let same_route = session
            .set_model_for("openrouter/base@first:high", Some(target))
            .await
            .unwrap();
        assert_eq!(same_route.configured.as_deref(), Some("high"));
        assert_eq!(fake.seen("set_model").len(), 1);
    }

    #[tokio::test]
    async fn a_legacy_bridge_cannot_drop_a_model_tag_before_an_effort_suffix() {
        let fake = Fake::start();
        fake.set(|state| {
            state.change_proof = false;
            state.catalog_proof = false;
        });
        let session = started(&fake).await;
        let error = session
            .set_model("fake/other:missing:low")
            .await
            .unwrap_err();
        assert!(error.contains("cannot verify"), "{error}");
        assert_eq!(fake.seen("set_model"), Vec::<Value>::new());
        assert_eq!(fake.seen("set_thinking_level"), Vec::<Value>::new());

        let confirmed = session.set_model("fake/other:low").await.unwrap();
        assert_eq!(confirmed.model(), "fake/other");
        assert_eq!(confirmed.observed.as_deref(), Some("low"));
    }

    #[tokio::test]
    async fn headless_model_change_to_fixed_effort_leaves_auto_at_the_same_effective_level() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let auto = session.set_model("fake/primary:auto").await.unwrap();
        assert_eq!(auto.requested.as_deref(), Some("auto"));
        assert_eq!(auto.configured.as_deref(), Some("auto"));
        assert_eq!(auto.observed.as_deref(), Some("medium"));
        let fixed = session.set_model("fake/primary:medium").await.unwrap();
        assert_eq!(fixed.requested.as_deref(), Some("medium"));
        assert_eq!(fixed.configured.as_deref(), Some("medium"));
        assert_eq!(fixed.observed.as_deref(), Some("medium"));
    }

    /// The lane model barrier pins what the registry holds: only a change read back as asked
    /// moves it, so turns on the new model flow and a refused change keeps the old model flowing.
    #[tokio::test]
    async fn only_a_confirmed_model_change_moves_the_barrier_pin() {
        let fake = Fake::start();
        let session = started(&fake).await;
        let pin = || {
            let r = session.inner.settings.links.resolution("h1").unwrap();
            (r.model(), r.requested)
        };
        assert_eq!(pin(), ("fake/primary".to_string(), None));
        fake.set(|s| s.refuse_model = true);
        let refused = session.set_model("fake/other").await.unwrap_err();
        assert!(refused.contains("model not available"), "{refused}");
        assert_eq!(
            pin(),
            ("fake/primary".to_string(), None),
            "a refused change keeps the old model flowing"
        );
        fake.set(|s| s.refuse_model = false);
        assert_eq!(
            session.set_model("fake/other:low").await.unwrap().model(),
            "fake/other"
        );
        assert_eq!(
            pin(),
            ("fake/other".to_string(), Some("low".to_string())),
            "turns on the confirmed model flow"
        );
    }

    #[tokio::test]
    async fn an_unasked_exit_writes_a_stop_record() {
        let fake = Fake::start();
        let session = started(&fake).await;
        fake.exit();
        let snapshot = fake.wait_for(&session, |s| s.stop.is_some()).await;
        assert_eq!(snapshot.stop.clone().unwrap().how, "exited");
        let page = session.events_after(0, 100);
        assert!(!page.missed);
        assert!(matches!(
            page.events.last(),
            Some((_, SessionEvent::Stopped { .. }))
        ));
    }
}
