//! `update.install` (owner decision 12 as amended, DESIGN 11.3, plan §7): the lead starts
//! `cataly update` when the owner asked for it; nothing else installs, except a newer stable
//! release the daily check found with `[update] auto` on ([`auto`]). The op names the
//! owner's message ([`owner::word`]); a second update while one is under way is refused. The
//! update starts once the lead's reply to that message is posted and the lead is idle, then runs
//! as a process of its own outside the hub, because it stops the hub, switches the binary and
//! starts the hub again, waiting for busy lanes as `cataly update` always does. Its output goes to
//! `<logs>/update.log` after a line naming the owner's message. An update that ends while this hub
//! still runs (held by a busy lane, already the newest, a failure) is told to the owner; one that
//! goes through is announced by the new hub.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::Hub;
use super::owner::{self, CHILD_ENV};
use crate::config::Language;
use crate::jobs::update::report_auto;
use crate::sys::command::{self, CommandError, Exit, Finished, KILL_GRACE, Output, PASS_ENV, Spec};
use crate::sys::install::Layout;
use crate::sys::install::attempt::{self, Request};
use crate::sys::package::{MANAGER_ENV, Package, check_env_value, mask_output};
use crate::sys::release::RELEASE_KEY_ENV;
use crate::sys::{lock, now_ms};

/// The longest an update is waited for: a download, up to a minute for busy sessions, the switch
/// and the start of the new hub fit well within it.
const UPDATE_WAIT: Duration = Duration::from_mins(30);
/// How much of the log's end is read for its last line.
const LOG_TAIL: u64 = 4096;
/// How much of what `systemd-run` says is kept.
const RUN_OUTPUT: u64 = 16 * 1024;
/// The first systemd whose `systemd-run --setenv=NAME` takes NAME's value from its own
/// environment (NEWS 250, `src/run/run.c`); 249 and older pass the bare `NAME` on as is.
const SETENV_NAME_SINCE: u32 = 250;
/// The detached Windows CLI needs the same roots to recognize a custom global install. They
/// are not settings for other children, nor overrides to pass to a different package manager.
const PACKAGE_ROOTS: &[&str] = if cfg!(windows) {
    &["NPM_CONFIG_PREFIX", "BUN_INSTALL"]
} else {
    &[]
};
/// The file in the user's runtime folder an older systemd's update unit reads the package
/// manager's settings from ([`env_file_path`]).
const ENV_FILE: &str = "cataly-update.env";
/// What every update unit's name starts with; the request's time in milliseconds follows.
const UNIT_PREFIX: &str = "cataly-update-";
/// How the first line of an environment file of this hub's ends, after `# ` and the unit's name
/// ([`env_header`]); systemd skips it as a comment.
const ENV_HEADER_TAIL: &str = ".service environment, written by the Cataly hub\n";
/// How much of a file's start is read for [`env_header`]'s line: the longest one fits.
const ENV_HEADER_MAX: u64 = 128;
/// How often the update is looked for as started ([`unit_runs`]).
const START_PROBE: Duration = Duration::from_millis(100);
/// The longest a `systemctl` answer is waited for.
const CTL_WAIT: Duration = Duration::from_secs(10);

struct Plan {
    log: PathBuf,
    service: bool,
    package: bool,
    env: Vec<(&'static str, OsString)>,
    /// The user's runtime folder ([`runtime_dir`]).
    runtime: PathBuf,
    /// The install lock the started update holds.
    lock: Option<PathBuf>,
}

/// What an update under the service runs: `systemd-run` and `systemctl` outside tests, the user's
/// runtime folder, which takes an older systemd's environment file, and the install lock and
/// process folder (`/proc`) that show the update's own unit started ([`unit_runs`]).
struct Units<'a> {
    run: &'a str,
    ctl: &'a str,
    runtime: &'a Path,
    lock: Option<&'a Path>,
    proc: &'a Path,
}

impl<'a> Units<'a> {
    fn system(runtime: &'a Path, lock: Option<&'a Path>) -> Self {
        Self {
            run: "systemd-run",
            ctl: "systemctl",
            runtime,
            lock,
            proc: Path::new("/proc"),
        }
    }

    fn started(&self, unit: &str) -> bool {
        self.lock
            .is_some_and(|lock| unit_runs(lock, unit, self.proc))
    }
}

/// How the update's unit gets the package manager's settings.
enum Pass {
    /// Each value on the command line, as before: no package settings to keep out of it.
    Values,
    /// `--setenv=NAME`, read from `systemd-run`'s own environment ([`SETENV_NAME_SINCE`] on).
    Names,
    /// An owner-only `EnvironmentFile=` for an older or unknown systemd.
    File(PathBuf),
}

/// Accepts the update on the owner's word and starts it once the reply is posted.
pub(crate) async fn install(hub: &Arc<Hub>, input: &Value) -> Result<String, String> {
    let word = owner::word(&hub.store, input).await?;
    let plan = claim(hub, format!("an update (asked in {})", word.tag()), false)?;
    owner::record(hub, "update.install", &word, "accepted", false).await;
    let said = format!(
        "update accepted on the owner's message {}. End this turn now: once your reply is posted \
         and you are idle, `cataly update` runs on its own (log: {}). It waits up to a minute for \
         busy lanes, stops the hub, installs the newest release and starts the hub again, which \
         announces the new version; if it does not go through, the owner is told why.",
        word.tag(),
        plan.log.display()
    );
    let hub = Arc::clone(hub);
    crate::sys::spawn_detached(async move {
        let ended = if owner::after_reply(&hub, &word).await {
            let head = format!(
                "update started on the owner's message {}: {}\n",
                word.tag(),
                word.text
            );
            run(&head, plan, Request::Owner(word.tag()), None).await
        } else {
            Some(Ended::NoReply)
        };
        hub.ending.clear();
        if let Some(ended) = ended {
            let ended = ended.words(hub.config().hub.language);
            owner::record(&hub, "update.install", &word, &ended, true).await;
        }
    });
    Ok(said)
}

/// `[update] auto` (the release task): starts the same `cataly update` for `latest` on no owner
/// message, at once, since no reply is owed. An update that ends while this hub still runs (held
/// by a busy lane, a failure) is told to the owner through the configured update route.
pub(crate) fn auto(hub: &Arc<Hub>, latest: &str) -> Result<(), String> {
    #[cfg(feature = "voice")]
    if hub.voice.wind_down().is_some() {
        return Err("busy: a voice call is under way".into());
    }
    let plan = claim(hub, format!("an automatic update to {latest}"), true)?;
    // Pin the checked release. A second "latest" lookup could select a rolled-back version.
    let tag = format!("v{latest}");
    let head = format!("update started by [update] auto for {latest}: cataly update --tag {tag}\n");
    let (hub, latest) = (Arc::clone(hub), latest.to_string());
    crate::sys::spawn_detached(async move {
        let ended = run(&head, plan, Request::Auto(latest.clone()), Some(&tag)).await;
        hub.ending.clear();
        if let Some(ended) = ended {
            let result = ended.words(hub.config().hub.language);
            report_auto(&hub.jobs, &latest, &result).await;
        }
    });
    Ok(())
}

/// Refuses a second update or hub-ending op, validates the forwarded environment before claiming
/// the hub's ending, and gives the update's log, how it runs and its environment.
fn claim(hub: &Hub, what: String, automatic: bool) -> Result<Plan, String> {
    crate::sys::release::HOST_TARGET?;
    let layout = Layout::of_running().ok();
    // A Cataly user service stops the hub's own processes with it: the update gets a unit of its
    // own there. The marker, not the environment, says the hub is that service.
    let service =
        cfg!(target_os = "linux") && layout.as_ref().is_some_and(|l| l.service_marker().exists());
    let package = layout
        .as_ref()
        .map_or_else(|| Package::of_running().is_some(), |l| l.package.is_some());
    let env = update_env(package, service, |k| std::env::var_os(k))?;
    hub.ending.take(what, automatic)?;
    // Probed only once claimed: the probe's shared lock, held for an instant, would refuse the
    // install lock to an update this hub is starting.
    let lock = layout.as_ref().map(Layout::lock);
    if lock
        .as_deref()
        .is_some_and(|l| lock::is_held(l).unwrap_or(false))
    {
        hub.ending.clear();
        return Err("an update or install is already running; it runs once".into());
    }
    Ok(Plan {
        log: hub.paths.logs_dir.join("update.log"),
        service,
        package,
        env,
        runtime: runtime_dir(|k| std::env::var_os(k)),
        lock,
    })
}

/// How an update ended while this hub still ran; the owner is told it in his language. The
/// details are the system's own words.
enum Ended {
    NotStarted(String),
    /// An older systemd's environment file has no private runtime folder to go to.
    NoPrivateRuntime,
    /// The reply to the owner's message was not posted in time.
    NoReply,
    /// It ended with this status and the hub kept running; the log's last line.
    KeptRunning(i32, String),
    /// It failed with this status; the first line of its errors.
    Failed(i32, String),
    /// It ended without a status, by this (`None`: a signal); the log's last line.
    Stopped(Option<String>, String),
    /// Its end was not seen, for this reason.
    Unseen(String),
    /// No end within [`UPDATE_WAIT`]; the log.
    NoEnd(String),
}

impl Ended {
    fn words(&self, language: Language) -> String {
        let minutes = UPDATE_WAIT.as_secs() / 60;
        match language {
            Language::Korean => match self {
                Self::NotStarted(e) => format!("시작하지 않았습니다: {e}"),
                Self::NoPrivateRuntime => format!(
                    "시작하지 않았습니다: 구판 systemd({SETENV_NAME_SINCE} 미만이거나 버전을 알 수 없음)에 \
                     패키지 관리자 설정을 넘기려면 비공개 런타임 폴더가 필요합니다. XDG_RUNTIME_DIR(없으면 \
                     /run/user/<uid>)을 본인 소유의 0700 폴더로 두고, 그 경로에 패키지 관리자 설정값이나 \
                     특수문자가 없게 해 주세요"
                ),
                Self::NoReply => format!("시작하지 않았습니다: {}", owner::no_reply(language)),
                Self::KeptRunning(code, last) => {
                    format!("업데이트가 끝났지만(상태 {code}) 허브는 그대로 실행 중입니다: {last}")
                }
                Self::Failed(code, line) => format!("업데이트가 실패했습니다(상태 {code}): {line}"),
                Self::Stopped(None, last) => format!("업데이트가 신호로 끝났습니다: {last}"),
                Self::Stopped(Some(how), last) => {
                    format!("업데이트가 {how}(으)로 끝났습니다: {last}")
                }
                Self::Unseen(e) => format!("업데이트가 끝났는지 보지 못했습니다: {e}"),
                Self::NoEnd(log) => format!(
                    "{minutes}분 안에 끝나지 않았습니다. 아직 실행 중일 수 있습니다(기록: {log})"
                ),
            },
            Language::English => match self {
                Self::NotStarted(e) => format!("not started: {e}"),
                Self::NoPrivateRuntime => format!(
                    "not started: a systemd before {SETENV_NAME_SINCE}, or of unknown version, \
                     needs a private runtime folder to get the package manager's settings: make \
                     XDG_RUNTIME_DIR (else /run/user/<uid>) a folder of your own with mode 0700, \
                     its path free of those settings' values and of special characters"
                ),
                Self::NoReply => format!("not started: {}", owner::no_reply(language)),
                Self::KeptRunning(code, last) => {
                    format!("the update ended (status {code}) and the hub kept running: {last}")
                }
                Self::Failed(code, line) => format!("the update failed (status {code}): {line}"),
                Self::Stopped(None, last) => format!("the update ended by a signal: {last}"),
                Self::Stopped(Some(how), last) => format!("the update ended by {how}: {last}"),
                Self::Unseen(e) => format!("the update's end was not seen: {e}"),
                Self::NoEnd(log) => {
                    format!("no end seen within {minutes} minutes; it may still run (log: {log})")
                }
            },
        }
    }
}

/// A live hub reports launch failures and ordinary exits. Only the release task reports
/// failed switches, even if the hub happened to stay up.
async fn run(head: &str, mut plan: Plan, request: Request, tag: Option<&str>) -> Option<Ended> {
    let exe = match crate::sys::install::restart_exe() {
        Ok(exe) => exe,
        Err(e) => return Some(Ended::NotStarted(e)),
    };
    if let Err(e) = crate::sys::fs::start_private_log(&plan.log, head.as_bytes()) {
        return Some(Ended::NotStarted(e.to_string()));
    }
    let id = match attempt::start(&plan.log, request) {
        Ok(id) => id,
        Err(e) => return Some(Ended::NotStarted(e)),
    };
    let receipt = attempt::directory(&plan.log).join(format!("{id}.json"));
    plan.env.push((attempt::ENV, id.into()));
    let ended = if plan.service {
        let units = Units::system(&plan.runtime, plan.lock.as_deref());
        systemd(&exe, &plan.log, &plan.env, plan.package, tag, &units).await
    } else {
        plain(&exe, &plan.log, &plan.env, plan.package, tag).await
    };
    match attempt::read(&receipt) {
        Ok(Some(a))
            if a.result
                .as_ref()
                .and_then(attempt::Completion::failure)
                .is_some() =>
        {
            return None;
        }
        // The release task may already have committed and removed the receipt.
        Ok(None) => {
            if let Ok(code) | Err(Ended::Failed(code, _)) = ended
                && let Ok(status) = u8::try_from(code)
                && attempt::Completion::from_status(status, "")
                    .failure()
                    .is_some()
            {
                return None;
            }
        }
        Ok(Some(_)) if !matches!(ended, Err(Ended::Unseen(_) | Ended::NoEnd(_))) => {
            let _ = std::fs::remove_file(receipt);
        }
        _ => {}
    }
    Some(match ended {
        Ok(code) => Ended::KeptRunning(code, last_line(&plan.log, &plan.env, plan.package)),
        Err(e) => e,
    })
}

fn package_setting(name: &str) -> bool {
    MANAGER_ENV.contains(&name) || PACKAGE_ROOTS.contains(&name)
}

/// The environment the update runs with, read through `var`: the hub's pass-through lists, the
/// release key a build without one compiled in verifies the download with
/// ([`crate::sys::release::release_key`]), and, for a package install only, [`MANAGER_ENV`]
/// and [`PACKAGE_ROOTS`].
/// Only the update gets those extra variables; other children do not.
fn update_env(
    package: bool,
    service: bool,
    var: impl Fn(&str) -> Option<OsString>,
) -> Result<Vec<(&'static str, OsString)>, String> {
    let extra: &[&str] = if package { &MANAGER_ENV } else { &[] };
    let mut names: Vec<&'static str> = Vec::new();
    for &name in PASS_ENV
        .iter()
        .chain(&CHILD_ENV)
        .chain(&[RELEASE_KEY_ENV])
        .chain(extra)
    {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if package {
        names.extend_from_slice(PACKAGE_ROOTS);
    }
    let mut env = Vec::new();
    for name in names {
        let Some(value) = var(name) else {
            continue;
        };
        check_env_value(name, &value, service || (package && package_setting(name)))?;
        env.push((name, value));
    }
    Ok(env)
}

/// The update unit requested at `at_ms`.
fn unit_name(at_ms: i64) -> String {
    format!("{UNIT_PREFIX}{at_ms}")
}

fn update_args(tag: Option<&str>) -> impl Iterator<Item = &str> {
    std::iter::once("update").chain(tag.into_iter().flat_map(|tag| ["--tag", tag]))
}

/// `systemd-run` for a unit of its own that appends to the log; `--wait` ends with its status.
/// Package-manager variables go as `pass` says, so their values stay out of the command line.
fn systemd_argv(
    exe: &Path,
    log: &Path,
    at_ms: i64,
    env: &[(&str, OsString)],
    pass: &Pass,
    tag: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut argv: Vec<String> = ["systemd-run", "--user", "--wait", "--collect", "--quiet"]
        .map(String::from)
        .into();
    argv.push(format!("--unit={}", unit_name(at_ms)));
    argv.push(format!(
        "--property=StandardOutput=append:{}",
        log.display()
    ));
    argv.push("--property=StandardError=inherit".into());
    if let Pass::File(file) = pass {
        argv.push(format!("--property=EnvironmentFile={}", file.display()));
    }
    for (name, value) in env {
        check_env_value(name, value, true)?;
        match pass {
            Pass::Names if MANAGER_ENV.contains(name) => argv.push(format!("--setenv={name}")),
            Pass::File(_) if MANAGER_ENV.contains(name) => {}
            _ => argv.push(format!("--setenv={name}={}", value.to_string_lossy())),
        }
    }
    argv.push(exe.display().to_string());
    argv.extend(update_args(tag).map(String::from));
    Ok(argv)
}

/// The environment `systemd-run` itself needs: `CHILD_ENV` to reach the user manager, plus
/// [`MANAGER_ENV`] for [`Pass::Names`] so `--setenv=NAME` reads each value from here.
fn systemd_env<'a>(
    env: &'a [(&'a str, OsString)],
    pass: &Pass,
) -> Result<Vec<(&'a str, &'a str)>, String> {
    let names = matches!(pass, Pass::Names);
    let mut own = Vec::new();
    for (name, value) in env {
        if CHILD_ENV.contains(name) || (names && MANAGER_ENV.contains(name)) {
            check_env_value(name, value, true)?;
            let text = value
                .to_str()
                .ok_or_else(|| format!("environment variable {name} is not valid UTF-8"))?;
            own.push((*name, text));
        }
    }
    Ok(own)
}

fn mask_package_env(text: &str, env: &[(&str, OsString)], package: bool) -> String {
    mask_package_output(text.as_bytes(), env, package, false, false)
}

/// Hides a package install's [`MANAGER_ENV`] values in `output`, also one `output` was cut in
/// ([`mask_output`]).
fn mask_package_output(
    output: &[u8],
    env: &[(&str, OsString)],
    package: bool,
    cut_start: bool,
    cut_end: bool,
) -> String {
    let secrets = env
        .iter()
        .filter(|(name, _)| package && package_setting(name))
        .filter_map(|(_, value)| value.to_str());
    mask_output(output, secrets, cut_start, cut_end)
}

/// The update as a transient user unit. Stopping the hub ends this `systemd-run`, not the unit.
/// An environment file it could not remove is logged; the next hub start sees to it
/// ([`clear_env_file`]).
async fn systemd(
    exe: &Path,
    log: &Path,
    env: &[(&str, OsString)],
    package: bool,
    tag: Option<&str>,
    units: &Units<'_>,
) -> Result<i32, Ended> {
    let (ended, removed) = systemd_unit(exe, log, env, package, tag, units).await;
    if let Err(error) = removed {
        crate::log::warn("update environment file left", &[("error", &error)]);
    }
    ended
}

/// [`systemd`], and how removing an older systemd's environment file went.
async fn systemd_unit(
    exe: &Path,
    log: &Path,
    env: &[(&str, OsString)],
    package: bool,
    tag: Option<&str>,
    units: &Units<'_>,
) -> (Result<i32, Ended>, Result<(), String>) {
    let pass = match pass_for(env, package, units).await {
        Ok(pass) => pass,
        Err(ended) => return (Err(ended), Ok(())),
    };
    let at_ms = now_ms();
    let unit = unit_name(at_ms);
    let argv = systemd_argv(exe, log, at_ms, env, &pass, tag);
    let (mut argv, own) = match (argv, systemd_env(env, &pass)) {
        (Ok(argv), Ok(own)) => (argv, own),
        (Err(e), _) | (_, Err(e)) => return (Err(Ended::NotStarted(e)), Ok(())),
    };
    if let Some(program) = argv.first_mut() {
        units.run.clone_into(program);
    }
    let spec = Spec {
        argv: &argv,
        cwd: None,
        env: &own,
        timeout: UPDATE_WAIT,
        kill_grace: KILL_GRACE,
        output_cap: RUN_OUTPUT,
        output: Output::Capture,
    };
    let (done, removed) = match &pass {
        Pass::File(file) => {
            let original = match write_env_file(file, &unit, env) {
                Ok(original) => original,
                Err(e) => return (Err(Ended::NotStarted(e)), Ok(())),
            };
            run_reading(&spec, file, original, || units.started(&unit)).await
        }
        Pass::Values | Pass::Names => (command::run(&spec).await, Ok(())),
    };
    (unit_ended(done, log, env, package), removed)
}

/// [`Pass::Values`] without package settings to hide; otherwise what the systemd that
/// `systemctl --version` names reads: [`Pass::Names`] from [`SETENV_NAME_SINCE`] on, an
/// environment file before it or when the version is not known.
async fn pass_for(
    env: &[(&str, OsString)],
    package: bool,
    units: &Units<'_>,
) -> Result<Pass, Ended> {
    if !package || !env.iter().any(|(name, _)| MANAGER_ENV.contains(name)) {
        return Ok(Pass::Values);
    }
    match systemd_version(units.ctl).await {
        Some(version) if version >= SETENV_NAME_SINCE => Ok(Pass::Names),
        _ => env_file_path(units.runtime, env)
            .map(Pass::File)
            .ok_or(Ended::NoPrivateRuntime),
    }
}

/// The version `ctl --version` names on its first line (`systemd 249 (249.11-…)`); `None` when it
/// cannot be run or read.
async fn systemd_version(ctl: &str) -> Option<u32> {
    let text = ask_ctl(ctl, &["--version"], &[]).await?;
    let mut words = text.lines().next()?.split_whitespace();
    if words.next()? != "systemd" {
        return None;
    }
    words.next()?.parse().ok()
}

/// Whether the user manager answers and does not know `unit`: it neither runs nor waits to start.
async fn unit_gone(ctl: &str, unit: &str, env: &[(&str, &str)]) -> bool {
    let service = format!("{unit}.service");
    let args = ["--user", "show", "--property=LoadState", &service];
    ask_ctl(ctl, &args, env)
        .await
        .is_some_and(|text| text.trim() == "LoadState=not-found")
}

/// What `ctl` prints for `args`; `None` when it cannot be run or fails.
async fn ask_ctl(ctl: &str, args: &[&str], env: &[(&str, &str)]) -> Option<String> {
    let line: Vec<String> = std::iter::once(&ctl)
        .chain(args)
        .map(ToString::to_string)
        .collect();
    let done = command::run(&Spec {
        argv: &line,
        cwd: None,
        env,
        timeout: CTL_WAIT,
        kill_grace: KILL_GRACE,
        output_cap: 4096,
        output: Output::Capture,
    })
    .await
    .ok()?;
    done.success()
        .then(|| String::from_utf8_lossy(&done.stdout).into_owned())
}

/// The package manager's settings as an older systemd's `EnvironmentFile=` reads them: each value
/// in double quotes with `\`, `"`, `` ` `` and `$` escaped, so spaces, quotes and line breaks come
/// back unchanged. [`env_header`] for `unit` comes first, so a file left behind is known as
/// this hub's.
fn env_file_text(unit: &str, env: &[(&str, OsString)]) -> Result<String, String> {
    let mut text = env_header(unit);
    for (name, value) in env.iter().filter(|(name, _)| MANAGER_ENV.contains(name)) {
        check_env_value(name, value, true)?;
        let value = value
            .to_str()
            .ok_or_else(|| format!("environment variable {name} is not valid UTF-8"))?;
        text.push_str(name);
        text.push_str("=\"");
        for c in value.chars() {
            if matches!(c, '\\' | '"' | '`' | '$') {
                text.push('\\');
            }
            text.push(c);
        }
        text.push_str("\"\n");
    }
    Ok(text)
}

/// The first line of the environment file for `unit`: `# <unit>.service environment, …`.
fn env_header(unit: &str) -> String {
    format!("# {unit}{ENV_HEADER_TAIL}")
}

/// The unit `head`, a file's first bytes, names in [`env_header`]'s exact line; `None` for any
/// other start.
fn header_unit(head: &[u8]) -> Option<&str> {
    let end = head.iter().position(|&b| b == b'\n')? + 1;
    let line = std::str::from_utf8(head.get(..end)?).ok()?;
    let unit = line.strip_prefix("# ")?.strip_suffix(ENV_HEADER_TAIL)?;
    let digits = unit.strip_prefix(UNIT_PREFIX)?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(unit)
}

/// Writes the package manager's settings for `unit` to `file`, a new owner-only file that appears
/// there complete or not at all. What is already there is never replaced or changed, and only what
/// this call made is removed when it fails.
fn write_env_file(file: &Path, unit: &str, env: &[(&str, OsString)]) -> Result<EnvFile, String> {
    use crate::sys::fs::{FsError, create_atomic_tracked};
    let text = env_file_text(unit, env)?;
    let mut pin = None;
    let written = create_atomic_tracked(file, text.as_bytes(), |f| pin = Some(f));
    if let Err(FsError::Io { path, source }) = &written
        && source.kind() == std::io::ErrorKind::AlreadyExists
    {
        return Err(format!(
            "{}: already there and left as it is: an earlier update may still need it, or it is \
             not Cataly's; try again later, or move it away if it is yours",
            path.display()
        ));
    }
    // Even a failed directory flush can leave the file published. Only a file we actually
    // wrote, still private and naming our unit, may be handed to systemd or cleaned up.
    let own = if let Some(pin) = pin {
        let meta = pin
            .metadata()
            .map_err(|e| format!("{}: {e}", file.display()))?;
        left_unit(file)?.filter(|now| now.matches(unit, &meta))
    } else {
        None
    };
    match written {
        Ok(()) => own.ok_or_else(|| changed_file(file)),
        Err(e) => {
            if let Some(original) = own
                && let Err(left) = original.remove(file)
            {
                return Err(format!("{e}; {left}"));
            }
            Err(e.to_string())
        }
    }
}

/// Keep the file open across the wait so a new file cannot recycle its inode. Remember its
/// metadata separately: an in-place edit changes the open file too.
#[derive(Debug)]
struct EnvFile {
    unit: String,
    _pin: std::fs::File,
    meta: std::fs::Metadata,
}

fn changed_file(file: &Path) -> String {
    format!(
        "{}: update environment file changed; left alone",
        file.display()
    )
}

impl EnvFile {
    fn matches(&self, unit: &str, meta: &std::fs::Metadata) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if self.meta.dev() != meta.dev()
                || self.meta.ino() != meta.ino()
                || self.meta.ctime() != meta.ctime()
                || self.meta.ctime_nsec() != meta.ctime_nsec()
            {
                return false;
            }
        }
        self.unit == unit && self.meta.len() == meta.len()
    }

    /// Reopen with the same no-follow, ownership and mode checks, then verify the unit and file
    /// identity immediately before unlinking. Another update may already own this fixed name.
    fn remove(self, file: &Path) -> Result<(), String> {
        match left_unit(file)? {
            Some(now) if now.matches(&self.unit, &self.meta) => {}
            None if file
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(());
            }
            _ => return Err(changed_file(file)),
        }
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("{}: {e}", file.display()))
            }
            _ => Ok(()),
        }
    }
}

/// Runs `systemd-run` for a unit that reads `file`, and removes the file once `started` shows that
/// unit's update runs ([`unit_runs`]: its manager read the file first) or once `systemd-run`
/// ended, whichever comes first. A probe that fails or sees another update shows no start: the
/// file stays for `systemd-run`'s end, or for the next hub start when stopping the hub ends this.
async fn run_reading(
    spec: &Spec<'_>,
    file: &Path,
    original: EnvFile,
    started: impl Fn() -> bool,
) -> (Result<Finished, CommandError>, Result<(), String>) {
    let run = command::run(spec);
    tokio::pin!(run);
    loop {
        tokio::select! {
            done = &mut run => return (done, original.remove(file)),
            () = tokio::time::sleep(START_PROBE) => {
                if started() {
                    let removed = original.remove(file);
                    return (run.await, removed);
                }
            }
        }
    }
}

/// Whether the update of `unit` runs: the PID last written in the install lock is a process of that
/// unit by its control group (`<proc>/<pid>/cgroup`), and its manager reads the environment file
/// before it starts one. Another update's, or anything that cannot be read, is no such sign. Only
/// the file's text is read: probing the lock itself could refuse it to the update just taking it.
fn unit_runs(install_lock: &Path, unit: &str, proc: &Path) -> bool {
    let Some(pid) = std::fs::read_to_string(install_lock)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
    else {
        return false;
    };
    let Ok(groups) = std::fs::read_to_string(proc.join(pid.to_string()).join("cgroup")) else {
        return false;
    };
    let service = format!("{unit}.service");
    groups
        .lines()
        .any(|line| line.rsplit('/').next() == Some(service.as_str()))
}

/// The user's runtime folder: `$XDG_RUNTIME_DIR`, else `/run/user/<uid>`.
fn runtime_dir(var: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    #[cfg(unix)]
    let uid = crate::sys::own_uid();
    #[cfg(windows)]
    let uid = 0;
    var("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| PathBuf::from(format!("/run/user/{uid}")), PathBuf::from)
}

/// Where an older systemd's environment file goes: in `runtime`, which must be this user's own
/// private folder. The path goes on a command line and into errors, so one that holds a package
/// setting's value is refused, as is one systemd would read as a pattern or specifier. There is no
/// other place.
fn env_file_path(runtime: &Path, env: &[(&str, OsString)]) -> Option<PathBuf> {
    // Without a last `/`, which would have a link checked as the folder it leads to.
    let runtime: PathBuf = runtime.components().collect();
    let file = runtime.join(ENV_FILE);
    let text = file.to_str()?;
    let special = |c: char| c.is_control() || matches!(c, '*' | '?' | '[' | ']' | '\\' | '%');
    let usable = runtime.is_absolute()
        && !text.contains(special)
        && mask_package_env(text, env, true) == text
        && crate::sys::fs::check_private_dir(&runtime).is_ok()
        && mode_is_0700(&runtime);
    usable.then_some(file)
}

/// Whether `dir` has mode 0700 itself, not a stricter one the private folder check also takes.
#[cfg(unix)]
fn mode_is_0700(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.permissions().mode() & 0o7777 == 0o700)
}

/// Windows has no modes, and no update there writes the file.
#[cfg(windows)]
fn mode_is_0700(_dir: &Path) -> bool {
    true
}

/// At the hub's start on Linux, the one system whose user service writes the file: sees to the
/// environment file an update left behind, when its hub stopped before removing it or the removal
/// failed. One a unit may still read is watched in the background ([`clear_left`]).
pub(super) fn clear_env_file() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let warn = |e: &String| crate::log::warn("update environment file left", &[("error", e)]);
    // Without a usable environment or folder no update of this hub writes the file.
    let runtime = runtime_dir(|k| std::env::var_os(k));
    let Ok(env) = update_env(true, true, |k| std::env::var_os(k)) else {
        return;
    };
    let Some(file) = env_file_path(&runtime, &env) else {
        return;
    };
    let original = match left_unit(&file) {
        Ok(Some(original)) => original,
        Ok(None) => return,
        Err(e) => return warn(&e),
    };
    let lock = Layout::of_running().ok().map(|l| l.lock());
    crate::sys::spawn_detached(async move {
        let units = Units::system(&runtime, lock.as_deref());
        if let Err(e) = clear_left(&file, original, &units, &env, UPDATE_WAIT).await {
            warn(&e);
        }
    });
}

/// Removes `file`, left by an earlier hub, once nothing can still read it: its unit's
/// update runs, or `wait` has passed and the user manager does not know the unit. A free install
/// lock, or a manager that does not know the unit yet, proves nothing earlier: the request that
/// hub sent just before it stopped may still wait for the manager.
async fn clear_left(
    file: &Path,
    original: EnvFile,
    units: &Units<'_>,
    env: &[(&str, OsString)],
    wait: Duration,
) -> Result<(), String> {
    let unit = &original.unit;
    let own = systemd_env(env, &Pass::Values)?;
    let until = tokio::time::Instant::now() + wait;
    while !units.started(unit) {
        if tokio::time::Instant::now() >= until {
            if unit_gone(units.ctl, unit, &own).await {
                break;
            }
            return Err(format!(
                "{}: kept, {unit} may still read it",
                file.display()
            ));
        }
        tokio::time::sleep(START_PROBE).await;
    }
    original.remove(file)
}

/// The unit an environment file of this hub's at `file` was written for: a private regular file
/// in a private folder starting with [`env_header`]'s exact line. `None` when there is no file or
/// it is anything else, also an empty one or part of that line: it may be the user's and stays.
fn left_unit(file: &Path) -> Result<Option<EnvFile>, String> {
    use crate::sys::fs::{FsError, check_private_dir, private_reader};
    use std::io::Read as _;
    let opened = match private_reader(file) {
        Ok(opened) => opened,
        Err(FsError::Io { path, source }) => return Err(format!("{}: {source}", path.display())),
        Err(_) => None,
    };
    let Some((reader, meta)) = opened else {
        return Ok(None);
    };
    if file
        .parent()
        .is_none_or(|dir| check_private_dir(dir).is_err())
    {
        return Ok(None);
    }
    let mut head = Vec::new();
    (&reader)
        .take(ENV_HEADER_MAX)
        .read_to_end(&mut head)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(header_unit(&head).map(|unit| EnvFile {
        unit: unit.to_owned(),
        _pin: reader,
        meta,
    }))
}

/// How the update's `systemd-run` ended.
fn unit_ended(
    done: Result<Finished, CommandError>,
    log: &Path,
    env: &[(&str, OsString)],
    package: bool,
) -> Result<i32, Ended> {
    let done = done.map_err(|e| Ended::NotStarted(e.to_string()))?;
    if done.timed_out {
        return Err(no_end(log));
    }
    match done.exit {
        Exit::Code(code) if code == 0 || done.stderr.is_empty() => Ok(code),
        Exit::Code(code) => {
            let said = mask_package_output(&done.stderr, env, package, false, done.truncated);
            let first = said.lines().next().unwrap_or_default();
            Err(Ended::Failed(code, first.to_owned()))
        }
        other => Err(Ended::Stopped(
            Some(format!("{other:?}")),
            last_line(log, env, package),
        )),
    }
}

/// The update in a process group of its own, so the hub's end does not end it.
async fn plain(
    exe: &Path,
    log: &Path,
    env: &[(&str, OsString)],
    package: bool,
    tag: Option<&str>,
) -> Result<i32, Ended> {
    // Both streams must follow this attempt's file even after the next log is published.
    let stdout =
        crate::sys::fs::open_append_private(log).map_err(|e| Ended::NotStarted(e.to_string()))?;
    let stderr = stdout
        .try_clone()
        .map_err(|e| Ended::NotStarted(format!("{}: {e}", log.display())))?;
    let mut c = tokio::process::Command::new(exe);
    c.args(update_args(tag))
        .env_clear()
        .envs(env.iter().map(|(k, v)| (*k, v.as_os_str())))
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .kill_on_drop(false);
    #[cfg(unix)]
    c.process_group(0);
    #[cfg(windows)]
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = c.spawn().map_err(|e| Ended::NotStarted(e.to_string()))?;
    match tokio::time::timeout(UPDATE_WAIT, child.wait()).await {
        Ok(Ok(status)) => {
            if let Some(code) = status.code() {
                Ok(code)
            } else {
                Err(Ended::Stopped(None, last_line(log, env, package)))
            }
        }
        Ok(Err(e)) => Err(Ended::Unseen(e.to_string())),
        Err(_) => Err(no_end(log)),
    }
}

fn no_end(log: &Path) -> Ended {
    Ended::NoEnd(log.display().to_string())
}

/// The log's last non-empty line, from its end only, without a package setting's value.
fn last_line(log: &Path, env: &[(&str, OsString)], package: bool) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let tail = std::fs::File::open(log).and_then(|mut f| {
        let start = f.metadata()?.len().saturating_sub(LOG_TAIL);
        f.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        f.read_to_end(&mut bytes)?;
        Ok(mask_package_output(&bytes, env, package, start > 0, false))
    });
    match tail {
        Ok(text) => text
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("the log is empty")
            .into(),
        Err(error) => {
            let said = format!("could not read {}: {error}", log.display());
            mask_package_env(&said, env, package)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with<'a>(set: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |k| {
            set.iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| OsString::from(v))
        }
    }

    fn invalid_utf8() -> OsString {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            OsString::from_vec(vec![b'l', b'e', b'a', b'k', 0xff, b'9'])
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt as _;
            OsString::from_wide(&[u16::from(b'l'), 0xd800, u16::from(b'9')])
        }
    }

    #[test]
    fn under_the_service_the_update_is_a_waited_unit_with_the_hubs_paths() {
        let env = [("PATH", OsString::from("/bin:/usr/bin"))];
        let argv = systemd_argv(
            Path::new("/opt/cataly"),
            Path::new("/s/logs/update.log"),
            7,
            &env,
            &Pass::Values,
            None,
        )
        .unwrap();
        assert_eq!(
            argv,
            [
                "systemd-run",
                "--user",
                "--wait",
                "--collect",
                "--quiet",
                "--unit=cataly-update-7",
                "--property=StandardOutput=append:/s/logs/update.log",
                "--property=StandardError=inherit",
                "--setenv=PATH=/bin:/usr/bin",
                "/opt/cataly",
                "update",
            ]
        );
    }

    /// The hub keeps the previous update's log open; the next update still gets a new one.
    #[test]
    fn a_new_log_starts_while_the_previous_one_is_open() {
        use crate::sys::fs::start_private_log;
        use std::io::Read as _;

        let dir = crate::sys::fs::tests::scratch("update-log-open");
        let log = dir.join("update.log");
        start_private_log(&log, b"first\n").unwrap();
        let mut held = std::fs::File::open(&log).unwrap();
        start_private_log(&log, b"second\n").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "second\n");
        let mut previous = String::new();
        held.read_to_string(&mut previous).unwrap();
        assert_eq!(previous, "first\n");
    }

    #[test]
    fn an_automatic_update_installs_only_the_checked_release() {
        let argv = systemd_argv(
            Path::new("/opt/cataly"),
            Path::new("/s/u.log"),
            7,
            &[],
            &Pass::Values,
            Some("v1.2.3"),
        )
        .unwrap();
        assert!(argv.ends_with(&["update".into(), "--tag".into(), "v1.2.3".into()]));
    }

    #[test]
    fn the_update_gets_the_hubs_release_key_and_nothing_else_new() {
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let env = update_env(
            false,
            true,
            with(&[
                ("PATH", "/bin"),
                ("XDG_STATE_HOME", "/s"),
                ("OPENAI_API_KEY", "sk-unrelated"),
                (RELEASE_KEY_ENV, key),
            ]),
        )
        .unwrap();
        let names: Vec<&str> = env.iter().map(|(k, _)| *k).collect();
        assert_eq!(names, ["PATH", "XDG_STATE_HOME", RELEASE_KEY_ENV]);
        assert_eq!(env[2].1, key);
        let argv = systemd_argv(
            Path::new("/opt/cataly"),
            Path::new("/s/u.log"),
            7,
            &env,
            &Pass::Values,
            None,
        )
        .unwrap();
        let setenv = format!("--setenv={RELEASE_KEY_ENV}={key}");
        assert_eq!(argv.iter().filter(|a| **a == setenv).count(), 1);
        assert!(!argv.iter().any(|a| a.contains("OPENAI_API_KEY")));

        let env = update_env(false, true, with(&[("PATH", "/bin")])).unwrap();
        assert_eq!(env, [("PATH", OsString::from("/bin"))]);
        let argv = systemd_argv(
            Path::new("/opt/cataly"),
            Path::new("/s/u.log"),
            7,
            &env,
            &Pass::Values,
            None,
        )
        .unwrap();
        assert!(!argv.iter().any(|a| a.contains(RELEASE_KEY_ENV)));
    }

    fn count_arg(argv: &[String], want: &str) -> usize {
        argv.iter().filter(|a| a.as_str() == want).count()
    }

    fn assert_package_systemd_and_mask(env: &[(&str, OsString)], tag: Option<&str>) {
        let argv = systemd_argv(
            Path::new("/pkg/cataly"),
            Path::new("/s/u.log"),
            9,
            env,
            &Pass::Names,
            tag,
        )
        .unwrap();
        let own = systemd_env(env, &Pass::Names).unwrap();
        for manager_key in [
            "XDG_CONFIG_HOME",
            "NPM_CONFIG_REGISTRY",
            "NODE_EXTRA_CA_CERTS",
            "HTTPS_PROXY",
            "NO_PROXY",
        ] {
            let flag = format!("--setenv={manager_key}");
            assert_eq!(count_arg(&argv, &flag), 1, "{argv:?}");
            let env_hits = own.iter().filter(|(k, _)| *k == manager_key).count();
            assert_eq!(env_hits, 1, "{own:?}");
        }
        for secret in [
            "/secret-cfg",
            "https://reg-tok@r.invalid/",
            "/secret/ca.pem",
            "http://proxy-u:proxy-pw@127.0.0.1:8080",
            "sk-unrelated",
        ] {
            assert!(!argv.iter().any(|a| a.contains(secret)), "{argv:?}");
        }
        let sample = "err https://reg-tok@r.invalid/ via http://proxy-u:proxy-pw@127.0.0.1:8080";
        let masked = mask_package_env(sample, env, true);
        assert_eq!(masked, "err [masked] via [masked]");
        assert_eq!(mask_package_env(sample, env, false), sample);
    }

    #[test]
    fn package_updates_forward_manager_env_without_duplicates_or_cmdline_values() {
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let input = [
            ("PATH", "/bin"),
            ("XDG_CONFIG_HOME", "/secret-cfg"),
            ("XDG_STATE_HOME", "/state"),
            (RELEASE_KEY_ENV, key),
            ("NPM_CONFIG_REGISTRY", "https://reg-tok@r.invalid/"),
            ("NODE_EXTRA_CA_CERTS", "/secret/ca.pem"),
            ("HTTPS_PROXY", "http://proxy-u:proxy-pw@127.0.0.1:8080"),
            ("NO_PROXY", ""),
            ("OPENAI_API_KEY", "sk-unrelated"),
        ];
        let mut reversed_input = input;
        reversed_input.reverse();
        let modes = [
            (false, false, None),
            (false, true, Some("v0.2.32")),
            (true, false, None),
            (true, true, Some("v0.2.32")),
        ];
        let mut reversed_modes = modes;
        reversed_modes.reverse();

        for mode_list in [&modes[..], &reversed_modes[..]] {
            for &(package, service, tag) in mode_list {
                for table in [&input[..], &reversed_input[..]] {
                    let env = update_env(package, service, with(table)).unwrap();
                    let names: Vec<&str> = env.iter().map(|(k, _)| *k).collect();
                    assert!(!names.contains(&"OPENAI_API_KEY"));
                    assert!(!names.contains(&"http_proxy"));
                    if !package {
                        assert_eq!(
                            names,
                            ["PATH", "XDG_CONFIG_HOME", "XDG_STATE_HOME", RELEASE_KEY_ENV]
                        );
                        continue;
                    }
                    assert_eq!(
                        names,
                        [
                            "PATH",
                            "XDG_CONFIG_HOME",
                            "XDG_STATE_HOME",
                            RELEASE_KEY_ENV,
                            "NPM_CONFIG_REGISTRY",
                            "NODE_EXTRA_CA_CERTS",
                            "HTTPS_PROXY",
                            "NO_PROXY",
                        ]
                    );
                    assert_package_systemd_and_mask(&env, tag);
                }
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn only_the_package_updater_inherits_custom_windows_global_roots() {
        let roots = [
            ("NPM_CONFIG_PREFIX", r"C:\npm & tools"),
            ("BUN_INSTALL", r"D:\Bun & tools"),
        ];
        let ordinary = update_env(false, false, with(&roots)).unwrap();
        assert_eq!(ordinary, Vec::<(&str, OsString)>::new());
        let env = update_env(true, false, with(&roots)).unwrap();
        for (name, value) in roots {
            assert!(env.contains(&(name, OsString::from(value))));
            assert_eq!(mask_package_env(value, &env, true), "[masked]");
            let bad = update_env(true, false, |k| (k == name).then(invalid_utf8));
            assert_eq!(
                bad.unwrap_err(),
                format!("environment variable {name} is not valid UTF-8")
            );
        }
    }

    #[derive(Clone, Copy)]
    struct BadEnvCase {
        package: bool,
        service: bool,
        key: &'static str,
        utf8_allowed: bool,
    }

    #[test]
    fn unforwardable_update_env_is_refused_without_exposing_values() {
        let cases = [
            BadEnvCase {
                package: true,
                service: false,
                key: "HTTPS_PROXY",
                utf8_allowed: false,
            },
            BadEnvCase {
                package: true,
                service: true,
                key: "NPM_CONFIG_REGISTRY",
                utf8_allowed: false,
            },
            BadEnvCase {
                package: true,
                service: false,
                key: "XDG_CONFIG_HOME",
                utf8_allowed: false,
            },
            BadEnvCase {
                package: false,
                service: true,
                key: "XDG_STATE_HOME",
                utf8_allowed: false,
            },
            BadEnvCase {
                package: false,
                service: false,
                key: "PATH",
                utf8_allowed: true,
            },
        ];
        let mut reversed = cases;
        reversed.reverse();
        for list in [&cases[..], &reversed[..]] {
            for case in list {
                let nul = OsString::from("secret-head\0secret-tail");
                let with_nul = |k: &str| (k == case.key).then(|| nul.clone());
                let err = update_env(case.package, case.service, with_nul).unwrap_err();
                assert!(err.contains(case.key), "{err}");
                assert!(!err.contains("secret-"), "{err}");

                let with_bad_utf8 = |k: &str| (k == case.key).then(invalid_utf8);
                let bad_utf8 = update_env(case.package, case.service, with_bad_utf8);
                if case.utf8_allowed {
                    assert!(bad_utf8.is_ok());
                } else {
                    let err = bad_utf8.unwrap_err();
                    assert!(err.contains(case.key), "{err}");
                    assert!(!err.contains("leak"), "{err}");
                }
            }
        }
    }

    #[test]
    fn the_last_log_line_is_reported() {
        let dir = crate::sys::fs::tests::scratch("update-log");
        let log = dir.join("update.log");
        let last = || last_line(&log, &[], false);
        assert!(last().starts_with(&format!("could not read {}:", log.display())));
        std::fs::write(&log, "\n \n").unwrap();
        assert_eq!(last(), "the log is empty");
        std::fs::write(&log, "started\nheld: lane a is working\n\n").unwrap();
        assert_eq!(last(), "held: lane a is working");
    }

    /// A setting's value with a line break, cut anywhere by the log's tail or by the cap on what
    /// `systemd-run` said, shows no part of it in the line the owner is told.
    #[test]
    fn a_package_value_cut_from_the_output_is_not_told_in_part() {
        let secret = "http://u:pw@h/one\ntwo-가";
        let env = [("HTTPS_PROXY", OsString::from(secret))];
        let tail = usize::try_from(LOG_TAIL).unwrap();
        let dir = crate::sys::fs::tests::scratch("update-log-cut");
        let log = dir.join("update.log");
        for kept in 1..=secret.len() {
            let rest = "y".repeat(tail - kept);
            std::fs::write(&log, format!("started\n{secret}{rest}")).unwrap();
            let told = last_line(&log, &env, true);
            assert_eq!(told, format!("[masked]{rest}"), "{kept} bytes in the tail");
            std::fs::write(&log, format!("started\nfailed: {secret} end\n")).unwrap();
            assert_eq!(last_line(&log, &env, true), "failed: [masked] end");

            let mut stderr = b"boom ".to_vec();
            stderr.extend(&secret.as_bytes()[..kept]);
            let done = Finished {
                exit: Exit::Code(1),
                timed_out: false,
                cancelled: false,
                stdout: Vec::new(),
                stderr,
                stdout_bytes: 0,
                stdout_sha256: None,
                truncated: kept < secret.len(),
                pipes_held: false,
            };
            let Err(Ended::Failed(1, told)) = unit_ended(Ok(done), &log, &env, true) else {
                panic!("a failed systemd-run");
            };
            assert_eq!(told, "boom [masked]", "{kept} bytes before the cap");
        }
    }

    /// systemd's own reading of double-quoted `EnvironmentFile=` values (`src/basic/env-file.c`),
    /// kept apart from the writer: a backslash before `"`, `\`, `` ` `` or `$` gives that
    /// character, before a line break nothing, before anything else itself. A line starting with
    /// `#` or `;` is a comment.
    #[cfg(unix)]
    fn read_env_file(text: &str) -> Vec<(String, String)> {
        let mut read = Vec::new();
        let mut rest = text;
        while !rest.is_empty() {
            if rest.starts_with(['#', ';']) {
                rest = rest.split_once('\n').map_or("", |(_, next)| next);
                continue;
            }
            let (name, quoted) = rest.split_once("=\"").expect("NAME=\" opens a line");
            let mut value = String::new();
            let mut chars = quoted.char_indices();
            let end = loop {
                let (at, c) = chars.next().expect("a closing quote");
                match c {
                    '"' => break at + 1,
                    '\\' => match chars.next().expect("an escaped character").1 {
                        e @ ('"' | '\\' | '`' | '$') => value.push(e),
                        '\n' => {}
                        other => {
                            value.push('\\');
                            value.push(other);
                        }
                    },
                    other => value.push(other),
                }
            };
            rest = quoted[end..]
                .strip_prefix('\n')
                .expect("a line break ends it");
            read.push((name.to_owned(), value));
        }
        read.sort();
        read
    }

    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Systemd {
        V250,
        V249,
        Unread,
    }

    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Settings {
        Absent,
        XdgOnly,
        Secrets,
    }

    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Outcome {
        /// The unit's update takes the install lock after the manager read the file.
        Started,
        /// Something is already at the file's path.
        NotCreated,
        /// The user has no runtime folder.
        NoRuntime,
        RunFails,
        /// The install lock cannot be probed; the manager reads the file late.
        NoProbe,
        NotRemoved,
        /// Another update unit holds the install lock; the manager reads the file late.
        OtherLock,
    }

    #[cfg(unix)]
    fn settings_table(settings: Settings) -> Vec<(&'static str, &'static str)> {
        let mut table = vec![("PATH", "/bin"), ("XDG_STATE_HOME", "/state")];
        if settings != Settings::Absent {
            table.push(("XDG_CONFIG_HOME", "/home/o w/.config \"x\""));
        }
        if settings == Settings::Secrets {
            table.extend([
                ("NPM_CONFIG_REGISTRY", "https://reg-tok@r.invalid/"),
                (
                    "NODE_EXTRA_CA_CERTS",
                    "/secret/ca \"q\" 'one' $HOME `tick` \\back\\ #hash ;semi\nnext\r\n\ttab  ",
                ),
                ("HTTPS_PROXY", "http://proxy-u:proxy-pw@127.0.0.1:8080"),
                ("NO_PROXY", ""),
                ("no_proxy", "localhost,.내부망"),
            ]);
        }
        table
    }

    /// A `systemctl` that names `systemd` (failing for [`Systemd::Unread`]) and a `systemd-run`
    /// that records its arguments and environment, copies the environment file as the manager
    /// reads it, then fails, swaps the file for a folder, or waits for the file to go; in `late`
    /// mode it copies the file only after several start probes and ends at once.
    #[cfg(unix)]
    fn fake_programs(dir: &Path, systemd: Systemd) -> (String, String) {
        let d = dir.display();
        let (line, status) = match systemd {
            Systemd::V250 => ("systemd 250 (250.3-2)", 0),
            Systemd::V249 => ("systemd 249 (249.11-0ubuntu3.12)", 0),
            Systemd::Unread => ("systemd 255 (255.4-1)", 1),
        };
        let ctl = dir.join("systemctl");
        let ctl_text = format!(
            "#!/bin/sh\necho called >> '{d}/ctl-calls'\n\
             printf '%s\\n+PAM\\n' '{line}'\nexit {status}\n"
        );
        std::fs::write(&ctl, ctl_text).unwrap();
        let run = dir.join("systemd-run");
        let run_text = format!(
            r#"#!/bin/sh
d='{d}'
printf '%s\n' "$@" > "$d/argv"
env > "$d/own-env"
f=''
for a in "$@"; do
  case "$a" in --property=EnvironmentFile=*) f="${{a#--property=EnvironmentFile=}}" ;; esac
done
m="$(cat "$d/mode")"
[ -n "$f" ] && [ "$m" != late ] && cp "$f" "$d/read"
: > "$d/started"
case "$m" in
  fail) echo 'boom https://reg-tok@r.invalid/' >&2; exit 3 ;;
  keep) [ -n "$f" ] && rm -f "$f" && mkdir "$f" && : > "$f/x"; exit 0 ;;
  late)
    [ -z "$f" ] && exit 0
    sleep 0.3
    cp "$f" "$d/read"
    if [ -e "$f" ]; then echo present > "$d/at-exit"; else echo gone > "$d/at-exit"; fi
    exit 0 ;;
esac
[ -z "$f" ] && exit 0
i=0
while [ -e "$f" ] && [ "$i" -lt 400 ]; do sleep 0.05; i=$((i+1)); done
if [ -e "$f" ]; then echo present > "$d/at-exit"; else echo gone > "$d/at-exit"; fi
"#
        );
        std::fs::write(&run, run_text).unwrap();
        crate::sys::fs::tests::make_executable(&ctl);
        crate::sys::fs::tests::make_executable(&run);
        (run.display().to_string(), ctl.display().to_string())
    }

    #[cfg(unix)]
    struct Seen {
        dir: crate::sys::fs::tests::Scratch,
        file: PathBuf,
        result: String,
        removed: Result<(), String>,
    }

    /// Puts this test process in `unit`'s control group as `<proc>/<pid>/cgroup` shows it.
    #[cfg(unix)]
    fn join_unit(proc: &Path, unit: &str) {
        let at = proc.join(std::process::id().to_string());
        std::fs::create_dir_all(&at).unwrap();
        let group = format!("0::/user.slice/user-1000.slice/user@1000.service/app.slice/{unit}");
        std::fs::write(at.join("cgroup"), format!("{group}.service\n")).unwrap();
    }

    /// One update under the service through [`systemd_unit`]; for [`Outcome::Started`] the test
    /// takes the install lock once the fake unit runs, from that unit's control group, as the
    /// started update does; for [`Outcome::OtherLock`] it holds the lock from another unit's.
    #[cfg(unix)]
    async fn run_case(systemd: Systemd, settings: Settings, outcome: Outcome) -> Seen {
        let dir = crate::sys::fs::tests::scratch("update-unit");
        let (run, ctl) = fake_programs(&dir, systemd);
        let mode = match outcome {
            Outcome::RunFails => "fail",
            Outcome::NotRemoved => "keep",
            Outcome::NoProbe | Outcome::OtherLock => "late",
            Outcome::Started | Outcome::NotCreated | Outcome::NoRuntime => "ok",
        };
        std::fs::write(dir.join("mode"), mode).unwrap();
        let runtime = dir.join("rt");
        let file = runtime.join(ENV_FILE);
        if outcome != Outcome::NoRuntime {
            crate::sys::fs::ensure_private_dir(&runtime).unwrap();
        }
        if outcome == Outcome::NotCreated {
            std::os::unix::fs::symlink(dir.join("nowhere"), &file).unwrap();
        }
        let (lock_path, proc) = (dir.join("lock"), dir.join("proc"));
        let take_lock = || {
            let Ok(lock::LockOutcome::Acquired(held)) = lock::acquire(&lock_path) else {
                panic!("the install lock could not be taken");
            };
            held
        };
        let _other = match outcome {
            Outcome::NoProbe => {
                std::os::unix::fs::symlink(dir.join("nowhere"), &lock_path).unwrap();
                None
            }
            Outcome::OtherLock => {
                join_unit(&proc, "cataly-update-1");
                Some(take_lock())
            }
            _ => None,
        };
        let env = update_env(true, true, with(&settings_table(settings))).unwrap();
        let units = Units {
            run: &run,
            ctl: &ctl,
            runtime: &runtime,
            lock: Some(&lock_path),
            proc: &proc,
        };
        let log = dir.join("u.log");
        let unit = systemd_unit(Path::new("/pkg/cataly"), &log, &env, true, None, &units);
        let locker = async {
            if outcome != Outcome::Started {
                return None;
            }
            for _ in 0..4000 {
                if dir.join("started").exists() {
                    let argv = std::fs::read_to_string(dir.join("argv")).unwrap();
                    let name = argv.lines().find_map(|a| a.strip_prefix("--unit="));
                    join_unit(&proc, name.expect("a unit name"));
                    return Some(take_lock());
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            None
        };
        let ((ended, removed), _held) = tokio::join!(unit, locker);
        let result = match ended {
            Ok(code) => format!("ok {code}"),
            Err(e) => e.words(Language::English),
        };
        Seen {
            dir,
            file,
            result,
            removed,
        }
    }

    /// The table's expectations, worked out apart from the code under test.
    #[cfg(unix)]
    fn check_case(systemd: Systemd, settings: Settings, outcome: Outcome, seen: &Seen) {
        let at = format!("{systemd:?} {settings:?} {outcome:?}: {}", seen.result);
        let d: &Path = &seen.dir;
        let uses_file = settings != Settings::Absent && systemd != Systemd::V250;
        let refused = uses_file && matches!(outcome, Outcome::NotCreated | Outcome::NoRuntime);
        let left = uses_file && outcome == Outcome::NotRemoved;
        let table = settings_table(settings);
        let manager: Vec<(&str, &str)> = table
            .iter()
            .copied()
            .filter(|(name, _)| MANAGER_ENV.contains(name))
            .collect();
        let shown: Vec<&str> = manager
            .iter()
            .map(|(_, value)| *value)
            .filter(|value| !value.is_empty())
            .collect();
        let secret: Vec<&str> = manager
            .iter()
            .filter(|(name, value)| !CHILD_ENV.contains(name) && !value.is_empty())
            .map(|(_, value)| *value)
            .collect();
        let ctl_called = settings != Settings::Absent;
        assert_eq!(d.join("ctl-calls").exists(), ctl_called, "{at}");
        let stderr = if secret.is_empty() {
            "https://reg-tok@r.invalid/"
        } else {
            crate::sys::secrets::MASK
        };
        let failed = format!("the update failed (status 3): boom {stderr}");
        if refused {
            assert!(seen.result.starts_with("not started: "), "{at}");
            let told = seen.result.contains("needs a private runtime folder");
            assert_eq!(told, outcome == Outcome::NoRuntime, "{at}");
        } else if outcome == Outcome::RunFails {
            assert_eq!(seen.result, failed, "{at}");
        } else {
            assert_eq!(seen.result, "ok 0", "{at}");
        }
        let removed = seen.removed.as_ref().err().map_or("", String::as_str);
        for value in &secret {
            assert!(!seen.result.contains(value), "{at}");
            assert!(!removed.contains(value), "{at}");
        }
        assert_eq!(seen.removed.is_err(), left, "{at}: {removed}");
        assert_eq!(seen.file.is_dir(), left, "{at}");
        assert!(!seen.file.is_file(), "{at}: the environment file was left");
        if refused {
            assert!(!d.join("argv").exists(), "{at}: a unit was asked for");
            return;
        }
        check_unit(&at, d, &seen.file, uses_file, &manager, &shown, &secret);
        let read = std::fs::read_to_string(d.join("read")).ok();
        let at_exit = std::fs::read_to_string(d.join("at-exit")).ok();
        if !uses_file {
            assert_eq!((read, at_exit), (None, None), "{at}");
            return;
        }
        let mut want: Vec<(String, String)> = manager
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        want.sort();
        let read = read.expect("the unit read the file");
        let argv = std::fs::read_to_string(d.join("argv")).unwrap();
        let unit = argv.lines().find_map(|a| a.strip_prefix("--unit="));
        let header = format!(
            "# {}.service environment, written by the Cataly hub\n",
            unit.expect("a unit name")
        );
        assert!(read.starts_with(&header), "{at}");
        assert_eq!(read_env_file(&read), want, "{at}");
        // Only the unit's own start lets the file go before `systemd-run` ends.
        let at_end = match outcome {
            Outcome::Started => Some("gone\n"),
            Outcome::NoProbe | Outcome::OtherLock => Some("present\n"),
            Outcome::NotCreated | Outcome::NoRuntime | Outcome::RunFails | Outcome::NotRemoved => {
                None
            }
        };
        assert_eq!(at_exit.as_deref(), at_end, "{at}");
    }

    /// What the fake `systemd-run` got: the file or each name, never a package setting's value.
    #[cfg(unix)]
    fn check_unit(
        at: &str,
        d: &Path,
        file: &Path,
        uses_file: bool,
        manager: &[(&str, &str)],
        shown: &[&str],
        secret: &[&str],
    ) {
        let argv_text = std::fs::read_to_string(d.join("argv")).unwrap();
        let argv: Vec<&str> = argv_text.lines().collect();
        for value in shown {
            assert!(!argv_text.contains(value), "{at}: {argv_text}");
        }
        let file_arg = format!("--property=EnvironmentFile={}", file.display());
        let given: Vec<&str> = argv
            .iter()
            .copied()
            .filter(|a| a.starts_with("--property=EnvironmentFile="))
            .collect();
        let want: Vec<&str> = uses_file.then_some(file_arg.as_str()).into_iter().collect();
        assert_eq!(given, want, "{at}: {argv_text}");
        for (name, _) in manager {
            let bare = format!("--setenv={name}");
            let bare_count = argv.iter().filter(|a| **a == bare).count();
            assert_eq!(bare_count, usize::from(!uses_file), "{at}: {argv_text}");
            let with_value = format!("{bare}=");
            assert!(!argv.iter().any(|a| a.starts_with(&with_value)), "{at}");
        }
        let own_env = std::fs::read_to_string(d.join("own-env")).unwrap();
        for value in secret {
            assert_eq!(own_env.contains(value), !uses_file, "{at}: {value}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn every_systemd_gets_package_settings_and_never_keeps_them_on_disk() {
        let mut cases = Vec::new();
        for systemd in [Systemd::V250, Systemd::V249, Systemd::Unread] {
            for settings in [Settings::Absent, Settings::XdgOnly, Settings::Secrets] {
                for outcome in [
                    Outcome::Started,
                    Outcome::NotCreated,
                    Outcome::NoRuntime,
                    Outcome::RunFails,
                    Outcome::NoProbe,
                    Outcome::NotRemoved,
                    Outcome::OtherLock,
                ] {
                    cases.push((systemd, settings, outcome));
                }
            }
        }
        let reversed: Vec<_> = cases.iter().rev().copied().collect();
        for (systemd, settings, outcome) in cases.into_iter().chain(reversed) {
            let seen = run_case(systemd, settings, outcome).await;
            check_case(systemd, settings, outcome, &seen);
        }
    }

    /// Only the user's own private runtime folder takes the file, whatever the hub's socket folder
    /// is, and never one whose path would show a setting's value.
    #[cfg(unix)]
    #[test]
    fn the_update_env_file_goes_only_to_the_users_private_runtime_folder() {
        use std::os::unix::fs::PermissionsExt as _;
        let own = format!("/run/user/{}", crate::sys::own_uid());
        assert_eq!(runtime_dir(with(&[])), Path::new(&own));
        let empty = [("XDG_RUNTIME_DIR", "")];
        assert_eq!(runtime_dir(with(&empty)), Path::new(&own));
        let set = [("XDG_RUNTIME_DIR", "/r/7")];
        assert_eq!(runtime_dir(with(&set)), Path::new("/r/7"));

        let dir = crate::sys::fs::tests::scratch("update-env-place");
        let folder = |name: &str, mode| {
            let at = dir.join(name);
            std::fs::create_dir_all(&at).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode)).unwrap();
            at
        };
        let long = folder(&"x".repeat(120), 0o700);
        let link = dir.join("link");
        std::os::unix::fs::symlink(&long, &link).unwrap();
        let plain = dir.join("file");
        std::fs::write(&plain, "").unwrap();
        let config = dir.join("config");
        let cases = [
            (folder("own", 0o700), true),
            (long, true),
            (PathBuf::from(format!("{}/own/", dir.display())), true),
            (folder("read-only", 0o500), false),
            (folder("sticky", 0o1700), false),
            (PathBuf::from("/root"), false),
            (PathBuf::from(format!("{}/", link.display())), false),
            (folder("group", 0o750), false),
            (folder("others", 0o701), false),
            (folder("glob*", 0o700), false),
            (folder("percent%h", 0o700), false),
            (folder("config/run", 0o700), false),
            (link, false),
            (plain, false),
            (dir.join("missing"), false),
            (PathBuf::from("run"), false),
        ];
        let set = [("XDG_CONFIG_HOME", config.to_str().unwrap())];
        let env = update_env(true, true, with(&set)).unwrap();
        for (runtime, taken) in cases.iter().chain(cases.iter().rev()) {
            let want = taken.then(|| runtime.join(ENV_FILE));
            assert_eq!(env_file_path(runtime, &env), want, "{}", runtime.display());
        }
        for language in [Language::English, Language::Korean] {
            let told = Ended::NoPrivateRuntime.words(language);
            assert!(told.contains("XDG_RUNTIME_DIR"), "{told}");
            assert!(told.contains("250") && told.contains("0700"), "{told}");
        }
    }

    /// A hub start after an update: what it finds at `file`, then what the watch it starts does
    /// within `wait`. `says` is the user manager's answer about any unit; `None` fails.
    #[cfg(unix)]
    async fn hub_start(
        dir: &Path,
        lock: Option<&Path>,
        says: Option<&str>,
        wait: Duration,
    ) -> Result<(), String> {
        let file = dir.join(ENV_FILE);
        let Some(original) = left_unit(&file)? else {
            return Ok(());
        };
        let unit = &original.unit;
        let ctl = dir.join("ctl");
        let answer = says.map_or("exit 1".to_owned(), |state| {
            format!("[ \"$4\" = '{unit}.service' ] && echo 'LoadState={state}'")
        });
        std::fs::write(&ctl, format!("#!/bin/sh\n{answer}\n")).unwrap();
        crate::sys::fs::tests::make_executable(&ctl);
        let units = Units {
            run: "false",
            ctl: &ctl.display().to_string(),
            runtime: dir,
            lock,
            proc: &dir.join("proc"),
        };
        clear_left(&file, original, &units, &[], wait).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_hub_start_removes_only_its_own_update_env_files() {
        use std::os::unix::fs::PermissionsExt as _;
        let chmod = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let dir = crate::sys::fs::tests::scratch("update-env-clear");
        let file = dir.join(ENV_FILE);
        let env = update_env(true, true, with(&[("HTTPS_PROXY", "http://u:pw@p:1")])).unwrap();
        let unit = "cataly-update-42";
        // No update runs, the watch is over and the manager does not know the unit.
        let clear = || hub_start(&dir, None, Some("not-found"), Duration::ZERO);
        let others = [
            "hub.sock",
            "cataly-update.env.old",
            ".cataly-update.env.1.0.tmp",
            "other.env",
        ]
        .map(|name| dir.join(name));
        for _ in 0..2 {
            write_env_file(&file, unit, &env).unwrap();
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            for other in &others {
                std::fs::write(other, "keep").unwrap();
            }
            // An existing file is never replaced.
            let err = write_env_file(&file, unit, &[]).unwrap_err();
            assert!(err.contains("an earlier update may still need it"), "{err}");
            let kept = std::fs::read_to_string(&file).unwrap();
            assert_eq!(read_env_file(&kept).len(), 1);
            clear().await.unwrap();
            assert!(!file.exists());
            for other in &others {
                assert_eq!(std::fs::read_to_string(other).unwrap(), "keep");
            }
            clear().await.unwrap();
        }
        // A same-named file without the exact first line, or one open to others, is not its own.
        let header = "# cataly-update-42.service environment, written by the Cataly hub\n";
        let theirs = [
            ("HTTPS_PROXY=\"x\"\n".to_owned(), 0o600),
            (format!("{header}A=\"x\"\n"), 0o644),
            (format!("{} too\n", header.trim_end()), 0o600),
            (header.trim_end().to_owned(), 0o600),
            (header.replace("-42", "-"), 0o600),
            (header.replace("-42", "-").trim_end().to_owned(), 0o600),
            (String::new(), 0o644),
        ];
        for (text, mode) in theirs.iter().chain(theirs.iter().rev()) {
            std::fs::write(&file, text).unwrap();
            chmod(&file, *mode);
            clear().await.unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), *text);
            std::fs::remove_file(&file).unwrap();
        }
        // Nor is a link to a file of its own, or one in a folder open to others.
        let linked = dir.join("linked.env");
        write_env_file(&linked, unit, &env).unwrap();
        std::os::unix::fs::symlink(&linked, &file).unwrap();
        clear().await.unwrap();
        assert!(file.symlink_metadata().unwrap().is_symlink() && linked.is_file());
        std::fs::remove_file(&file).unwrap();
        write_env_file(&file, unit, &env).unwrap();
        chmod(&dir, 0o750);
        clear().await.unwrap();
        assert!(file.is_file());
        // A removal that fails is told by path alone, and the next start tries again.
        chmod(&dir, 0o700);
        let left = left_unit(&file).unwrap().unwrap();
        assert_eq!(left.unit, unit);
        chmod(&dir, 0o500);
        let err = left.remove(&file).unwrap_err();
        chmod(&dir, 0o700);
        assert!(err.contains(&file.display().to_string()), "{err}");
        assert!(!err.contains("pw@"), "{err}");
        clear().await.unwrap();
        assert!(!file.exists());
    }

    /// An old watcher and the original launcher may race each other and the next update. Even
    /// copying the complete file, including its unit name and permissions, does not confer ownership.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_update_never_unlinks_a_replacement_environment_file() {
        let dir = crate::sys::fs::tests::scratch("update-env-replacement");
        let file = dir.join(ENV_FILE);
        let unit = "cataly-update-42";
        let env = [("HTTPS_PROXY", OsString::from("http://u:secret@p:1"))];
        let original = write_env_file(&file, unit, &env).unwrap();
        let watched = left_unit(&file).unwrap().unwrap();
        let old = dir.join("saved");
        std::fs::rename(&file, &old).unwrap();
        std::fs::copy(&old, &file).unwrap();
        let bytes = std::fs::read(&file).unwrap();
        let spec = Spec {
            argv: &["/bin/sh".into(), "-c".into(), "exit 0".into()],
            cwd: None,
            env: &[],
            timeout: CTL_WAIT,
            kill_grace: KILL_GRACE,
            output_cap: RUN_OUTPUT,
            output: Output::Capture,
        };
        let (done, removed) = run_reading(&spec, &file, original, || false).await;
        assert!(done.unwrap().success());
        assert!(!removed.unwrap_err().contains("secret"));
        assert_eq!(std::fs::read(&file).unwrap(), bytes);

        let lock = dir.join("install.lock");
        let proc = dir.join("proc");
        let _held = lock::acquire(&lock).unwrap();
        join_unit(&proc, unit);
        let units = Units {
            run: "false",
            ctl: "false",
            runtime: &dir,
            lock: Some(&lock),
            proc: &proc,
        };
        assert!(
            clear_left(&file, watched, &units, &[], Duration::ZERO)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&file).unwrap(), bytes);

        let replacement = left_unit(&file).unwrap().unwrap();
        std::fs::write(&file, format!("{}OWNER=mine\n", env_header(unit))).unwrap();
        assert!(replacement.remove(&file).is_err());
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .ends_with("OWNER=mine\n")
        );
    }

    /// An empty file, any part of the hub's first line and any other text may be the user's: no hub
    /// start changes it, and an update that needs its place is refused before it asks for a unit.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_not_proven_to_be_the_hubs_is_kept_and_refuses_the_update() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = crate::sys::fs::tests::scratch("update-env-foreign");
        let (run, ctl) = fake_programs(&dir, Systemd::V249);
        std::fs::write(dir.join("mode"), "ok").unwrap();
        let runtime = dir.join("rt");
        crate::sys::fs::ensure_private_dir(&runtime).unwrap();
        let file = runtime.join(ENV_FILE);
        let env = update_env(true, true, with(&settings_table(Settings::Secrets))).unwrap();
        let units = Units {
            run: &run,
            ctl: &ctl,
            runtime: &runtime,
            lock: None,
            proc: &dir,
        };
        let header = env_header("cataly-update-42");
        let mut texts: Vec<&str> = (0..header.len()).map(|end| &header[..end]).collect();
        texts.extend(["\n", "MY_TOKEN=\"x\"\n", "# my notes"]);
        for text in texts.iter().chain(texts.iter().rev()) {
            let mut out = crate::sys::fs::create_private(&file).unwrap();
            std::io::Write::write_all(&mut out, text.as_bytes()).unwrap();
            let before = std::fs::metadata(&file).unwrap();
            let start = hub_start(&runtime, None, Some("not-found"), Duration::ZERO);
            start.await.unwrap();
            let err = write_env_file(&file, "cataly-update-43", &env).unwrap_err();
            assert!(err.contains("already there and left as it is"), "{err}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), **text);
            let after = std::fs::metadata(&file).unwrap();
            assert_eq!((after.ino(), after.mode()), (before.ino(), before.mode()));
            // Nothing of the refused update's stays beside it either.
            assert_eq!(std::fs::read_dir(&runtime).unwrap().count(), 1, "{text:?}");
            std::fs::remove_file(&file).unwrap();
        }
        std::fs::write(&file, "# my notes").unwrap();
        let log = dir.join("u.log");
        let update = systemd_unit(Path::new("/pkg/cataly"), &log, &env, true, None, &units);
        let (Err(Ended::NotStarted(told)), Ok(())) = update.await else {
            panic!("the update was not refused");
        };
        assert!(told.contains("already there and left as it is"), "{told}");
        assert!(
            !told.contains("reg-tok") && !told.contains("proxy-pw"),
            "{told}"
        );
        assert!(!dir.join("argv").exists(), "a unit was asked for");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "# my notes");
    }

    /// Every install lock state with every answer of the manager, once the watch is over: only the
    /// file's own unit running, or a manager that does not know that unit, lets the file go.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_hub_start_keeps_the_update_env_file_a_running_update_may_need() {
        let dir = crate::sys::fs::tests::scratch("update-env-running");
        let file = dir.join(ENV_FILE);
        let env = update_env(true, true, with(&[("HTTPS_PROXY", "http://u:pw@p:1")])).unwrap();
        let (free, held) = (dir.join("free.lock"), dir.join("held.lock"));
        let broken = dir.join("broken.lock");
        std::os::unix::fs::symlink(dir.join("nowhere"), &broken).unwrap();
        let Ok(lock::LockOutcome::Acquired(_held)) = lock::acquire(&held) else {
            panic!("the install lock could not be taken");
        };
        let mut cases = Vec::new();
        for (lock, holder, own) in [
            (None, None, false),
            (Some(&broken), None, false),
            (Some(&free), None, false),
            (Some(&held), None, false),
            (Some(&held), Some("cataly-update-7"), false),
            (Some(&held), Some("cataly-update-420"), false),
            (Some(&held), Some("cataly-update-42"), true),
        ] {
            for says in [None, Some("loaded"), Some("not-found")] {
                cases.push((lock, holder, own, says));
            }
        }
        for &(lock, holder, own, says) in cases.iter().chain(cases.iter().rev()) {
            let at = format!("{lock:?} {holder:?} {says:?}");
            let _ = std::fs::remove_dir_all(dir.join("proc"));
            if let Some(holder) = holder {
                join_unit(&dir.join("proc"), holder);
            }
            write_env_file(&file, "cataly-update-42", &env).unwrap();
            let lock = lock.map(PathBuf::as_path);
            // Before the watch is over a manager that does not know the unit proves nothing.
            let early = hub_start(&dir, lock, says, Duration::from_hours(1));
            let early = tokio::time::timeout(Duration::from_millis(30), early).await;
            assert_eq!(early.is_ok(), own, "{at}");
            assert_eq!(file.exists(), !own, "{at}");
            if own {
                continue;
            }
            let cleared = hub_start(&dir, lock, says, Duration::ZERO).await;
            let gone = says == Some("not-found");
            assert_eq!(cleared.is_ok(), gone, "{at}");
            assert_eq!(file.exists(), !gone, "{at}");
            if let Err(e) = cleared {
                assert!(e.contains(&format!("{}: kept", file.display())), "{e}");
                assert!(!e.contains("pw@"), "{e}");
                std::fs::remove_file(&file).unwrap();
            }
        }
    }

    /// The hub stops right after it asked for the unit; the manager gets to the request only once
    /// the next hub runs, with the install lock free and the unit not known until then.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_manager_that_reads_late_finds_the_file_after_a_hub_restart() {
        let dir = crate::sys::fs::tests::scratch("update-env-late");
        let (file, lock_path) = (dir.join(ENV_FILE), dir.join("install.lock"));
        let unit = "cataly-update-42";
        let env = update_env(true, true, with(&settings_table(Settings::Secrets))).unwrap();
        write_env_file(&file, unit, &env).unwrap();
        // Two starts in a row: the first hub's watch ends with that hub.
        for _ in 0..2 {
            let hub = hub_start(&dir, Some(&lock_path), Some("not-found"), UPDATE_WAIT);
            let stopped = tokio::time::timeout(START_PROBE * 3, hub).await;
            assert!(stopped.is_err() && file.is_file());
        }
        let manager = async {
            tokio::time::sleep(START_PROBE * 5).await;
            let read = std::fs::read_to_string(&file).expect("the file is still there");
            let Ok(lock::LockOutcome::Acquired(held)) = lock::acquire(&lock_path) else {
                panic!("the hub's watch took the install lock");
            };
            join_unit(&dir.join("proc"), unit);
            (read, held)
        };
        let hub = hub_start(&dir, Some(&lock_path), Some("not-found"), UPDATE_WAIT);
        let (cleared, (read, _held)) = tokio::join!(hub, manager);
        cleared.unwrap();
        assert!(!file.exists());
        let got = read_env_file(&read);
        for name in ["HTTPS_PROXY", "NODE_EXTRA_CA_CERTS", "XDG_CONFIG_HOME"] {
            let want = env.iter().find(|(n, _)| *n == name).unwrap();
            let value = got.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
            assert_eq!(value, want.1.to_str(), "{name}");
        }
    }

    /// Looking for the update's start never refuses the install lock to an update taking it.
    #[cfg(unix)]
    #[test]
    fn looking_for_the_update_never_holds_its_install_lock() {
        let dir = crate::sys::fs::tests::scratch("update-probe-lock");
        let (lock_path, proc) = (dir.join("lock"), dir.join("proc"));
        join_unit(&proc, "cataly-update-42");
        let done = std::sync::atomic::AtomicBool::new(false);
        let order = std::sync::atomic::Ordering::Relaxed;
        std::thread::scope(|threads| {
            for _ in 0..4 {
                threads.spawn(|| {
                    while !done.load(order) {
                        unit_runs(&lock_path, "cataly-update-42", &proc);
                    }
                });
            }
            let taken = (0..500)
                .filter(|_| {
                    matches!(
                        lock::acquire(&lock_path),
                        Ok(lock::LockOutcome::Acquired(_))
                    )
                })
                .count();
            done.store(true, order);
            assert_eq!(taken, 500);
        });
        assert!(unit_runs(&lock_path, "cataly-update-42", &proc));
        assert!(!unit_runs(&lock_path, "cataly-update-4", &proc));
    }
}
