//! `cataly install | update | rollback | uninstall | check | version | extension | service`, and
//! `cataly status --install` (DESIGN 11; IR req. 13-35, 40). Each operation that changes the
//! program folder holds its lock, verifies before it switches, and ends in one of four outcomes with
//! its own exit status: done, held (nothing changed), switched back, needs attention.

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::json;

use super::args::Parsed;
use super::client::{Client, ClientError};
use super::{Failure, exit, out, owner_language};
use crate::config::{Config, Language};
use crate::proto::{Status, method};
#[cfg(unix)]
use crate::sys::command::{KILL_GRACE, Output, Spec};
use crate::sys::install::attempt::{self, Completion};
#[cfg(windows)]
use crate::sys::install::check_install_links;
#[cfg(unix)]
use crate::sys::install::check_links as check_install_links;
use crate::sys::install::{self as layout_ops, Layout, Staged};
use crate::sys::lock::{self, HubLock, LockOutcome};
use crate::sys::package::{Manager, Package, manager_env, mask_output};
use crate::sys::paths::Paths;
use crate::sys::release::{self, Version};

mod rollback_config;
mod say;
use rollback_config::RollbackConfig;
use say::{Say, Unstopped};

/// The daemon socket answer that decides "running" (IR req. 26).
const HUB_ANSWER: Duration = Duration::from_secs(1);
/// The orderly stop: asked until accepted, at most this long (IR req. 33).
const STOP_WAIT: Duration = Duration::from_mins(1);
/// After a voice call's wind-down, the hub's own end (its socket and lock go) takes at most this.
const END_MARGIN: Duration = Duration::from_secs(15);
/// The new hub must answer with its version within this time.
const START_WAIT: Duration = Duration::from_secs(30);
/// Migration 0022 raises the reader floor to this only while recovery is pending.
const MODEL_RECOVERY_READER: i64 = 22;
/// Released binaries without `store_reader`, verified from their migration registries.
/// No version-range inference: an unlisted report has unknown compatibility.
const RELEASED_READERS: [(&str, i64); 7] = [
    ("0.2.0", 9),
    ("0.2.1", 9),
    ("0.2.2", 9),
    ("0.2.3", 9),
    ("0.2.4", 9),
    ("0.2.5", 9),
    ("0.2.6", 10),
];

/// The four outcomes (IR req. 34).
enum Outcome {
    Done(String),
    Held(String),
    SwitchedBack(String),
    NeedsAttention(String),
}

impl Outcome {
    /// Hides the package manager's settings in what a package update says, whichever program said it
    /// first. A setting of several lines is hidden line by line too: an error often keeps only one.
    fn masked(self) -> Self {
        // A setting that cannot be read stops the update before anything could quote it.
        let values = manager_env(|k| std::env::var_os(k)).unwrap_or_default();
        let mask = |said: String| {
            let secrets = values
                .iter()
                .flat_map(|(_, v)| std::iter::once(v.as_str()).chain(v.lines()));
            mask_output(said.as_bytes(), secrets, false, false)
        };
        match self {
            Self::Done(m) => Self::Done(mask(m)),
            Self::Held(m) => Self::Held(mask(m)),
            Self::SwitchedBack(m) => Self::SwitchedBack(mask(m)),
            Self::NeedsAttention(m) => Self::NeedsAttention(mask(m)),
        }
    }

    /// The command's result; the outcome's prefix in the owner's language.
    fn result(self, say: Say) -> Result<(), Failure> {
        match self {
            Self::Done(m) => {
                out::line(&m);
                Ok(())
            }
            Self::Held(m) => Err(Failure::Status(exit::HELD, format!("{}: {m}", say.held()))),
            Self::SwitchedBack(m) => Err(Failure::Status(
                exit::SWITCHED_BACK,
                format!("{}: {m}", say.switched_back()),
            )),
            Self::NeedsAttention(m) => Err(Failure::Status(
                exit::NEEDS_ATTENTION,
                format!("{}: {m}", say.needs_attention()),
            )),
        }
    }
}

/// The `--help` summary of an install verb in `language`, when it has one other than the command
/// table's English.
pub(super) fn help_summary(language: Language, path: &[&str]) -> Option<&'static str> {
    Say(language).help(path)
}

/// Handles the install verbs; `None` when `p` is not one of them. `install`, `update` and
/// `rollback` speak the owner's language; the other verbs speak English.
pub(crate) fn run(p: &Parsed, paths: &Paths) -> Option<Result<(), Failure>> {
    let owner = || Say(owner_language(paths));
    let english = Say(Language::English);
    if let Err(why) = release::HOST_TARGET
        && (matches!(p.spec.path, ["install" | "update" | "rollback"])
            || (p.spec.path == ["status"] && p.flag("--install")))
    {
        return Some(Outcome::Held(why.into()).result(owner()));
    }
    let (outcome, say) = match p.spec.path {
        ["version"] => {
            version(p.flag("--json"));
            return Some(Ok(()));
        }
        ["extension"] => {
            out::text(crate::omp::extension::file());
            return Some(Ok(()));
        }
        ["status"] if p.flag("--install") => return Some(status(p, paths)),
        ["check"] => return Some(block_on(check(p, paths))),
        ["install"] => {
            let say = owner();
            (block_on(install(p, paths, say)), say)
        }
        ["update"] => return Some(block_on(update(p, paths, owner()))),
        ["rollback"] => {
            let say = owner();
            (block_on(rollback(p, paths, say)), say)
        }
        ["uninstall"] => (block_on(uninstall(p, paths)), english),
        ["service", verb @ ("enable" | "disable")] => {
            (block_on(service(*verb == "enable", paths)), english)
        }
        ["service", "refresh"] => (block_on(refresh_service(paths)), english),
        _ => return None,
    };
    Some(outcome.result(say))
}

pub(super) fn block_on<T>(work: impl Future<Output = T>) -> T {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => {
            // Share the runtime driver by result type without allocating the command future.
            let work: std::pin::Pin<&mut dyn Future<Output = T>> = std::pin::pin!(work);
            rt.block_on(work)
        }
        Err(e) => {
            out::error_line(&format!("cataly: no runtime: {e}"));
            std::process::exit(i32::from(exit::INTERNAL));
        }
    }
}

fn version(as_json: bool) {
    let r = release::report();
    if as_json {
        let mut report = serde_json::to_value(&r).unwrap_or_default();
        if let Some(fields) = report.as_object_mut()
            && std::env::current_exe().is_ok_and(|exe| layout_ops::legacy_core_probe(&exe))
        {
            fields.insert("edition".into(), "core".into());
        }
        out::json(&report);
    } else {
        out::line(&format!(
            "cataly {} ({}, commit {}; OMP {} or newer; bridge protocol {})",
            r.version, r.target, r.commit, r.omp_minimum, r.extension_protocol
        ));
    }
}

fn layout(p: &Parsed) -> Result<Layout, String> {
    match p.value("--prefix") {
        Some(prefix) => Layout::from_env(Some(Path::new(prefix))),
        None => Layout::of_running(),
    }
}

/// Takes the one install lock without waiting (IR req. 22).
fn take_lock(l: &Layout, say: Say) -> Result<HubLock, Outcome> {
    layout_ops::prepare_root(l).map_err(Outcome::Held)?;
    match lock::acquire(&l.lock()) {
        Ok(LockOutcome::Acquired(held)) => Ok(held),
        Ok(LockOutcome::Held { .. }) => Err(Outcome::Held(say.locked())),
        Err(e) => Err(Outcome::Held(e.to_string())),
    }
}

/// The running hub's status when one answers on its socket within 1 s.
fn hub_status(paths: &Paths) -> Option<Status> {
    request_status(paths).ok()
}

fn request_status(paths: &Paths) -> Result<Status, ClientError> {
    read_status(&mut Client::connect(&paths.socket)?)
}

fn read_status(client: &mut Client) -> Result<Status, ClientError> {
    let reply = client.call(method::STATUS, json!({}), HUB_ANSWER)?;
    serde_json::from_value(reply).map_err(|e| ClientError::Protocol(e.to_string()))
}

/// The running hub's version when one answers on its socket within 1 s.
fn hub_version(paths: &Paths) -> Option<String> {
    hub_status(paths).map(|s| s.version)
}

/// The sessions the new hub brought back, once they settled; at [`STOP_WAIT`], what it said last,
/// which may still be recovering.
async fn resumed(paths: &Paths) -> Option<crate::proto::Resumed> {
    let deadline = Instant::now() + STOP_WAIT;
    let mut last = None;
    loop {
        if let Some(r) = hub_status(paths).and_then(|s| s.resumed) {
            if r.settled() {
                return Some(r);
            }
            last = Some(r);
        }
        if Instant::now() >= deadline {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The line `cataly update` and `cataly rollback` add about the sessions the new hub brought back:
/// how the lead came back (or what holds it) and the lanes. Sessions still recovering are said so,
/// never as final; the hub posts the final result to the owner's home room.
async fn sessions_note(paths: &Paths, say: Say) -> String {
    let language = say.0;
    let korean = language == Language::Korean;
    match resumed(paths).await {
        Some(r) => {
            let settled = r.settled();
            let text = crate::jobs::update::resumed_text(language, Some(r));
            let watch = match (settled, korean) {
                (true, _) => "",
                (false, true) => " 진행 상황은 `cataly chat status`로 볼 수 있습니다.",
                (false, false) => " `cataly chat status` shows the progress.",
            };
            if text.is_empty() {
                text
            } else {
                format!("\n{text}{watch}")
            }
        }
        None if korean => format!(
            "\n새 허브의 세션은 {}초가 지나도록 아직 복구 중입니다(대화와 작업은 보존됨). \
             최종 결과는 홈 방으로 알려드리며, `cataly chat status`로 Cataly 상태를 볼 수 있습니다.",
            STOP_WAIT.as_secs()
        ),
        None => format!(
            "\nthe new hub's sessions are still recovering after {} s (conversations and work are kept); \
             the final result goes to your home room, and `cataly chat status` shows Cataly's status",
            STOP_WAIT.as_secs()
        ),
    }
}

/// The lines `cataly update` adds once the new hub answered with its version: that hub updates
/// every configured worker to its own release, one at a time in the background (`worker.update`,
/// docs/design/workers.md 2.8), and says how each ended within a bounded wait, or that some still
/// run.
fn workers_update(paths: &Paths, say: Say) -> String {
    let reply = Client::connect(&paths.socket)
        .and_then(|mut hub| hub.call(method::WORKER_UPDATE, json!({}), super::worker::UPDATE_CALL));
    match reply {
        Ok(reply) => super::worker::update_lines(&reply, say.0).iter().fold(
            String::new(),
            |mut text, line| {
                text.push('\n');
                text.push_str(line);
                text
            },
        ),
        Err(e) => format!("\n{}", say.workers_not_updated(&e.to_string())),
    }
}

/// IR req. 25: absent OMP only warns. A present but incompatible or unverifiable
/// executable holds a switch; only a first install may proceed with a warning.
async fn omp_gate(paths: &Paths, minimum: &str, first: bool, say: Say) -> Result<(), Outcome> {
    let Some(min) = Version::parse(minimum) else {
        return Ok(());
    };
    let cfg = loaded(paths);
    let path = crate::omp::resolve(cfg.as_ref().map_or("omp", |cfg| cfg.omp.path.as_str()));
    let Some(path) = path else {
        out::line(&say.warning(&say.omp_missing()));
        return Ok(());
    };
    let why = match crate::omp::probe::version(&path).await {
        Ok(v) if (v.0, v.1, v.2) >= min.core => return Ok(()),
        Ok(v) => say.omp_too_old(&v.to_string(), minimum),
        Err(_) => match say.0 {
            Language::Korean => format!(
                "설정된 OMP 버전을 확인하지 못했습니다. `cataly setup --omp <path>`로 {minimum} 이상을 선택하세요."
            ),
            Language::English => format!(
                "Could not verify the configured OMP; select OMP {minimum} or newer with `cataly setup --omp <path>`."
            ),
        },
    };
    if first {
        out::line(&say.warning(&why));
        Ok(())
    } else {
        Err(Outcome::Held(why))
    }
}

#[cfg(unix)]
fn path_note(l: &Layout) {
    let dir = l.command.parent().map_or_default(Path::to_path_buf);
    let on_path =
        std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d == dir));
    if !on_path {
        out::line(&format!(
            "note: {} is not on PATH; add it in your shell profile to run `cataly` by name",
            dir.display()
        ));
    }
}

/// `cataly install --from <folder>`: a first install, a reinstall (no change) or an update from a
/// local folder of release assets (IR req. 19).
async fn install(p: &Parsed, paths: &Paths, say: Say) -> Outcome {
    if let Some(candidate) = p.value("--preflight") {
        return preflight(Path::new(candidate), paths).await;
    }
    let Some(from) = p.value("--from").map(PathBuf::from) else {
        return Outcome::Held("--from <folder of release assets> is required".into());
    };
    let l = match layout(p) {
        Ok(l) => l,
        Err(e) => return Outcome::Held(e),
    };
    // `install --from` always targets the native layout, even when npm or Bun supplied
    // the command. Never use the invoking package as the destination or the runtime.
    #[cfg(windows)]
    let l = if l.package.is_some() {
        match Layout::from_env(None) {
            Ok(native) => native,
            Err(e) => return Outcome::Held(e),
        }
    } else {
        l
    };
    #[cfg(unix)]
    if let Err(e) = crate::sys::service::created(&l) {
        return Outcome::Held(e);
    }
    // A foreign file at a link path refuses before anything, the program folder included, exists.
    #[cfg(windows)]
    if let Err(e) = program_separate(&l, paths) {
        return Outcome::Held(e);
    }
    if let Err(e) = check_install_links(&l) {
        return Outcome::Held(e);
    }
    let _lock = match take_lock(&l, say) {
        Ok(g) => g,
        Err(o) => return o,
    };
    if let Err(e) = layout_ops::clear_staging(&l) {
        return Outcome::Held(e);
    }
    let source = std::fs::canonicalize(&from)
        .unwrap_or(from)
        .display()
        .to_string();
    let outcome = from_folder(&l, paths, Path::new(&source), &source, false, say).await;
    #[cfg(windows)]
    if matches!(outcome, Outcome::Done(_))
        && !p.flag("--no-path")
        && let Err(e) = layout_ops::register_user_path(&l)
    {
        return Outcome::NeedsAttention(format!(
            "Cataly is installed, but could not register its command directory in the user PATH: {e}; rerun install.ps1 after resolving this or use -NoPath"
        ));
    }
    outcome
}

/// Verifies the folder, then installs, reinstalls or updates. Holds the lock.
async fn from_folder(
    l: &Layout,
    paths: &Paths,
    from: &Path,
    source: &str,
    restart: bool,
    say: Say,
) -> Outcome {
    if let Err(e) = check_install_links(l) {
        return Outcome::Held(e);
    }
    let staged = match layout_ops::stage(l, from, source).await {
        Ok(s) => s,
        Err(e) => return Outcome::Held(say.nothing_changed(&e)),
    };
    #[cfg(windows)]
    match layout_ops::repair_current(l, &staged) {
        Ok(Some(backup)) => out::line(&format!(
            "Saved the old `current` folder at {}",
            backup.display()
        )),
        Ok(None) => {}
        Err(why) => {
            staged.discard();
            return Outcome::Held(why);
        }
    }
    let Some(current) = l.current_version() else {
        return first_install(l, paths, staged, say).await;
    };
    let (new, old) = (
        Version::parse(&staged.record.version),
        Version::parse(&current),
    );
    match (new, old) {
        (Some(n), Some(o)) if n == o => {
            let result = layout_ops::place(l, staged).and_then(|_| layout_ops::create_links(l));
            #[cfg(unix)]
            let result = result.and_then(|()| layout_ops::sync_runtime(l).map(drop));
            #[cfg(windows)]
            let result = result.and_then(|()| layout_ops::settle_records(l, None).map(drop));
            match result {
                Ok(()) => update_current(l, paths, &current, restart, None, say).await,
                Err(e) => Outcome::Held(e),
            }
        }
        (Some(n), Some(o)) if n < o => {
            staged.discard();
            Outcome::Held(say.older_than_installed(&n.to_string(), &o.to_string()))
        }
        _ => switch_to(l, paths, staged, &current, restart, say).await,
    }
}

/// A first install here. State a removed install left behind is kept, so its store is checked too.
async fn first_install(l: &Layout, paths: &Paths, staged: Staged, say: Say) -> Outcome {
    if let Err(why) = store_preflight(paths, &staged.report, release::VERSION) {
        staged.discard();
        return Outcome::Held(why);
    }
    let _ = omp_gate(paths, &staged.report.omp_minimum, true, say).await;
    let version = staged.record.version.clone();
    let result = layout_ops::place(l, staged)
        .and_then(|_| layout_ops::switch(l, &version))
        .and_then(|()| layout_ops::settle_records(l, None).map(drop))
        .and_then(|()| layout_ops::create_links(l))
        .and_then(|()| layout_ops::retain(l));
    match result {
        Ok(()) => {
            #[cfg(unix)]
            path_note(l);
            Outcome::Done(format!(
                "cataly {version} installed in {}; nothing was started (see `cataly setup`)",
                l.root.display()
            ))
        }
        Err(e) => Outcome::NeedsAttention(format!("{e}; run `cataly status --install`")),
    }
}

/// Activates a newer staged version over `current`. A running hub is restarted on it when `restart`
/// is set, else left on `current` until it next starts.
async fn switch_to(
    l: &Layout,
    paths: &Paths,
    staged: Staged,
    current: &str,
    restart: bool,
    say: Say,
) -> Outcome {
    if let Err(o) = omp_gate(paths, &staged.report.omp_minimum, false, say).await {
        staged.discard();
        return o;
    }
    if let Err(why) = store_preflight(paths, &staged.report, current) {
        staged.discard();
        return Outcome::Held(why);
    }
    let answering = hub_version(paths).is_some();
    let running = answering && restart;
    #[cfg(windows)]
    if running && let Err(e) = layout_ops::preflight_extension(l) {
        staged.discard();
        return Outcome::Held(e);
    }
    let closed = if running {
        if let Err(why) = stop_hub(paths, say).await {
            staged.discard();
            return Outcome::Held(why);
        }
        Some(Instant::now())
    } else {
        None
    };
    let version = staged.record.version.clone();
    if let Err(e) = layout_ops::place(l, staged) {
        if running && start_and_wait(l, paths, current, say).await.is_err() {
            return Outcome::NeedsAttention(say.not_started_again(&e));
        }
        return Outcome::Held(e);
    }
    if let Some(closed) = closed {
        return restart_switch(l, paths, &version, current, closed, say).await;
    }
    match activate(l, &version, current) {
        Ok(()) => Outcome::Done(say.switched_files(current, &version, answering)),
        Err(e) => Outcome::NeedsAttention(say.see_status_install(&e)),
    }
}

fn activate(l: &Layout, version: &str, was: &str) -> Result<(), String> {
    layout_ops::switch(l, version)?;
    layout_ops::settle_records(l, Some(was))?;
    layout_ops::retain(l)
}

/// IR req. 33: orderly stop (refused while busy, held after 60 s), switch, start the new hub the
/// way the old one ran, and wait 30 s for it to report the new version; else switch back.
async fn restart_switch(
    l: &Layout,
    paths: &Paths,
    version: &str,
    was: &str,
    closed: Instant,
    say: Say,
) -> Outcome {
    if let Err(e) = layout_ops::switch(l, version)
        .and_then(|()| layout_ops::settle_records(l, Some(was)).map(drop))
    {
        if l.current_version().as_deref() == Some(was) {
            return match start_and_wait(l, paths, was, say).await {
                Ok(()) => Outcome::Held(e),
                Err(_) => Outcome::NeedsAttention(say.not_started_again(&e)),
            };
        }
        return Outcome::NeedsAttention(say.stopped_see_status_install(&e));
    }
    let outcome = start_native(l, paths, version, was, closed, say).await;
    if matches!(outcome, Outcome::Done(_)) {
        let _ = layout_ops::retain(l);
    }
    outcome
}

/// A native activation may have happened on an earlier invocation. Never switch to the
/// active version again or change which release is previous just to restart the hub.
async fn start_native(
    l: &Layout,
    paths: &Paths,
    version: &str,
    was: &str,
    closed: Instant,
    say: Say,
) -> Outcome {
    match start_and_wait(l, paths, version, say).await {
        Ok(()) => restarted(paths, was, version, closed, say).await,
        Err(why) => {
            let _ = stop_hub(paths, say).await;
            if let Err(outcome) = can_switch_back(Previous::Native(l), paths, &why, was, say).await
            {
                return outcome;
            }
            let back = layout_ops::switch(l, was)
                .and_then(|()| layout_ops::settle_records(l, Some(version)).map(drop));
            if let Err(e) = back {
                return Outcome::NeedsAttention(say.switch_back_failed(&why, was, &e));
            }
            match start_and_wait(l, paths, was, say).await {
                Ok(()) => Outcome::SwitchedBack(say.came_back(version, &why, was)),
                Err(e) => Outcome::NeedsAttention(say.neither_came_up(version, &why, was, &e)),
            }
        }
    }
}

async fn restarted(paths: &Paths, was: &str, version: &str, closed: Instant, say: Say) -> Outcome {
    let answered = closed.elapsed().as_millis();
    let sessions = sessions_note(paths, say).await;
    Outcome::Done(format!(
        "{}{sessions}{}",
        say.switched(was, version, answered),
        workers_update(paths, say)
    ))
}

/// A package manager replaces the old binary; only its known store support survives.
enum Previous<'a> {
    Native(&'a Layout),
    Package(i64),
}

/// A failed start can already have migrated the store or left a model change pending.
async fn can_switch_back(
    previous: Previous<'_>,
    paths: &Paths,
    why: &str,
    was: &str,
    say: Say,
) -> Result<(), Outcome> {
    let refused = |e: String| Outcome::NeedsAttention(say.switch_back_refused(why, was, &e));
    let floor = layout_ops::store_floor(&paths.db_file()).map_err(refused)?;
    let reader = match previous {
        Previous::Package(reader) => Some(reader),
        Previous::Native(l) => {
            // The CLI may already be the new release. Only the retained, verified
            // predecessor can vouch for its own reader, not the updater.
            let record = layout_ops::role(l, "previous")
                .filter(|r| r.version == was)
                .ok_or_else(|| refused(say.no_previous()))?;
            layout_ops::verify_files(l, &record).map_err(refused)?;
            reader(&native_report(l, was).await.map_err(refused)?)
        }
    };
    let Some(floor) = floor.filter(|f| reader.is_none_or(|r| r < *f)) else {
        return Ok(());
    };
    if floor == MODEL_RECOVERY_READER {
        return Err(refused(model_change_refusal(say.0, was)));
    }
    Err(Outcome::NeedsAttention(say.store_moved_on(why, floor, was)))
}

/// Read the selected binary (not necessarily this CLI) after verifying its files.
async fn native_report(l: &Layout, version: &str) -> Result<release::Report, String> {
    let report = release::candidate_report(&l.binary_of(version)).await?;
    if report.version != version || report.target != release::TARGET {
        return Err(format!("version {version} does not match its record"));
    }
    Ok(report)
}

/// Asks the hub to stop until it accepts, then waits for it to end. A busy session (the lead or a
/// lane working or waiting on a dialog) refuses; it is never stopped, and after 60 s the owner is
/// told, in his language, which session the switch waits for. Sessions the owner started with OMP
/// himself are not the hub's and are never asked. A hub that accepts while a voice call runs ends
/// only once the call has wound down, within the bound its answer names: that bound is waited for,
/// and the owner told so.
async fn stop_hub(paths: &Paths, say: Say) -> Result<(), String> {
    stop_hub_within(paths, STOP_WAIT, END_MARGIN, say).await
}

/// [`stop_hub`], given up after `wait`, or after the voice wind-down the accepting hub names plus
/// `margin` when that is later.
async fn stop_hub_within(
    paths: &Paths,
    wait: Duration,
    margin: Duration,
    say: Say,
) -> Result<(), String> {
    ask_stop(paths, wait, margin, say)
        .await
        .map_err(|left| say.not_stopped(&left))
}

/// [`stop_hub_within`] with the reason alone: what it left unchanged is the caller's to say.
async fn ask_stop(
    paths: &Paths,
    wait: Duration,
    margin: Duration,
    say: Say,
) -> Result<(), Unstopped> {
    let deadline = Instant::now() + wait;
    let mut said = String::new();
    loop {
        let answer =
            Client::connect(&paths.socket).and_then(|mut c| request_stop(&mut c, method::HUB_STOP));
        let body = match answer {
            Err(ClientError::Remote(body)) if body.code == crate::proto::code::BUSY => body,
            answer => return finish_stop(paths, answer, deadline, margin, say).await,
        };
        let busy = body.message.trim_start_matches("busy: ");
        if Instant::now() >= deadline {
            return Err(Unstopped::Busy(busy.to_owned()));
        }
        if busy != said {
            out::line(&say.busy_waiting(busy));
            busy.clone_into(&mut said);
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

fn request_stop(client: &mut Client, method: &str) -> Result<crate::proto::Stopping, ClientError> {
    let reply = client.call(method, json!({}), Duration::from_secs(5))?;
    // An older hub answers `null`: no additional wind-down bound.
    Ok(serde_json::from_value(reply).unwrap_or_default())
}

async fn finish_stop(
    paths: &Paths,
    answer: Result<crate::proto::Stopping, ClientError>,
    mut deadline: Instant,
    margin: Duration,
    say: Say,
) -> Result<(), Unstopped> {
    let voice = match answer {
        Ok(stop) => stop.voice_wind_down_s,
        Err(ClientError::NoHub) => None,
        // A hub may end before the answer can be read. Only its end proves it stopped.
        Err(e @ (ClientError::Closed | ClientError::Io(_))) => {
            return if ended_by(paths, deadline).await {
                Ok(())
            } else {
                Err(Unstopped::Failed(e.to_string()))
            };
        }
        Err(e) => return Err(Unstopped::Failed(e.to_string())),
    };
    if let Some(seconds) = voice {
        out::line(&say.voice_winding_down(seconds));
        deadline = deadline.max(Instant::now() + Duration::from_secs(seconds) + margin);
    }
    if ended_by(paths, deadline).await {
        return Ok(());
    }
    Err(voice.map_or(Unstopped::Late, Unstopped::LateVoice))
}

/// Stops an updated hub that did not come up, and the restart its service has scheduled for it: a
/// free lock and no socket are also what the 5 s before that restart look like. Returns the hub's own
/// lock: while it is held, no hub started elsewhere can open the store and migrate it.
async fn stop_failed_hub(l: &Layout, paths: &Paths, say: Say) -> Result<HubLock, String> {
    ask_stop(paths, STOP_WAIT, END_MARGIN, say)
        .await
        .map_err(|left| say.still_running(&left))?;
    cancel_restart(paths, say, async || crate::sys::service::stop(l).await).await
}

/// A replacement can win the lock just after `ask_stop` observes the old hub's exit. Never
/// signal that replacement through systemd or launchd. The Windows supervisor checks this
/// same lock before retrying; waiting for it to exit under the lock also excludes its retry.
async fn cancel_restart(
    paths: &Paths,
    say: Say,
    stop: impl AsyncFnOnce() -> Result<(), String>,
) -> Result<HubLock, String> {
    let held = match lock::acquire_hub(&paths.lock_file()) {
        Ok(LockOutcome::Acquired(held)) => held,
        Ok(LockOutcome::Held { .. }) => return Err(say.another_hub()),
        Err(e) => return Err(e.to_string()),
    };
    stop().await.map_err(|e| say.service_not_stopped(&e))?;
    Ok(held)
}

/// Waits until the hub has ended or `deadline` has passed; whether it ended.
async fn ended_by(paths: &Paths, deadline: Instant) -> bool {
    loop {
        if hub_gone(paths) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Whether the hub has ended: no process holds its lock (DESIGN 2.1), which goes only as the hub
/// exits, so a new hub can take it. Without a lock file in this command's state directory, the
/// hub's socket being gone shows it.
fn hub_gone(paths: &Paths) -> bool {
    match lock::is_held(&paths.lock_file()) {
        Ok(held) => !held,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(windows)]
            {
                matches!(Client::connect(&paths.socket), Err(ClientError::NoHub))
            }
            #[cfg(unix)]
            {
                std::fs::symlink_metadata(&paths.socket)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            }
        }
        Err(_) => false,
    }
}

/// The config file, when it exists and is valid.
fn loaded(paths: &Paths) -> Option<Config> {
    if !paths.config_file.exists() {
        return None;
    }
    crate::config::load(&paths.config_file).ok()
}

/// A reported capability is authoritative; otherwise only an exact known release is admitted.
fn reader(candidate: &release::Report) -> Option<i64> {
    candidate.store_reader.or_else(|| {
        RELEASED_READERS
            .iter()
            .find_map(|(version, reader)| (*version == candidate.version).then_some(*reader))
    })
}

fn reads(candidate: &release::Report, floor: i64) -> bool {
    reader(candidate).is_some_and(|reader| floor <= reader)
}

fn model_change_refusal(language: Language, candidate: &str) -> String {
    match language {
        Language::Korean => format!(
            "{candidate} 버전은 미완료 모델 변경을 복구할 수 없습니다. 현재 허브에서 모델 변경을 \
             완료한 뒤 다시 시도하세요."
        ),
        Language::English => format!(
            "version {candidate} cannot recover a pending model change. Finish the model change \
             in the current hub before switching versions."
        ),
    }
}

/// Refuses a switch from `current` to `candidate` when the candidate's hub could not open the store
/// and would refuse to start. Reads the store's reader floor without writing; runs before anything
/// is stopped or switched. A store that cannot be read refuses too. Return the
/// observed floor for a package update whose old binary is no longer on disk.
fn store_preflight(
    paths: &Paths,
    candidate: &release::Report,
    current: &str,
) -> Result<Option<i64>, String> {
    let floor = match layout_ops::store_floor(&paths.db_file()) {
        Ok(None) => return Ok(None),
        Ok(Some(floor)) => floor,
        Err(e) => return Err(format!("{e}; nothing was stopped or switched")),
    };
    if reads(candidate, floor) {
        return Ok(Some(floor));
    }
    // Do not recommend restoring a pre-migration backup to get past a recoverable hold.
    if floor == MODEL_RECOVERY_READER {
        return Err(model_change_refusal(
            owner_language(paths),
            &candidate.version,
        ));
    }
    let copy = layout_ops::store_copies(&paths.backup_dir)
        .into_iter()
        .find(|(_, path)| {
            layout_ops::store_floor(path).is_ok_and(|f| f.is_some_and(|f| reads(candidate, f)))
        })
        .map(|(_, path)| path);
    Err(store_refusal(
        owner_language(paths),
        &Refusal {
            candidate: &candidate.version,
            reader: reader(candidate),
            floor,
            current,
            store: &paths.db_file(),
            copy: copy.as_deref(),
        },
    ))
}

/// What a store refusal names.
struct Refusal<'a> {
    candidate: &'a str,
    reader: Option<i64>,
    floor: i64,
    current: &'a str,
    store: &'a Path,
    copy: Option<&'a Path>,
}

/// Why the switch is refused and the way out, in the owner's language.
fn store_refusal(language: Language, r: &Refusal<'_>) -> String {
    let (candidate, floor, current, store) = (r.candidate, r.floor, r.current, r.store.display());
    match language {
        Language::Korean => {
            let why = r.reader.map_or_else(
                || format!("{candidate} 버전은 어떤 저장소를 읽을 수 있는지 알려주지 않습니다"),
                |reader| {
                    format!("{candidate} 버전은 스키마 {reader}까지 읽고, 이 저장소는 {floor} 이상을 요구합니다")
                },
            );
            let way = r.copy.map_or_else(
                || {
                    format!(
                        "{current} 버전을 그대로 쓰세요. 업그레이드 전 저장소 사본이 없어 되돌릴 저장소가 없습니다."
                    )
                },
                |copy| {
                    format!(
                        "{current} 버전을 그대로 쓰거나, 허브를 멈추고 업그레이드 전에 허브가 만든 저장소 사본 {}을(를) \
                         {store} 자리에 복원한 뒤 다시 시도하세요. 사본 이후의 대화는 사본에 없습니다.",
                        copy.display()
                    )
                },
            );
            format!(
                "대화 보존을 위해 저장소를 업그레이드했습니다. {candidate} 버전은 이 저장소를 읽을 수 없습니다 ({why}). \
                 아무것도 멈추거나 바꾸지 않았습니다. {way}"
            )
        }
        Language::English => {
            let why = r.reader.map_or_else(
                || format!("{candidate} does not say which store it reads"),
                |reader| format!("{candidate} reads schema {reader}; this store needs {floor}"),
            );
            let way = r.copy.map_or_else(
                || {
                    format!(
                        "Stay on {current}; there is no store copy from before the upgrade to restore."
                    )
                },
                |copy| {
                    format!(
                        "Stay on {current}, or stop the hub, restore the store copy the hub made before the \
                         upgrade, {}, in place of {store}, and try again; conversation since that copy is not in it.",
                        copy.display()
                    )
                },
            );
            format!(
                "the store was upgraded for conversation safety; version {candidate} cannot read it ({why}). \
                 Nothing was stopped or switched. {way}"
            )
        }
    }
}

/// `cataly install --preflight <binary>`: whether that binary can read the store; changes nothing.
/// `install.sh` runs it through the installed version before it replaces anything.
async fn preflight(candidate: &Path, paths: &Paths) -> Outcome {
    let report = match release::candidate_report(candidate).await {
        Ok(r) => r,
        Err(e) => return Outcome::Held(format!("{e}; nothing changed")),
    };
    match store_preflight(paths, &report, release::VERSION) {
        Ok(_) => Outcome::Done(format!("cataly {} can read the store", report.version)),
        Err(why) => Outcome::Held(why),
    }
}

/// On Unix the marker names the definition. Windows keeps its own sign-in registration.
pub(super) fn has_service(l: &Layout) -> Result<bool, String> {
    #[cfg(unix)]
    {
        crate::sys::service::created(l).map(|path| path.is_some())
    }
    #[cfg(windows)]
    {
        l.service_marker().try_exists().map_err(|e| e.to_string())
    }
}

/// Starts the hub through the user service Cataly created, else detached from the runtime, and
/// waits for it.
async fn start_and_wait(l: &Layout, paths: &Paths, version: &str, say: Say) -> Result<(), String> {
    #[cfg(unix)]
    if has_service(l)? {
        rewrite_service(l, version).await?;
        crate::sys::service::start().await?;
    } else {
        use std::os::unix::process::CommandExt;
        layout_ops::sync_runtime(l)?;
        std::process::Command::new(l.hub_command())
            .arg("hub")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|e| say.hub_not_started(&e.to_string()))?;
    }
    #[cfg(windows)]
    spawn_detached_hub(l).map_err(|err| say.hub_not_started(&err))?;
    wait_for_started_hub(paths, version, say).await
}

async fn wait_for_started_hub(paths: &Paths, version: &str, say: Say) -> Result<(), String> {
    let deadline = Instant::now() + START_WAIT;
    while Instant::now() < deadline {
        if hub_version(paths).as_deref() == Some(version) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(say.no_hub_reported(version, START_WAIT.as_secs()))
}

/// Keep the wizard's and updater's pipes out of the long-lived hub. Redirecting stdio
/// alone leaves the original inheritable handles open, so the caller never gets EOF.
#[cfg(windows)]
fn spawn_detached_hub(layout: &Layout) -> Result<(), String> {
    layout_ops::sync_runtime(layout)?;
    let (binary, arg) = if layout.service_marker().exists() {
        // The installed command loads the registered environment before starting its child.
        (layout.installed_command(), crate::sys::service::STARTUP_ARG)
    } else {
        (layout.hub_command(), "hub")
    };
    spawn_detached(&binary, arg).map(drop)
}

#[cfg(windows)]
fn spawn_detached(binary: &Path, arg: &str) -> Result<winsafe::guard::CloseHandlePiGuard, String> {
    let binary = binary
        .to_str()
        .ok_or("The installed path is not Unicode.")?;
    // Specify null stdio as well as disabling handle inheritance: with default stdio, a
    // redirected parent can still supply the child's standard handles.
    let mut startup = winsafe::STARTUPINFO::default();
    startup.dwFlags = winsafe::co::STARTF::USESTDHANDLES;
    winsafe::CreateProcess(
        Some(binary),
        Some(&format!("\"{binary}\" {arg}")),
        None,
        None,
        false,
        winsafe::co::CREATE::NO_WINDOW,
        &[],
        None,
        &mut startup,
    )
    .map_err(|err| err.to_string())
}

/// Starts the installed wizard's hub now without opting into sign-in startup.
#[cfg(windows)]
pub(super) async fn start_onboarding_hub(
    paths: &Paths,
    language: Language,
    digest: &str,
) -> Result<(), String> {
    let mut client = match Client::connect(&paths.socket) {
        Ok(client) => client,
        Err(ClientError::NoHub) => {
            let layout = Layout::of_running()?;
            let version = layout.current_version().ok_or("Cataly is not installed")?;
            let say = Say(language);
            spawn_detached_hub(&layout).map_err(|err| say.hub_not_started(&err))?;
            wait_for_started_hub(paths, &version, say).await?;
            Client::connect(&paths.socket).map_err(|err| err.to_string())?
        }
        Err(err) => return Err(err.to_string()),
    };
    let status = |client: &mut Client| -> Result<Status, String> {
        let reply = client
            .call(method::STATUS, json!({}), HUB_ANSWER)
            .map_err(|err| err.to_string())?;
        serde_json::from_value(reply).map_err(|err| err.to_string())
    };
    let mut observed = status(&mut client)?;
    if observed.version != release::VERSION {
        return Err(format!(
            "The running hub is still on {}. Close it and reopen Cataly Setup to finish the update.",
            observed.version
        ));
    }
    if observed.config_error.is_some() || observed.config_digest.as_deref() != Some(digest) {
        client
            .call(method::CONFIG_RELOAD, json!({}), super::CALL_TIMEOUT)
            .map_err(|err| format!("Cataly is running but could not apply the settings: {err}"))?;
        observed = status(&mut client)?;
    }
    if let Some(error) = observed.config_error {
        return Err(format!("Cataly could not apply the settings: {error}"));
    }
    if observed.config_digest.as_deref() != Some(digest) {
        return Err("Cataly's settings changed during setup. Select Retry to apply them.".into());
    }
    Ok(())
}

/// How long `version`'s binary may take to rewrite the service definition.
#[cfg(unix)]
const REFRESH_WAIT: Duration = Duration::from_secs(60);
/// What that binary needs to find this user's files and service manager, besides the variables
/// every child gets.
#[cfg(unix)]
const REFRESH_ENV: [&str; 7] = [
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "PI_CODING_AGENT_DIR",
    "PI_CONFIG_DIR",
];

/// Has `version`'s own binary rewrite the service definition and the manager reload it, so the
/// hub starts with the definition that version writes. A binary from before `service refresh`
/// keeps the definition as it is.
#[cfg(unix)]
async fn rewrite_service(l: &Layout, version: &str) -> Result<(), String> {
    let binary = l.binary_of(version);
    if !release::candidate_report(&binary).await?.service_refresh {
        return Ok(());
    }
    let argv = [
        binary.display().to_string(),
        "service".into(),
        "refresh".into(),
    ];
    let values: Vec<(&str, String)> = REFRESH_ENV
        .iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| (*k, v)))
        .collect();
    let env: Vec<(&str, &str)> = values.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let done = crate::sys::command::run(&Spec {
        argv: &argv,
        cwd: None,
        env: &env,
        timeout: REFRESH_WAIT,
        kill_grace: KILL_GRACE,
        output_cap: 64 * 1024,
        output: Output::Capture,
    })
    .await
    .map_err(|e| format!("the service of {version} was not rewritten: {e}"))?;
    if done.success() {
        return Ok(());
    }
    // Masked before the first line is taken: a package manager's setting may hold line breaks, or be
    // cut where the output was.
    let settings = if l.package.is_some() {
        manager_env(|k| std::env::var_os(k))?
    } else {
        Vec::new()
    };
    let said = mask_output(
        &done.stderr,
        settings.iter().map(|(_, v)| v.as_str()),
        false,
        done.truncated,
    );
    Err(format!(
        "the service of {version} was not rewritten: {}",
        said.lines().next().unwrap_or("no message")
    ))
}

/// `cataly update [--from <folder> | --tag <tag>] [--no-restart]`.
async fn update(p: &Parsed, paths: &Paths, say: Say) -> Result<(), Failure> {
    // Publish before releasing the install lock, including after the new hub answers.
    let finish = |outcome: Outcome| {
        let result = outcome.result(say);
        if let Ok(id) = std::env::var(attempt::ENV) {
            let completion = match &result {
                Ok(()) => Completion::Done,
                Err(Failure::Status(code, text)) => Completion::from_status(*code, text),
                Err(_) => return result,
            };
            if let Err(e) = attempt::finish(&paths.logs_dir.join("update.log"), &id, completion) {
                out::error_line(&say.warning(&e));
            }
        }
        result
    };
    let l = match layout(p) {
        Ok(l) => l,
        Err(e) => return finish(Outcome::Held(e)),
    };
    let _lock = match take_lock(&l, say) {
        Ok(g) => g,
        Err(o) => return finish(o),
    };
    let outcome = update_locked(&l, p, paths, say).await;
    finish(if l.package.is_some() {
        outcome.masked()
    } else {
        outcome
    })
}

impl Completion {
    /// Keep the same bounded diagnostic as the old log tail, after masking.
    pub(crate) fn from_status(code: u8, text: &str) -> Self {
        let detail = || {
            text.split_at(text.floor_char_boundary(64 * 1024))
                .0
                .to_owned()
        };
        match code {
            exit::OK => Self::Done,
            exit::SWITCHED_BACK => Self::SwitchedBack(detail()),
            exit::NEEDS_ATTENTION => Self::NeedsAttention(detail()),
            _ => Self::Held,
        }
    }
}

async fn update_locked(l: &Layout, p: &Parsed, paths: &Paths, say: Say) -> Outcome {
    // Even a same-version local update may repair the runtime before deciding to restart.
    #[cfg(unix)]
    if let Err(e) = crate::sys::service::created(l) {
        return Outcome::Held(e);
    }
    if let Some(package) = &l.package {
        return package_update(l, package, p, paths, say).await;
    }
    let Some(current) = l.current_version() else {
        return Outcome::Held(say.not_installed());
    };
    let restart = !p.flag("--no-restart");
    if let Err(e) = layout_ops::clear_staging(l) {
        return Outcome::Held(e);
    }
    if let Some(from) = p.value("--from") {
        let source = std::fs::canonicalize(from)
            .map_or_else(|_| from.to_string(), |p| p.display().to_string());
        return from_folder(l, paths, Path::new(&source), &source, restart, say).await;
    }
    let release = match fetch(paths, p.value("--tag"), say).await {
        Ok(r) => r,
        Err(e) => return Outcome::Held(e),
    };
    if Version::parse(&current).is_some_and(|c| release.version <= c) {
        return update_current(l, paths, &current, restart, Some(&release), say).await;
    }
    let dir = match layout_ops::fresh_staging(l, "download") {
        Ok(d) => d,
        Err(e) => return Outcome::Held(say.nothing_changed(&e)),
    };
    let outcome = match download(&dir, &release).await {
        Ok(()) => {
            let source = format!(
                "https://github.com/{}/releases/tag/{}",
                release::REPOSITORY,
                release.tag
            );
            from_folder(l, paths, &dir, &source, restart, say).await
        }
        Err(e) => Outcome::Held(say.nothing_changed(&e)),
    };
    let _ = std::fs::remove_dir_all(&dir);
    outcome
}

/// The files are already current. `install` and `--no-restart` stop here, but an
/// ordinary update must finish an earlier files-only update on the owner's socket.
async fn update_current(
    l: &Layout,
    paths: &Paths,
    current: &str,
    restart: bool,
    online: Option<&release::Release>,
    say: Say,
) -> Outcome {
    let unchanged = || {
        Outcome::Done(match online {
            Some(r) => say.up_to_date(current, &r.tag),
            None => say.already_installed(current),
        })
    };
    let Some(target) = Version::parse(current) else {
        return Outcome::Held("unreadable installed version".into());
    };
    if !restart || online.is_some_and(|r| r.version < target) {
        return unchanged();
    }
    let was = match request_status(paths) {
        Ok(hub) => hub.version,
        Err(ClientError::NoHub) => return unchanged(),
        Err(e) => return Outcome::Held(e.to_string()),
    };
    match Version::parse(&was) {
        None => return Outcome::Held("unreadable running hub version".into()),
        Some(v) if v >= target => return unchanged(),
        Some(_) => {}
    }

    let package = l
        .package
        .as_ref()
        .and_then(|p| p.manager.as_ref().map(|m| (p, m)));
    let report = if let Some((package, _)) = package {
        installed_report(package, current, say).await
    } else {
        // `--from` already checked the links and placed the signed, verified
        // files. An online check fetched metadata only.
        if online.is_some() {
            let Some(record) = l.record(current) else {
                return Outcome::Held(format!("version {current} has no record"));
            };
            if let Err(e) =
                layout_ops::check_links(l).and_then(|()| layout_ops::verify_files(l, &record))
            {
                return Outcome::Held(e);
            }
        }
        native_report(l, current).await
    };
    let report = match report {
        Ok(report) => report,
        Err(e) => return Outcome::Held(e),
    };
    if let Err(o) = omp_gate(paths, &report.omp_minimum, false, say).await {
        return o;
    }
    let floor = match store_preflight(paths, &report, &was) {
        Ok(floor) => floor,
        Err(e) => return Outcome::Held(e),
    };
    #[cfg(windows)]
    if package.is_none()
        && let Err(e) = layout_ops::preflight_extension(l)
    {
        return Outcome::Held(e);
    }
    if let Err(e) = stop_hub(paths, say).await {
        return Outcome::Held(e);
    }
    let closed = Instant::now();
    if let Some((package, manager)) = package {
        let back = Back {
            l,
            package,
            manager,
            paths,
            current: &was,
            say,
        };
        // This CLI is B, not A. A was serving the preflight store, but we cannot
        // assume A could read a higher floor left by a failed start of B.
        back.start(current, closed, floor.unwrap_or_default()).await
    } else {
        start_native(l, paths, current, &was, closed, say).await
    }
}

/// `cataly update [--tag <tag>] [--no-restart]` of an npm or Bun install: the package manager
/// that installed this binary installs the release's version over it, with the same ordered stop,
/// restart and wait as a switch. When the new version cannot run here, the earlier one is
/// installed again the same way once the failed hub has stopped and the store still allows it.
async fn package_update(
    l: &Layout,
    package: &Package,
    p: &Parsed,
    paths: &Paths,
    say: Say,
) -> Outcome {
    let Some(manager) = &package.manager else {
        return Outcome::Held(say.foreign_package(&package.dir.display().to_string()));
    };
    if p.value("--from").is_some() {
        return Outcome::Held(say.package_from(manager.name()));
    }
    if let Err(e) = manager_env(|k| std::env::var_os(k)) {
        return Outcome::Held(say.nothing_changed(&e));
    }
    let current = release::VERSION;
    let release = match fetch(paths, p.value("--tag"), say).await {
        Ok(r) => r,
        Err(e) => return Outcome::Held(e),
    };
    if Version::parse(current).is_some_and(|c| release.version <= c) {
        return update_current(
            l,
            paths,
            current,
            !p.flag("--no-restart"),
            Some(&release),
            say,
        )
        .await;
    }
    let version = release.version.to_string();
    #[cfg(windows)]
    if let Err(e) = package.check_image() {
        return Outcome::Held(e);
    }
    let answering = hub_version(paths).is_some();
    let running = answering && !p.flag("--no-restart");
    let closed = if running {
        if let Err(why) = stop_hub(paths, say).await {
            return Outcome::Held(why);
        }
        Some(Instant::now())
    } else {
        None
    };
    out::line(&say.installing(&version, manager.name()));
    let back = Back {
        l,
        package,
        manager,
        paths,
        current,
        say,
    };
    #[cfg(windows)]
    if let Err(e) = package.release_image(manager) {
        return back.go(running, e, None).await;
    }
    let installed = match manager.install(&version).await {
        Ok(()) => installed_report(package, &version, say).await,
        Err(e) => Err(e),
    };
    let report = match installed {
        Ok(r) => r,
        Err(why) => return back.go(running, why, None).await,
    };
    #[cfg(windows)]
    if let Err(why) = store_preflight(paths, &report, current) {
        return back.go(running, why, None).await;
    }
    if let Err(Outcome::Held(why)) = omp_gate(paths, &report.omp_minimum, false, say).await {
        return match back.reinstall(running).await {
            Ok(()) => Outcome::Held(say.installed_again(&why, current)),
            Err(e) => Outcome::NeedsAttention(say.install_again_failed(&why, current, &e)),
        };
    }
    #[cfg(windows)]
    if let Err(why) = package.refresh_extension().await {
        return back.go(running, why, None).await;
    }
    let Some(closed) = closed else {
        return Outcome::Done(say.switched_files(current, &version, answering));
    };
    back.start(&version, closed, crate::store::latest_schema())
        .await
}

/// The version report of the package's binary, which must be `version`.
async fn installed_report(
    package: &Package,
    version: &str,
    say: Say,
) -> Result<release::Report, String> {
    #[cfg(windows)]
    package.check_image()?;
    let report = release::candidate_report(&package.binary()).await?;
    #[cfg(windows)]
    if report.target != release::TARGET {
        return Err(format!(
            "the package reports the wrong target: {}",
            report.target
        ));
    }
    if report.version == version {
        Ok(report)
    } else {
        Err(say.wrong_package_version(&report.version, version))
    }
}

/// The way back to `current` after a failed package update.
struct Back<'a> {
    l: &'a Layout,
    package: &'a Package,
    manager: &'a Manager,
    paths: &'a Paths,
    current: &'a str,
    say: Say,
}

impl Back<'_> {
    async fn start(&self, version: &str, closed: Instant, reader: i64) -> Outcome {
        match start_and_wait(self.l, self.paths, version, self.say).await {
            Ok(()) => restarted(self.paths, self.current, version, closed, self.say).await,
            Err(why) => self.after_failed_start(version, &why, reader).await,
        }
    }

    /// The way back once `version` is installed but its hub did not come up (`why`): only after that
    /// hub and its service are known to have stopped, and the store still allows `current`. No other
    /// hub can start from before the store is judged until `current` is in place.
    async fn after_failed_start(&self, version: &str, why: &str, reader: i64) -> Outcome {
        let (say, current) = (self.say, self.current);
        let start = crate::sys::service::start_hint(self.l);
        let stays = |why: &str, stopped| {
            Outcome::NeedsAttention(say.stays_installed(why, version, stopped, start))
        };
        let held = match stop_failed_hub(self.l, self.paths, say).await {
            Ok(held) => held,
            Err(e) => return stays(&say.switch_back_refused(why, current, &e), false),
        };
        if let Err(outcome) =
            can_switch_back(Previous::Package(reader), self.paths, why, current, say).await
        {
            return match outcome {
                Outcome::NeedsAttention(refused) => stays(&refused, true),
                other => other,
            };
        }
        // On a files-only update the second invocation runs from the installed B
        // image itself. Free that mapping only when the manager must replace B.
        #[cfg(windows)]
        if version == release::VERSION
            && let Err(e) = self.package.release_image(self.manager)
        {
            return stays(&say.switch_back_refused(why, current, &e), true);
        }
        let why = say.did_not_come_up(version, why);
        match self.go(true, why, Some(held)).await {
            Outcome::NeedsAttention(failed) => {
                Outcome::NeedsAttention(say.then_start(&failed, start))
            }
            other => other,
        }
    }

    /// `current` installed again (unless it is still in place) and, when the hub ran, started
    /// again. The hub's lock, when `held`, goes just before that start, which needs it.
    async fn go(&self, running: bool, why: String, held: Option<HubLock>) -> Outcome {
        let (say, current) = (self.say, self.current);
        let in_place = installed_report(self.package, current, say).await.is_ok();
        let mut back = if in_place {
            Ok(())
        } else {
            self.reinstall(false).await
        };
        drop(held);
        if running && back.is_ok() {
            back = start_and_wait(self.l, self.paths, current, say).await;
        }
        match back {
            Ok(()) if in_place && running => Outcome::Held(say.runs_again(&why, current)),
            Ok(()) if in_place => Outcome::Held(say.nothing_changed(&why)),
            Ok(()) if running => Outcome::SwitchedBack(say.runs_again(&why, current)),
            Ok(()) => Outcome::SwitchedBack(say.installed_again(&why, current)),
            Err(e) => Outcome::NeedsAttention(say.did_not_come_back(
                &why,
                current,
                &e,
                &self.manager.install_hint(current),
            )),
        }
    }

    /// Installs `current` again through the package manager and, when `start`, starts its hub.
    async fn reinstall(&self, start: bool) -> Result<(), String> {
        self.manager.install(self.current).await?;
        installed_report(self.package, self.current, self.say).await?;
        #[cfg(windows)]
        self.package.refresh_extension().await?;
        if start {
            start_and_wait(self.l, self.paths, self.current, self.say).await?;
        }
        Ok(())
    }
}

/// `cataly uninstall` of an npm or Bun install, after the service went: the extension link goes;
/// the package manager removes the files it installed.
fn package_uninstall(package: &Package) -> Outcome {
    if let Err(e) = package.unlink_extension() {
        return Outcome::NeedsAttention(e);
    }
    let then = package.manager.as_ref().map_or_else(
        || {
            format!(
                "remove {} with the package manager that installed it",
                package.dir.display()
            )
        },
        |m| format!("run `{}` to remove the program", m.remove_hint()),
    );
    Outcome::Done(format!(
        "removed the extension link; config and state are kept; {then}"
    ))
}

/// Release metadata through the config's API base (a loopback fake in tests).
async fn fetch(paths: &Paths, tag: Option<&str>, say: Say) -> Result<release::Release, String> {
    let settings = loaded(paths).map_or_default(|c| c.update);
    match release::fetch_release(&settings.api()?, tag).await? {
        Some(r) if r.version.stable() || tag.is_some() => Ok(r),
        _ => Err(say.no_stable_release()),
    }
}

/// The caller owns staging through both download and installation, including partial transfers.
async fn download(dir: &Path, r: &release::Release) -> Result<(), String> {
    let v = r.version.to_string();
    for (name, cap) in [
        (release::SUMS.to_string(), release::SUMS_MAX),
        (release::SIGNATURE.to_string(), release::SIGNATURE_MAX),
        (release::binary_asset(&v), release::BINARY_MAX),
        (release::extension_asset(&v), release::EXTENSION_MAX),
    ] {
        let url = r.asset(&name)?;
        release::download(url, cap, &dir.join(&name)).await?;
    }
    Ok(())
}

/// `cataly rollback [--expect <version>] [--no-restart]` (IR req. 30).
async fn rollback(p: &Parsed, paths: &Paths, say: Say) -> Outcome {
    let l = match layout(p) {
        Ok(l) => l,
        Err(e) => return Outcome::Held(e),
    };
    let _lock = match take_lock(&l, say) {
        Ok(g) => g,
        Err(o) => return o,
    };
    #[cfg(windows)]
    if l.package.is_none()
        && let Err(e) = layout_ops::check_links(&l)
            .and_then(|()| layout_ops::settle_records(&l, None).map(drop))
    {
        return Outcome::Held(e);
    }
    if let Some(manager) = l.package.as_ref().and_then(|p| p.manager.as_ref()) {
        return Outcome::Held(
            say.package_keeps_no_previous(manager.name(), &manager.install_hint("<version>")),
        );
    }
    let (Some(current), Some(previous)) = (l.current_version(), layout_ops::role(&l, "previous"))
    else {
        return Outcome::Held(say.no_previous());
    };
    if let Some(expect) = p.value("--expect")
        && expect.trim_start_matches('v') != previous.version
    {
        return Outcome::Held(say.previous_is(&previous.version, expect));
    }
    #[cfg(unix)]
    if let Err(e) = crate::sys::service::created(&l) {
        return Outcome::Held(e);
    }
    if let Err(e) = layout_ops::verify_files(&l, &previous) {
        return Outcome::Held(say.nothing_changed(&e));
    }
    let binary = l.version_dir(&previous.version).join(layout_ops::BINARY);
    let report = match release::candidate_report(&binary).await {
        Ok(r) => r,
        Err(e) => return Outcome::Held(e),
    };
    if let Err(o) = omp_gate(paths, &report.omp_minimum, false, say).await {
        return o;
    }
    if let Err(why) = store_preflight(paths, &report, &current) {
        return Outcome::Held(why);
    }
    let config = match RollbackConfig::prepare(&l, &paths.config_file, &binary).await {
        Ok(config) => config,
        Err(e) => return Outcome::Held(say.nothing_changed(&format!("{}: {e}", previous.version))),
    };
    let answering = hub_version(paths).is_some();
    let running = answering && !p.flag("--no-restart");
    if running {
        #[cfg(windows)]
        if let Err(e) = layout_ops::preflight_extension(&l) {
            return Outcome::Held(e);
        }
        if let Err(e) = config.verify(&paths.config_file) {
            return Outcome::Held(e);
        }
        if let Err(why) = stop_hub(paths, say).await {
            return Outcome::Held(why);
        }
    }
    // A change can start while the candidate checks the config or while we wait for the
    // hub to stop. Recheck before switching files, including for --no-restart.
    if let Err(e) = config
        .verify(&paths.config_file)
        .and_then(|()| store_preflight(paths, &report, &current))
    {
        if running && start_and_wait(&l, paths, &current, say).await.is_err() {
            return Outcome::NeedsAttention(say.not_started_again(&e));
        }
        return Outcome::Held(e);
    }
    // Only now is the restart known not to be held: the version rolled back from is never
    // announced again (IR req. 37).
    if let Err(e) = crate::sys::fs::write_atomic(&l.silenced(), current.as_bytes()) {
        if running && start_and_wait(&l, paths, &current, say).await.is_err() {
            return Outcome::NeedsAttention(say.not_started_again(&e.to_string()));
        }
        return Outcome::Held(e.to_string());
    }
    if running {
        return restart_switch(&l, paths, &previous.version, &current, Instant::now(), say).await;
    }
    match layout_ops::switch(&l, &previous.version)
        .and_then(|()| layout_ops::settle_records(&l, Some(&current)).map(drop))
    {
        Ok(()) => Outcome::Done(say.rolled_back_files(&current, &previous.version, answering)),
        Err(e) => Outcome::NeedsAttention(say.see_status_install(&e)),
    }
}

/// `cataly uninstall` (IR req. 35).
async fn uninstall(p: &Parsed, paths: &Paths) -> Outcome {
    let l = match layout(p) {
        Ok(l) => l,
        Err(e) => return Outcome::Held(e),
    };
    #[cfg(windows)]
    if p.flag("--stop") && (l.package.is_some() || !l.installed()) {
        return Outcome::Held("--stop requires a native Windows installation".into());
    }
    let lock = match take_lock(&l, Say(Language::English)) {
        Ok(g) => g,
        Err(o) => return o,
    };
    #[cfg(windows)]
    if let Err(e) = program_separate(&l, paths) {
        return Outcome::Held(e);
    }
    if !p.flag("--stop") && (hub_version(paths).is_some() || (cfg!(windows) && !hub_gone(paths))) {
        return Outcome::Held("the hub is running; stop it first".into());
    }
    #[cfg(windows)]
    let no_start = if l.package.is_none() {
        match exclude_hub(&l, paths, p).await {
            Ok(guards) => Some(guards),
            Err(outcome) => return outcome,
        }
    } else {
        None
    };
    if (cfg!(unix) || l.package.is_some())
        && let Err(e) = crate::sys::service::disable(&l).await
    {
        return Outcome::Held(e);
    }
    if let Some(package) = &l.package {
        return package_uninstall(package);
    }
    #[cfg(unix)]
    let removed = {
        drop(lock);
        layout_ops::remove_all(&l)
    };
    #[cfg(windows)]
    let removed = {
        let purge = p.flag("--purge").then_some(paths);
        if purge.is_some()
            && let Err(e) = super::windows_onboarding::remove_owned_omp()
        {
            return Outcome::NeedsAttention(e);
        }
        let removed = layout_ops::remove_all(&l, purge, || drop(no_start));
        drop(lock);
        removed
    };
    match removed {
        #[cfg(windows)]
        Ok(()) => Outcome::Done(format!(
            "Windows program folder {} scheduled for removal after Cataly exits; {}",
            l.root.display(),
            if p.flag("--purge") {
                "default local data removed"
            } else {
                "config and state are kept"
            }
        )),
        #[cfg(unix)]
        Ok(()) => Outcome::Done(format!(
            "removed {}, the command link and the extension link; config and state are kept",
            l.root.display()
        )),
        Err(e) => Outcome::NeedsAttention(e),
    }
}

#[cfg(windows)]
fn check_uninstaller(layout: &Layout, purge: Option<&Paths>) -> Result<(), String> {
    let canonical = |path: &Path| path.canonicalize().map_err(|e| e.to_string());
    let installed = layout.binary_of(release::VERSION);
    if layout.current_version().as_deref() != Some(release::VERSION)
        || canonical(&layout_ops::running_exe()?)? != canonical(&installed)?
    {
        return Err("run uninstall --stop from the active native installation".into());
    }
    layout_ops::preflight_remove(layout, purge)
}

/// Keep a manual start out until removal publishes the tombstone. For a confirmed stop,
/// also exclude sign-in, service enable and failure recovery across the entire operation.
#[cfg(windows)]
async fn exclude_hub<'a>(
    layout: &'a Layout,
    paths: &Paths,
    request: &Parsed,
) -> Result<(HubLock, Option<crate::sys::service::StartupGuard<'a>>), Outcome> {
    let stop = request.flag("--stop");
    let startup = if stop {
        check_uninstaller(layout, request.flag("--purge").then_some(paths))
            .map_err(Outcome::Held)?;
        let guard = crate::sys::service::StartupGuard::for_removal(layout, paths);
        Some(guard.map_err(Outcome::Held)?)
    } else {
        None
    };
    let stopped = stop && stop_installed_hub(layout, paths).await?;
    if !stopped {
        crate::sys::fs::ensure_private_dir(&paths.state_dir)
            .map_err(|e| Outcome::Held(e.to_string()))?;
    }
    let failed = |why| {
        if stopped {
            Outcome::NeedsAttention(format!("the hub stopped; retry uninstall: {why}"))
        } else {
            Outcome::Held(why)
        }
    };
    let LockOutcome::Acquired(held) =
        lock::acquire_hub(&paths.lock_file()).map_err(|e| failed(e.to_string()))?
    else {
        return Err(failed("the hub is starting; stop it first".into()));
    };
    if let Some(guard) = &startup {
        guard.disable().map_err(failed)?;
    } else {
        crate::sys::service::disable(layout).await.map_err(failed)?;
    }
    Ok((held, startup))
}

/// Authorize and stop over the same pipe. Unlike an update, a busy refusal ends this
/// removal immediately; never reconnect and ask a replacement hub to stop.
#[cfg(windows)]
async fn stop_installed_hub(layout: &Layout, paths: &Paths) -> Result<bool, Outcome> {
    let refused = |e: ClientError| Outcome::Held(e.to_string());
    let mut client = match Client::connect(&paths.socket) {
        Ok(client) => client,
        Err(ClientError::NoHub) => return Ok(false),
        Err(e) => return Err(refused(e)),
    };
    let caller = client
        .call(method::WHOAMI, json!({}), HUB_ANSWER)
        .map_err(refused)?;
    if caller.get("role").and_then(serde_json::Value::as_str) != Some("owner") {
        return Err(Outcome::Held("only the owner may uninstall Cataly".into()));
    }
    let hub = read_status(&mut client).map_err(refused)?;
    let state = crate::sys::fs::canonical_private_directory(&paths.state_dir)
        .map_err(|e| Outcome::Held(e.to_string()))?;
    if Path::new(&hub.state_dir) != state
        || Path::new(&hub.config_file) != paths.config_file
        || Path::new(&hub.socket) != paths.socket
        || !lock::is_held(&paths.lock_file()).map_err(|e| Outcome::Held(e.to_string()))?
    {
        return Err(Outcome::Held(
            "the hub uses different settings or state".into(),
        ));
    }
    // An update with --no-restart can leave a previous release running.
    let record = layout
        .record(&hub.version)
        .filter(|record| record.target == release::TARGET)
        .ok_or_else(|| Outcome::Held("the running hub is not installed here".into()))?;
    layout_ops::verify_files(layout, &record).map_err(Outcome::Held)?;
    crate::sys::service::hub_identity(hub.pid, &layout.binary_of(&record.version))
        .map_err(Outcome::Held)?;
    let deadline = Instant::now() + STOP_WAIT;
    let answer = match request_stop(&mut client, method::HUB_STOP_FOR_UNINSTALL) {
        Err(ClientError::Remote(body)) if body.code == crate::proto::code::UNKNOWN_METHOD => {
            return Err(Outcome::Held(
                "stop the older hub before uninstalling Cataly".into(),
            ));
        }
        Err(ClientError::Remote(body)) => return Err(Outcome::Held(body.message)),
        // Even an unexpected reply cannot turn Setup's bounded stop into an indefinite wait.
        Ok(stop) if stop.voice_wind_down_s.is_some_and(|seconds| seconds > 90) => {
            return Err(Outcome::NeedsAttention(
                "the hub needs longer to stop; retry uninstall after it exits".into(),
            ));
        }
        answer => answer,
    };
    drop(client);
    let say = Say(Language::English);
    finish_stop(paths, answer, deadline, END_MARGIN, say)
        .await
        .map_err(|left| Outcome::NeedsAttention(say.still_running(&left)))?;
    Ok(true)
}

#[cfg(windows)]
fn program_separate(l: &Layout, paths: &Paths) -> Result<(), String> {
    // Resolve existing ancestors even for paths that do not exist yet. NTFS compares path
    // components case-insensitively by default.
    let resolve = |path: &Path| {
        let at = path.ancestors().find_map(|ancestor| {
            let real = std::fs::canonicalize(ancestor).ok()?;
            let rest = path.strip_prefix(ancestor).ok()?;
            Some(real.join(rest))
        });
        let path = at.as_deref().unwrap_or(path);
        path.to_string_lossy().to_lowercase()
    };
    let program = resolve(&l.root);
    for path in [
        &paths.config_file,
        &paths.state_dir,
        &paths.runtime_dir,
        &l.extension,
    ] {
        if Path::new(&resolve(path)).starts_with(&program) {
            return Err(format!(
                "{} cannot contain retained files at {}",
                l.root.display(),
                path.display()
            ));
        }
    }
    Ok(())
}

/// Setup and `service disable` both stop a registered hub before revoking startup.
pub(super) async fn disable_service(
    layout: &Layout,
    paths: &Paths,
) -> Result<Option<PathBuf>, String> {
    #[cfg(unix)]
    {
        let _ = paths;
        crate::sys::service::disable(layout).await
    }
    #[cfg(windows)]
    crate::sys::service::disable_after_stop(layout, async {
        if !hub_gone(paths) {
            stop_hub(paths, Say(Language::English)).await?;
        }
        Ok(())
    })
    .await
}

/// `cataly service enable|disable` (IR req. 40).
async fn service(enable: bool, paths: &Paths) -> Outcome {
    let l = match Layout::of_running() {
        Ok(l) => l,
        Err(e) => return Outcome::Held(e),
    };
    if !enable {
        return match disable_service(&l, paths).await {
            Ok(Some(path)) => {
                Outcome::Done(format!("service stopped and {} removed", path.display()))
            }
            Ok(None) => Outcome::Done("no service created by Cataly; nothing changed".into()),
            Err(e) => Outcome::Held(e),
        };
    }
    if !l.installed() {
        return Outcome::Held(
            "install Cataly first; the service runs the installed command".into(),
        );
    }
    #[cfg(unix)]
    if let Err(e) = crate::sys::service::check_enable(&l) {
        return Outcome::Held(e);
    }
    let config = match crate::config::load(&paths.config_file) {
        Ok(c) => c,
        Err(e) => {
            return Outcome::Held(format!(
                "{} is not a valid config ({}); fix it first",
                paths.config_file.display(),
                crate::config::describe(&e)
            ));
        }
    };
    // The service's PATH is not the shell's: a bare name would not be found there.
    let mut notes = Vec::new();
    if let Some(omp) = crate::omp::resolve(&config.omp.path)
        && !Path::new(&config.omp.path).is_absolute()
    {
        let value = omp.display().to_string();
        let rendered = crate::config::file::toml_string(&value);
        if let Err(e) = super::setup::write_one(paths, "omp", "path", &rendered) {
            return Outcome::Held(e);
        }
        notes.push(format!("[omp] path set to {value}"));
    }
    if !config.setup.service {
        match super::setup::write_one(paths, "setup", "service", "true") {
            Ok(()) => notes.push("[setup] service set to true".into()),
            Err(e) => return Outcome::Held(e),
        }
    }
    match enable_service(&l, paths, &config).await {
        Ok((file, more)) => {
            notes.extend(more);
            Outcome::Done(format!(
                "service written to {} and started\n  {}",
                file.display(),
                notes.join("\n  ")
            ))
        }
        Err(e) => Outcome::Held(e),
    }
}

/// `cataly service refresh`: rewrites the service Cataly created with this version's definition
/// and has the manager read it again, without starting it.
async fn refresh_service(paths: &Paths) -> Outcome {
    let l = match Layout::of_running() {
        Ok(l) => l,
        Err(e) => return Outcome::Held(e),
    };
    match has_service(&l) {
        Ok(true) => {}
        Ok(false) => return Outcome::Done("no service created by Cataly; nothing changed".into()),
        Err(e) => return Outcome::Held(e),
    }
    let config = match crate::config::load(&paths.config_file) {
        Ok(c) => c,
        Err(e) => {
            return Outcome::Held(format!(
                "{} is not a valid config ({})",
                paths.config_file.display(),
                crate::config::describe(&e)
            ));
        }
    };
    let (path_line, env_path, _) = match service_inputs(paths, &config, true) {
        Ok(inputs) => inputs,
        Err(e) => return Outcome::Held(e),
    };
    if let Err(e) = layout_ops::sync_runtime(&l) {
        return Outcome::Held(e);
    }
    #[cfg(unix)]
    let done = crate::sys::service::refresh(
        &l,
        &crate::sys::service::Unit {
            command: &l.hub_command(),
            path: &path_line,
            env_file: &env_path,
        },
    )
    .await;
    #[cfg(windows)]
    let done = match tokio::task::spawn_blocking(move || {
        crate::sys::service::refresh(
            &l,
            &crate::sys::service::Unit {
                command: &l.installed_command(),
                path: &path_line,
                env_file: &env_path,
                credentials: &config.sessions.credentials,
            },
        )
    })
    .await
    {
        Ok(done) => done,
        Err(e) => Err(format!("service refresh task: {e}")),
    };
    match done {
        Ok(Some(file)) => Outcome::Done(format!("service rewritten at {}", file.display())),
        Ok(None) => Outcome::Done("no service created by Cataly; nothing changed".into()),
        Err(e) => Outcome::Held(e),
    }
}

/// What the service definition carries for `config`: its PATH (the folders of the tools the hub
/// runs, as found now) and the provider-key file, made if absent.
fn service_inputs(
    paths: &Paths,
    config: &crate::config::Config,
    require_omp: bool,
) -> Result<(String, PathBuf, crate::sys::service::EnvFile), String> {
    if require_omp && crate::omp::resolve(&config.omp.path).is_none() {
        return Err(format!(
            "OMP ('{}') is not an executable file or on PATH; install it or set [omp] path",
            config.omp.path
        ));
    }
    let tools = [
        config.omp.path.as_str(),
        "bun",
        "gh",
        "git",
        &config.sessions.tern,
    ];
    let found: Vec<PathBuf> = tools
        .iter()
        .filter_map(|t| crate::omp::resolve(t))
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    let path_line = crate::sys::service::path_line(found.iter().map(PathBuf::as_path));
    let env_path = service_env_file(paths);
    let keys = crate::sys::service::env_file(&env_path, &config.sessions.credentials, |k| {
        std::env::var(k).ok()
    })?;
    Ok((path_line, env_path, keys))
}

/// The wizard already started the hub. Supervise that process without interrupting setup
/// or requiring OMP for users who only connected Discord so far.
#[cfg(windows)]
pub(super) fn register_onboarding_startup(
    paths: &Paths,
    config: &Config,
) -> Result<Layout, String> {
    let layout = Layout::of_running()?;
    let (path, env_file, _) = service_inputs(paths, config, false)?;
    crate::sys::service::register_onboarding(
        &layout,
        &crate::sys::service::Unit {
            command: &layout.installed_command(),
            path: &path,
            env_file: &env_file,
            credentials: &config.sessions.credentials,
        },
    )?;
    Ok(layout)
}

#[cfg(windows)]
pub(super) fn supervise_onboarding_hub(layout: &Layout) -> Result<(), String> {
    // The monitor must not keep the wizard's pipes open. Cross the handle boundary before
    // building the monitor's restricted environment.
    let helper = spawn_detached(&layout.hub_command(), crate::sys::service::ADOPT_ARG)?;
    if helper
        .hProcess
        .WaitForSingleObject(Some(10_000))
        .map_err(|e| e.to_string())?
        != winsafe::co::WAIT::OBJECT_0
        || helper
            .hProcess
            .GetExitCodeProcess()
            .map_err(|e| e.to_string())?
            != 0
    {
        return Err("Sign-in was registered but the setup hub could not be supervised.".into());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn adopt_onboarding_hub() -> Result<(), String> {
    let paths = Paths::from_env().map_err(|e| e.to_string())?;
    let running = hub_status(&paths).ok_or("the setup hub is no longer answering")?;
    crate::sys::service::adopt_registered(&Layout::of_running()?, running.pid)
}

/// Writes and starts the user service that runs the installed hub (the caller checked it is
/// installed) with `config`. Returns the service file and notes on its PATH and provider keys.
pub(super) async fn enable_service(
    l: &Layout,
    paths: &Paths,
    config: &crate::config::Config,
) -> Result<(PathBuf, Vec<String>), String> {
    let (path_line, env_path, keys) = service_inputs(paths, config, true)?;
    layout_ops::sync_runtime(l)?;
    let unit = crate::sys::service::Unit {
        #[cfg(unix)]
        command: &l.hub_command(),
        #[cfg(windows)]
        command: &l.installed_command(),
        path: &path_line,
        env_file: &env_path,
        #[cfg(windows)]
        credentials: &config.sessions.credentials,
    };
    #[cfg(unix)]
    let file = crate::sys::service::enable(l, &unit).await?;
    #[cfg(windows)]
    let file = {
        let file = crate::sys::service::enable(l, &unit, hub_status(paths).map(|hub| hub.pid))?;
        let version = if l.package.is_some() {
            release::VERSION.to_owned()
        } else {
            l.current_version().ok_or("there is no active release")?
        };
        let until = Instant::now() + START_WAIT;
        loop {
            if hub_version(paths).as_deref() == Some(version.as_str()) {
                break file;
            }
            if Instant::now() >= until {
                return Err(
                    "sign-in startup is registered, but the hub did not answer; see the hub log"
                        .into(),
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let mut notes = vec![format!("PATH={path_line}")];
    let verb = if keys.created {
        "written to"
    } else {
        "read from"
    };
    notes.push(format!("provider keys {verb} {}", env_path.display()));
    if !keys.missing.is_empty() {
        notes.push(format!(
            "{} not set there: add NAME=value lines, then restart the service",
            keys.missing.join(", ")
        ));
    }
    Ok((file, notes))
}

/// The owner-only environment file the service reads its provider keys from.
fn service_env_file(paths: &Paths) -> PathBuf {
    paths
        .config_file
        .parent()
        .unwrap_or(Path::new("/"))
        .join("secrets")
        .join("service.env")
}

/// `cataly check [--tag <tag>]` (IR req. 18, 32): changes nothing.
async fn check(p: &Parsed, paths: &Paths) -> Result<(), Failure> {
    let installed = Layout::of_running()
        .ok()
        .and_then(|l| l.current_version())
        .unwrap_or_else(|| release::VERSION.to_string());
    let r = fetch(paths, p.value("--tag"), Say(Language::English))
        .await
        .map_err(Failure::Refused)?;
    let mine = Version::parse(&installed)
        .ok_or(Failure::Refused("unreadable installed version".into()))?;
    let verdict = match r.version.cmp(&mine) {
        std::cmp::Ordering::Greater => "newer",
        std::cmp::Ordering::Equal => "same",
        std::cmp::Ordering::Less => "older",
    };
    if p.flag("--json") {
        out::json(
            &json!({ "installed": installed, "release": r.version.to_string(), "verdict": verdict }),
        );
    } else {
        out::line(&format!(
            "installed {installed}; release {}: {verdict}",
            r.version
        ));
        if verdict == "newer" {
            out::line("install it with `cataly update`");
        }
    }
    Ok(())
}

/// `cataly status --install` (IR req. 31): repairs records and the runtime only; reports the rest
/// with a command. An npm or Bun install has no program folder; its package is checked instead.
fn status(p: &Parsed, paths: &Paths) -> Result<(), Failure> {
    if p.value("--prefix").is_none()
        && let Some(package) = Package::of_running()
    {
        return package_status(p, paths, &package);
    }
    let l = layout(p).map_err(Failure::Refused)?;
    let locked = lock::acquire(&l.lock());
    let (repaired, problems) = match locked {
        Ok(LockOutcome::Acquired(_guard)) => layout_ops::inspect(&l),
        _ => {
            return Err(Failure::Status(
                exit::HELD,
                "held: another install operation is running".into(),
            ));
        }
    };
    let records = l.read_records();
    let current = records.iter().find(|r| r.role == "current");
    let previous = records.iter().find(|r| r.role == "previous");
    if p.flag("--json") {
        out::json(&json!({
            "root": l.root.display().to_string(),
            "runtime": l.hub_command().display().to_string(),
            "current": current,
            "previous": previous,
            "repaired": repaired,
            "problems": problems,
        }));
    } else {
        out::line(&format!("program folder {}", l.root.display()));
        for (name, r) in [("current", current), ("previous", previous)] {
            match r {
                Some(r) => out::line(&format!(
                    "{name:<9}{} (commit {}, from {}, installed {})",
                    r.version,
                    r.commit,
                    r.source,
                    crate::jobs::instant_text(r.installed_ms)
                )),
                None => out::line(&format!("{name:<9}none")),
            }
        }
        for r in &repaired {
            out::line(&format!("repaired: {r}"));
        }
        problem_lines(&problems);
    }
    problems_found(&problems)
}

/// `status --install` of an npm or Bun install: the bridge OMP loads and the running hub must
/// both be this version's. The package manager owns the files, so nothing is repaired here.
fn package_status(p: &Parsed, paths: &Paths, package: &Package) -> Result<(), Failure> {
    let own = release::VERSION;
    let mut problems = Vec::new();
    if let Err(what) = crate::omp::extension::check() {
        problems.push(layout_ops::Problem {
            path: package.dir.display().to_string(),
            what,
            repair: "start or restart the hub; it links its package's bridge when it starts".into(),
        });
    }
    if let Some(running) = hub_version(paths).filter(|running| running != own) {
        problems.push(layout_ops::Problem {
            path: paths.socket.display().to_string(),
            what: format!("the running hub is still {running}, and {own} is installed"),
            repair: "restart the hub, or run `cataly update` if the hub is older".into(),
        });
    }
    let manager = package.manager.as_ref().map(Manager::name);
    if p.flag("--json") {
        out::json(&json!({
            "root": package.dir.display().to_string(),
            "runtime": package.binary().display().to_string(),
            "manager": manager,
            "current": release::report(),
            "previous": null,
            "repaired": [],
            "problems": problems,
        }));
    } else {
        out::line(&format!("package folder {}", package.dir.display()));
        out::line(&format!(
            "current  {own} (commit {}, from {})",
            release::report().commit,
            manager.unwrap_or("an unknown package manager")
        ));
        problem_lines(&problems);
    }
    problems_found(&problems)
}

fn problem_lines(problems: &[layout_ops::Problem]) {
    for pr in problems {
        out::line(&format!(
            "problem: {}: {}; repair: {}",
            pr.path, pr.what, pr.repair
        ));
    }
}

fn problems_found(problems: &[layout_ops::Problem]) -> Result<(), Failure> {
    if problems.is_empty() {
        Ok(())
    } else {
        Err(Failure::Status(
            exit::NEEDS_ATTENTION,
            format!("{} problem(s) found", problems.len()),
        ))
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::io::BufRead as _;
    use std::os::unix::net::UnixListener;

    use super::*;
    use crate::sys::fs::tests::scratch;

    /// A layout under `dir`, its state folder made and its socket in `dir`.
    fn paths_in(dir: &Path) -> Paths {
        let dir = dir.to_path_buf();
        let paths = Paths::resolve(
            |key| match key {
                "HOME" => Some(dir.clone().into_os_string()),
                "CATALY_SOCKET" => Some(dir.join("hub.sock").into_os_string()),
                _ => None,
            },
            crate::sys::own_uid(),
        )
        .unwrap();
        crate::sys::fs::ensure_private_dir(&paths.state_dir).unwrap();
        paths
    }

    /// Binds the socket and takes the lock, as a hub does.
    fn fake_hub(paths: &Paths) -> (UnixListener, HubLock) {
        let listener = UnixListener::bind(&paths.socket).unwrap();
        match lock::acquire(&paths.lock_file()).unwrap() {
            LockOutcome::Acquired(held) => (listener, held),
            LockOutcome::Held { .. } => panic!("the lock is taken"),
        }
    }

    #[tokio::test]
    async fn a_restart_that_won_the_hub_lock_is_never_stopped_through_the_service() {
        let dir = scratch("restart-race");
        let paths = paths_in(&dir);
        let say = Say(Language::English);
        assert!(
            ask_stop(&paths, Duration::ZERO, Duration::ZERO, say)
                .await
                .is_ok()
        );
        let (_listener, _replacement) = fake_hub(&paths);
        let result = cancel_restart(&paths, say, async || {
            panic!("service stop would terminate the replacement hub")
        })
        .await;
        assert_eq!(result.unwrap_err(), say.another_hub());
    }

    /// Reads one request and closes its connection unanswered, as a hub that ended before its
    /// answer was written; returns the request.
    fn close_unanswered(listener: &UnixListener) -> String {
        let (stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        std::io::BufReader::new(&stream)
            .read_line(&mut request)
            .unwrap();
        request
    }

    /// 0.2.2's race: the hub accepted the stop and ended before its answer was written. Here the
    /// connection closes unanswered and the hub goes away 200 ms later: the stop counts.
    #[tokio::test]
    async fn a_stop_closed_unanswered_counts_once_the_hub_has_ended() {
        let dir = scratch("stop");
        let paths = paths_in(&dir);
        let (listener, held) = fake_hub(&paths);
        let socket = paths.socket.clone();
        let hub = std::thread::spawn(move || {
            let request = close_unanswered(&listener);
            std::thread::sleep(Duration::from_millis(200));
            std::fs::remove_file(&socket).unwrap();
            drop(held);
            request
        });
        stop_hub_within(
            &paths,
            Duration::from_secs(10),
            END_MARGIN,
            Say(Language::English),
        )
        .await
        .unwrap();
        assert!(hub.join().unwrap().contains(method::HUB_STOP));
    }

    /// A connection closed unanswered by a hub that stays is never taken for a stop.
    #[tokio::test]
    async fn a_stop_closed_unanswered_is_held_while_the_hub_stays() {
        let dir = scratch("stop");
        let paths = paths_in(&dir);
        let (listener, _held) = fake_hub(&paths);
        let hub = std::thread::spawn(move || close_unanswered(&listener));
        let started = Instant::now();
        let english = Say(Language::English);
        let held = stop_hub_within(&paths, Duration::from_millis(500), END_MARGIN, english)
            .await
            .unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(500));
        assert_eq!(
            held,
            "the hub did not stop: control socket: the hub closed the connection; nothing changed"
        );
        assert!(hub.join().unwrap().contains(method::HUB_STOP));
    }

    /// Accepts the stop as a hub does while a voice call runs: its answer names the call's
    /// wind-down bound. Returns the request.
    fn accept_with_voice(listener: &UnixListener, seconds: u64) -> String {
        use std::io::Write as _;
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        std::io::BufReader::new(&stream)
            .read_line(&mut request)
            .unwrap();
        let reply = json!({
            "v": crate::proto::VERSION,
            "id": 1,
            "ok": crate::proto::Stopping { voice_wind_down_s: Some(seconds) },
        });
        writeln!(stream, "{reply}").unwrap();
        request
    }

    /// A hub stopped during a voice call ends only once the call has wound down. The update waits
    /// for the bound the hub named, not its own shorter wait: an end 1.2 s after the stop, within
    /// a 1 s wind-down and its margin, completes the stop.
    #[tokio::test]
    async fn a_voice_wind_down_within_its_bound_completes_the_stop() {
        let dir = scratch("stop-voice");
        let paths = paths_in(&dir);
        let (listener, held) = fake_hub(&paths);
        let socket = paths.socket.clone();
        let hub = std::thread::spawn(move || {
            let request = accept_with_voice(&listener, 1);
            std::thread::sleep(Duration::from_millis(1200));
            std::fs::remove_file(&socket).unwrap();
            drop(held);
            request
        });
        let wait = Duration::from_millis(100);
        stop_hub_within(&paths, wait, Duration::from_secs(1), Say(Language::Korean))
            .await
            .unwrap();
        assert!(hub.join().unwrap().contains(method::HUB_STOP));
    }

    /// A wind-down beyond the hub's bound holds the update with nothing changed, saying why.
    #[tokio::test]
    async fn a_voice_wind_down_beyond_its_bound_holds_the_update() {
        let dir = scratch("stop-voice");
        let paths = paths_in(&dir);
        let (listener, _held) = fake_hub(&paths);
        let hub = std::thread::spawn(move || accept_with_voice(&listener, 1));
        let started = Instant::now();
        let margin = Duration::from_millis(300);
        let held = stop_hub_within(
            &paths,
            Duration::from_millis(100),
            margin,
            Say(Language::Korean),
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(1300));
        assert_eq!(
            held,
            "허브가 멈추기로 했지만 음성 통화 정리 시간(1초)이 지나도 끝나지 않았습니다. 아무것도 \
             바뀌지 않았습니다. 허브가 멈춘 뒤 다시 실행하세요."
        );
        assert!(hub.join().unwrap().contains(method::HUB_STOP));
        let english = Say(Language::English);
        assert_eq!(
            english.voice_did_not_end(90),
            "the hub accepted the stop but had not ended after its voice call's 90 s wind-down; \
             nothing changed. Run it again once the hub has stopped."
        );
        assert_eq!(
            Say(Language::Korean).voice_winding_down(90),
            "음성 통화를 정리하는 중이에요 (최대 90초)"
        );
        assert_eq!(
            english.voice_winding_down(90),
            "winding down the voice call (up to 90 s)"
        );
    }

    /// A candidate's report: version 0.2.5, reading up to `reader` (none: a report from before the
    /// capability).
    fn candidate(reader: Option<i64>) -> release::Report {
        release::Report {
            version: "0.2.5".into(),
            store_reader: reader,
            ..release::report()
        }
    }

    /// A store migrated as the hub migrates it, then its reader floor set to `floor` as a later
    /// non-additive schema would set it.
    fn store_at(paths: &Paths, floor: i64) {
        let (store, writer) =
            crate::store::Store::open(&paths.db_file(), &paths.backup_dir).unwrap();
        drop(store);
        writer.join().unwrap().unwrap();
        raise_floor(&paths.db_file(), floor);
    }

    fn raise_floor(db: &Path, floor: i64) {
        rusqlite::Connection::open(db)
            .unwrap()
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = 'min_reader'",
                [floor.to_string()],
            )
            .unwrap();
    }

    #[test]
    fn a_candidate_that_reads_the_store_passes() {
        let dir = scratch("preflight");
        let paths = paths_in(&dir);
        // No store yet: nothing to protect, and none is made.
        store_preflight(&paths, &candidate(None), "0.2.7").unwrap();
        assert!(!paths.db_file().exists());
        store_at(&paths, 1);
        let before = std::fs::read(paths.db_file()).unwrap();
        store_preflight(&paths, &candidate(None), "0.2.7").unwrap();
        store_preflight(&paths, &candidate(Some(9)), "0.2.7").unwrap();
        assert_eq!(
            std::fs::read(paths.db_file()).unwrap(),
            before,
            "the check changes nothing"
        );
        raise_floor(&paths.db_file(), 11);
        store_preflight(&paths, &candidate(Some(11)), "0.2.7").unwrap();
    }

    #[test]
    fn a_candidate_too_old_for_the_store_floor_is_refused() {
        let dir = scratch("preflight");
        let paths = paths_in(&dir);
        store_at(&paths, 99);
        let held = store_preflight(&paths, &candidate(Some(9)), "0.2.7").unwrap_err();
        assert!(
            held.contains("version 0.2.5 cannot read it")
                || held.contains("0.2.5 버전은 이 저장소를 읽을 수 없습니다"),
            "{held}"
        );
        let english = store_refusal(
            Language::English,
            &Refusal {
                candidate: "0.2.5",
                reader: Some(9),
                floor: 99,
                current: "0.2.7",
                store: &paths.db_file(),
                copy: None,
            },
        );
        assert_eq!(
            english,
            "the store was upgraded for conversation safety; version 0.2.5 cannot read it (0.2.5 \
             reads schema 9; this store needs 99). Nothing was stopped or switched. Stay on 0.2.7; \
             there is no store copy from before the upgrade to restore."
        );
    }

    #[test]
    fn a_known_capability_less_release_is_refused_above_its_released_schema() {
        let dir = scratch("preflight");
        let paths = paths_in(&dir);
        store_at(&paths, 9);
        store_preflight(&paths, &candidate(None), "0.2.7").unwrap();
        // The copy the hub made before a migration, readable by a capability-less release.
        crate::sys::fs::ensure_private_dir(&paths.backup_dir).unwrap();
        let copy = paths.backup_dir.join("cataly-v10.db");
        rusqlite::Connection::open(paths.db_file())
            .unwrap()
            .execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
            .unwrap();
        raise_floor(&paths.db_file(), 11);
        let held = store_preflight(&paths, &candidate(None), "0.2.7").unwrap_err();
        assert!(held.contains(&copy.display().to_string()), "{held}");
        let refusal = |language| {
            store_refusal(
                language,
                &Refusal {
                    candidate: "0.2.5",
                    reader: None,
                    floor: 11,
                    current: "0.2.7",
                    store: &paths.db_file(),
                    copy: Some(&copy),
                },
            )
        };
        let korean = refusal(Language::Korean);
        assert!(
            korean.starts_with(
                "대화 보존을 위해 저장소를 업그레이드했습니다. 0.2.5 버전은 이 저장소를 읽을 수 \
                 없습니다 (0.2.5 버전은 어떤 저장소를 읽을 수 있는지 알려주지 않습니다). 아무것도 \
                 멈추거나 바꾸지 않았습니다. 0.2.7 버전을 그대로 쓰거나,"
            ),
            "{korean}"
        );
        let english = refusal(Language::English);
        assert!(
            english.contains("0.2.5 does not say which store it reads")
                && english.contains(&format!("{}, in place of", copy.display())),
            "{english}"
        );
        // A copy the candidate cannot read either is never offered.
        raise_floor(&copy, 50);
        raise_floor(&paths.db_file(), 40);
        let held = store_preflight(&paths, &candidate(None), "0.2.7").unwrap_err();
        assert!(!held.contains("cataly-v10.db"), "{held}");
    }

    #[tokio::test]
    async fn first_install_protects_retained_state_without_blocking_an_empty_home() {
        use std::os::unix::fs::PermissionsExt as _;

        let mut report = candidate(None);
        report.omp_minimum.clear();
        for (retained, switch) in [(true, false), (true, true), (false, false)] {
            let dir = scratch("first-install-floor");
            let paths = paths_in(&dir);
            if retained {
                store_at(&paths, 11);
            }
            let layout = Layout {
                root: dir.join("program"),
                command: dir.join("bin/cataly"),
                extension: dir.join("extensions/cataly.ts"),
                package: None,
            };
            layout_ops::prepare_root(&layout).unwrap();
            let staging = layout_ops::fresh_staging(&layout, "test").unwrap();
            // A second execution would give a different, compatible report.
            let text = serde_json::to_string(&candidate(Some(11))).unwrap();
            let binary = format!("#!/bin/sh\nprintf '%s\\n' '{text}'\n");
            std::fs::write(staging.join("cataly"), &binary).unwrap();
            std::fs::set_permissions(
                staging.join("cataly"),
                std::fs::Permissions::from_mode(0o500),
            )
            .unwrap();
            std::fs::write(staging.join("cataly.ts"), "bridge").unwrap();
            let staged = Staged {
                dir: staging,
                report: report.clone(),
                record: layout_ops::Record {
                    version: report.version.clone(),
                    commit: report.commit.clone(),
                    target: report.target.clone(),
                    binary_sha256: release::sha256(binary.as_bytes()),
                    extension_sha256: release::sha256(b"bridge"),
                    source: "test".into(),
                    installed_ms: 0,
                    role: "kept".into(),
                },
            };
            let before = std::fs::read(paths.db_file()).ok();
            let say = Say(Language::English);
            let outcome = if switch {
                switch_to(&layout, &paths, staged, "0.2.4", false, say).await
            } else {
                first_install(&layout, &paths, staged, say).await
            };
            if retained {
                let Outcome::Held(reason) = outcome else {
                    panic!("incompatible candidate installed over retained state");
                };
                assert!(
                    reason.contains("cannot read") || reason.contains("읽을 수"),
                    "{reason}"
                );
                assert!(!layout.version_dir(&report.version).exists());
                assert_eq!(layout.current_version(), None);
            } else {
                let Outcome::Done(_) = outcome else {
                    panic!("an empty home has no store compatibility constraint");
                };
                assert_eq!(layout.current_version(), Some(report.version.clone()));
            }
            assert_eq!(std::fs::read(paths.db_file()).ok(), before);
        }
    }

    #[test]
    fn released_reader_versions_are_known_but_unknown_versions_fail_closed() {
        let dir = scratch("released-readers");
        let paths = paths_in(&dir);
        store_at(&paths, 10);
        let mut old = candidate(None);
        old.version = "0.2.6".into();
        store_preflight(&paths, &old, "0.2.7").unwrap();
        old.version = "0.2.5".into();
        assert!(store_preflight(&paths, &old, "0.2.7").is_err());
        raise_floor(&paths.db_file(), 1);
        old.version = "0.1.99".into();
        assert!(store_preflight(&paths, &old, "0.2.7").is_err());
    }

    #[tokio::test]
    async fn failed_start_never_switches_back_across_a_migrated_store_floor() {
        let dir = scratch("switch-back-floor");
        let paths = paths_in(&dir);
        // The new updater can read the migrated store; the retained hub cannot.
        let floor = crate::store::latest_schema();
        store_at(&paths, floor);
        let layout = Layout {
            root: dir.join("program"),
            command: dir.join("bin/cataly"),
            extension: dir.join("extensions/cataly.ts"),
            package: None,
        };
        layout_ops::prepare_root(&layout).unwrap();
        // A missing interpreter fails the start immediately. The retained binary
        // reports its real reader, which is lower than this store's floor.
        let old = release::Report {
            version: "old".into(),
            store_reader: Some(floor - 1),
            ..release::report()
        };
        let old = format!(
            "#!/bin/sh\necho '{}'\n",
            serde_json::to_string(&old).unwrap()
        );
        for (version, binary) in [
            ("new", "#!/nonexistent/cataly-interpreter\n"),
            ("old", old.as_str()),
        ] {
            let folder = layout.version_dir(version);
            std::fs::create_dir_all(&folder).unwrap();
            let executable = folder.join(layout_ops::BINARY);
            std::fs::write(&executable, binary).unwrap();
            std::fs::set_permissions(
                executable,
                std::os::unix::fs::PermissionsExt::from_mode(0o500),
            )
            .unwrap();
            std::fs::write(folder.join(layout_ops::EXTENSION), []).unwrap();
            layout
                .write_record(&layout_ops::Record {
                    version: version.into(),
                    commit: "c".into(),
                    target: release::TARGET.into(),
                    binary_sha256: release::sha256(binary.as_bytes()),
                    extension_sha256: release::sha256(&[]),
                    source: "test".into(),
                    installed_ms: 0,
                    role: "kept".into(),
                })
                .unwrap();
        }
        let english = Say(Language::English);
        for required in [floor, floor + 1] {
            raise_floor(&paths.db_file(), required);
            let outcome =
                restart_switch(&layout, &paths, "new", "old", Instant::now(), english).await;
            let Outcome::NeedsAttention(reason) = outcome else {
                panic!("an incompatible automatic rollback must need owner attention");
            };
            assert_eq!(layout.current_version().as_deref(), Some("new"), "{reason}");
            assert!(
                reason.contains("store") && reason.contains("old"),
                "{reason}"
            );
        }
    }

    #[tokio::test]
    async fn a_files_only_update_cannot_assume_the_old_package_reads_the_new_schema() {
        let dir = scratch("pkg-old-reader");
        let paths = paths_in(&dir);
        store_at(&paths, 10);
        let floor = store_preflight(&paths, &candidate(Some(11)), "0.2.6")
            .unwrap()
            .unwrap();
        raise_floor(&paths.db_file(), 11);
        let result = can_switch_back(
            Previous::Package(floor),
            &paths,
            "no answer",
            "0.2.6",
            Say(Language::English),
        )
        .await;
        assert!(matches!(result, Err(Outcome::NeedsAttention(why)) if why.contains("0.2.6")));
    }

    #[tokio::test]
    async fn package_switch_back_gate_checks_store_floor_and_unreadable_db() {
        #[derive(Clone, Copy)]
        enum StoreState {
            Absent,
            Compatible,
            ModelRecovery,
            Exceeded,
            Corrupt,
        }

        let cases = [
            (StoreState::Absent, true),
            (StoreState::Compatible, true),
            (StoreState::ModelRecovery, true),
            (StoreState::Exceeded, false),
            (StoreState::Corrupt, false),
        ];
        let mut reversed = cases;
        reversed.reverse();
        for list in [&cases[..], &reversed[..]] {
            for &(state, allowed) in list {
                let dir = scratch("pkg-switch-back");
                let paths = paths_in(&dir);
                match state {
                    StoreState::Absent => {}
                    StoreState::Compatible => store_at(&paths, crate::store::latest_schema()),
                    StoreState::ModelRecovery => store_at(&paths, MODEL_RECOVERY_READER),
                    StoreState::Exceeded => store_at(&paths, crate::store::latest_schema() + 1),
                    StoreState::Corrupt => {
                        std::fs::write(paths.db_file(), b"not-sqlite").unwrap();
                    }
                }
                let got = can_switch_back(
                    Previous::Package(crate::store::latest_schema()),
                    &paths,
                    "no answer",
                    release::VERSION,
                    Say(Language::English),
                )
                .await;
                if allowed {
                    assert!(got.is_ok());
                } else {
                    let Err(Outcome::NeedsAttention(reason)) = got else {
                        panic!("expected NeedsAttention for unrecoverable package switch-back");
                    };
                    assert!(reason.contains(release::VERSION), "{reason}");
                }
            }
        }
    }

    /// The main outcomes of `cataly update` and `cataly rollback`, in both of the owner's
    /// languages: switched, already current, busy then held, switched back, and each outcome's
    /// prefix. The store refusal is pinned above.
    #[test]
    fn update_texts_follow_the_owner_language() {
        let (ko, en) = (Say(Language::Korean), Say(Language::English));
        assert_eq!(
            ko.switched("0.2.7", "0.2.8", 441),
            "cataly 0.2.7 -> 0.2.8 전환을 마쳤습니다. 새 허브가 이전 허브가 닫힌 뒤 441ms 만에 \
             응답했습니다."
        );
        assert_eq!(
            en.switched("0.2.7", "0.2.8", 441),
            "cataly 0.2.7 -> 0.2.8; the new hub answered 441 ms after the old one closed"
        );
        assert_eq!(
            ko.up_to_date("0.2.8", "v0.2.8"),
            "cataly 0.2.8 버전이 최신입니다 (최신 릴리스 v0.2.8)."
        );
        assert_eq!(
            en.up_to_date("0.2.8", "v0.2.8"),
            "cataly 0.2.8 is up to date (v0.2.8 is the release)"
        );
        assert_eq!(
            ko.already_installed("0.2.8"),
            "cataly 0.2.8 버전이 이미 설치되어 있습니다. 아무것도 바뀌지 않았습니다."
        );
        assert_eq!(
            en.already_installed("0.2.8"),
            "cataly 0.2.8 is already installed; nothing changed"
        );
        let busy = "Cataly가 작업 중";
        assert_eq!(
            ko.busy_waiting(busy),
            "작업 중인 세션을 기다리는 중입니다 (Cataly가 작업 중). 최대 60초 기다립니다."
        );
        assert!(ko.busy_held(busy).ends_with("아무것도 바뀌지 않았습니다."));
        assert_eq!(
            en.busy_waiting("Cataly is working"),
            "waiting for a busy session (Cataly is working), up to 60 s"
        );
        assert!(
            en.busy_held("Cataly is working")
                .starts_with("the update is waiting for a busy session (Cataly is working)")
        );
        assert_eq!(
            ko.came_back("0.2.8", "no answer", "0.2.7"),
            "0.2.8 버전이 올라오지 않아 (no answer) 0.2.7 버전으로 되돌렸습니다. 0.2.7 버전이 \
             다시 실행 중입니다."
        );
        assert_eq!(
            en.came_back("0.2.8", "no answer", "0.2.7"),
            "0.2.8 did not come up (no answer); 0.2.7 runs again"
        );
        for (say, held, back, attention) in [
            (ko, "보류: x", "되돌림: x", "확인 필요: x"),
            (en, "held: x", "switched back: x", "needs attention: x"),
        ] {
            let said = |o: Outcome| match o.result(say) {
                Err(Failure::Status(_, m)) => m,
                _ => panic!("a failure status expected"),
            };
            assert_eq!(said(Outcome::Held("x".into())), held);
            assert_eq!(said(Outcome::SwitchedBack("x".into())), back);
            assert_eq!(said(Outcome::NeedsAttention("x".into())), attention);
        }
    }

    /// `--help` of `update` and `rollback` in both languages; other commands keep the table's
    /// English in both.
    #[test]
    fn update_and_rollback_help_follows_the_owner_language() {
        let spec = |path: &[&str]| {
            super::super::args::COMMANDS
                .iter()
                .find(|c| c.path == path)
                .unwrap()
        };
        let help = |path: &[&str], language| super::super::help(Some(spec(path)), language);
        assert!(
            help(&["update"], Language::Korean).starts_with(
                "cataly update [--from <value>] [--tag <value>] [--prefix <value>] \
                 [--no-restart]\n  최신 안정 릴리스"
            ),
            "{}",
            help(&["update"], Language::Korean)
        );
        assert!(
            help(&["rollback"], Language::Korean)
                .contains("\n  이전 버전으로 되돌리고(--expect <버전>으로 어느 버전인지 확인)")
        );
        for path in [&["update"][..], &["rollback"]] {
            assert_eq!(
                help(path, Language::English),
                super::super::args::usage(Some(spec(path)))
            );
        }
        assert!(help(&["update"], Language::English).contains("\n  install the latest stable"));
        assert_eq!(
            help(&["check"], Language::Korean),
            super::super::args::usage(Some(spec(&["check"])))
        );
    }
}
