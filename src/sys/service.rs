//! The optional user service (IR req. 40, DESIGN 11.2): a systemd user unit on Linux, a launchd agent
//! on macOS. It runs the hub from the runtime (`sys::install`), whose path every version shares, or
//! from an npm or Bun package's binary, restarts it 5 s after a failure, and is written, enabled,
//! started, stopped and removed only by explicit commands. The service manager is driven through
//! its own command line under the bounded subprocess rules.
//!
//! A service starts with the manager's bare environment, so the definition carries what the hub
//! needs: a PATH holding the folders of the tools it runs, absolute XDG config/state/data homes
//! from the environment at enable or refresh, and an owner-only environment file with the provider
//! keys listed in `[sessions] credentials`. Absolute non-UTF-8 homes are refused. On Linux a
//! shell-only `XDG_CONFIG_HOME` remains unsupported: the shell and user manager must agree on the
//! config home so the manager can find the unit.
//! systemd reads that file itself (`EnvironmentFile=`). On macOS launchd starts Bun, which keeps its
//! process identity while the hub runs. Its child shell reads the file and replaces itself with the
//! hub. Bun forwards signals and returns the hub's exit status to launchd.
//!
//! On Linux the unit also sets three of glibc's malloc settings for the hub. One arena
//! (`MALLOC_ARENA_MAX`): with one arena per thread the hub's freed memory stayed in a dozen arenas
//! and its RSS kept rising while the live heap stayed level (`docs/measurements.md`, "Heap slope").
//! And the two thresholds at their starting values (`MALLOC_MMAP_THRESHOLD_`,
//! `MALLOC_TRIM_THRESHOLD_`), which stops glibc raising them: once it had freed one large buffer (a
//! 15 MB file read by the backup job) it took every later one from the heap and kept it
//! (`docs/measurements.md`, "Memory by allocator"). A build linked against musl, as the releases
//! are, ignores all three. Children never see them: their environment is built from an allow-list
//! (`sys::command`).
//!
//! A stop sends TERM to the hub alone (systemd uses `KillMode=mixed`; on macOS Bun forwards TERM).
//! The hub sets its stopping mark, then ends its sessions, worker links, job runs and stream jobs.
//! The manager kills what remains. With systemd's default the whole control group got TERM at once,
//! so a child could die before the hub knew it was stopping and its exit read as its own.
//! A child OOM is not a hub exit: let the session handle the lost tool or child. If the hub
//! itself dies, `Restart=on-failure` still applies.
//!
//! On Windows the current user's sign-in entry starts a hidden supervisor. Each failure
//! restart rechecks the registration, active release and private credential file.

use std::collections::HashSet;
#[cfg(unix)]
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use super::command::{Exit, Finished, KILL_GRACE, Output, Spec, run};
use super::install::Layout;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{
    ADOPT_ARG, STARTUP_ARG, SUPERVISE_ARG, StartupGuard, adopt_registered, check_activation,
    disable, disable_after_stop, enable, hub_identity, refresh, register_onboarding, restart,
    start_registered, stop, supervise, supervised,
};

/// Orderly restarts are immediate. Repeated crashes slow down but never disable the service.
#[cfg(any(windows, test))]
fn recovery_delay(code: i32, uptime: Duration, retries: &mut u32) -> Option<Duration> {
    use crate::cli::exit;

    if code == i32::from(exit::OK) || code == i32::from(exit::ALREADY_RUNNING) {
        return None;
    }
    if uptime >= Duration::from_mins(1) {
        *retries = 0;
    }
    if code == i32::from(crate::hub::RESTART) {
        return Some(Duration::ZERO);
    }
    let wait = crate::sys::backoff::Backoff::new(Duration::from_secs(5), Duration::from_mins(1))
        .delay_at(*retries);
    *retries = retries.saturating_add(1);
    Some(wait)
}

/// systemd unit name and launchd label.
#[cfg(unix)]
const UNIT: &str = "cataly.service";
#[cfg(unix)]
const LABEL: &str = "dev.cataly.hub";
#[cfg(unix)]
const MANAGER_TIMEOUT: Duration = Duration::from_secs(15);
/// What `launchctl print` exits with for a job that is not loaded ("Could not find service").
#[cfg(unix)]
const LAUNCHD_NOT_LOADED: i32 = 113;
/// How long [`stop`] waits to see the service at rest.
#[cfg(unix)]
const STOP_CONFIRM: Duration = Duration::from_secs(5);
/// What the service manager's command line needs to reach this user's manager: systemd's user
/// instance is found through these, and `systemctl --user` fails without them ("Failed to connect
/// to bus"). Passed to the manager calls only, never to any other child.
#[cfg(unix)]
const SESSION_ENV: [&str; 2] = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];
/// Folders always on the service's PATH, after the tools' own.
#[cfg(unix)]
const BASE_PATH: [&str; 5] = ["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"];
/// The largest environment file read back.
const ENV_FILE_MAX: u64 = 64 * 1024;

/// The service definition file for this user.
#[cfg(unix)]
pub(crate) fn file() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .ok_or("HOME is not set to an absolute path")?;
    Ok(if cfg!(target_os = "macos") {
        home.join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|d| d.is_absolute())
            .unwrap_or_else(|| home.join(".config"))
            .join("systemd/user")
            .join(UNIT)
    })
}

/// What the service runs and with which environment.
pub(crate) struct Unit<'a> {
    /// The command link the hub runs through.
    pub(crate) command: &'a Path,
    /// The PATH the hub gets (see [`path_line`]).
    pub(crate) path: &'a str,
    /// The owner-only environment file with the provider keys.
    pub(crate) env_file: &'a Path,
    #[cfg(windows)]
    pub(crate) credentials: &'a [String],
}

/// The PATH for the service: the given tool folders in order, then [`BASE_PATH`], each once. A
/// folder that cannot stand in a PATH (holding `:`, a quote, a backslash or a control character) is
/// left out.
pub(crate) fn path_line<'a>(dirs: impl IntoIterator<Item = &'a Path>) -> String {
    #[cfg(windows)]
    {
        windows::path_line(dirs)
    }
    #[cfg(unix)]
    {
        let mut seen = HashSet::new();
        let mut parts = Vec::new();
        let fixed = BASE_PATH.iter().map(Path::new);
        for dir in dirs.into_iter().chain(fixed) {
            if let Some(text) = path_part(dir)
                && seen.insert(text)
            {
                parts.push(text);
            }
        }
        parts.join(":")
    }
}

#[cfg(unix)]
fn path_part(dir: &Path) -> Option<&str> {
    let text = dir.to_str()?;
    let unusable = |c: char| matches!(c, ':' | '"' | '\\') || c.is_control();
    (!text.is_empty() && !text.contains(unusable)).then_some(text)
}

/// A value for a systemd unit line: `%` doubled so no specifier is expanded. A `quoted` value sits
/// in double quotes, where systemd also expands C escapes, so its quotes, backslashes and control
/// characters are escaped too.
#[cfg(unix)]
fn systemd_escape(text: &str, quoted: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '%' => out.push_str("%%"),
            '"' | '\\' if quoted => {
                out.push('\\');
                out.push(c);
            }
            '\n' if quoted => out.push_str("\\n"),
            '\r' if quoted => out.push_str("\\r"),
            '\t' if quoted => out.push_str("\\t"),
            c if quoted && c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out
}

/// Append text for an XML 1.0 property list string, preserving carriage returns.
#[cfg(unix)]
fn xml_text(out: &mut String, text: &str, field: &str) -> Result<(), String> {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            '\t' | '\n' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'.. => {
                out.push(c);
            }
            _ => {
                return Err(format!(
                    "{field} contains a character not allowed in a launchd plist"
                ));
            }
        }
    }
    Ok(())
}

/// The unit or agent text for `unit`.
#[cfg(unix)]
pub(crate) fn definition(unit: &Unit<'_>) -> Result<String, String> {
    let bun = if cfg!(target_os = "macos") {
        Some(service_bun(
            std::env::var_os("PATH").as_deref(),
            std::env::var_os("HOME").as_deref().map(Path::new),
            &[Path::new("/opt/homebrew/bin"), Path::new("/usr/local/bin")],
        )?)
    } else {
        None
    };
    definition_with_env(unit, bun.as_deref(), |k| std::env::var_os(k))
}

#[cfg(unix)]
fn service_bun(
    path: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
    system_dirs: &[&Path],
) -> Result<PathBuf, String> {
    // A self-update inherits the old agent's PATH, which may predate the Bun installation.
    let bun = if let Some(bun) = crate::omp::resolve_with_path("bun", path) {
        bun
    } else {
        let user_dir = home
            .filter(|home| home.is_absolute())
            .map(|home| home.join(".bun/bin"));
        let dirs = user_dir
            .as_deref()
            .into_iter()
            .chain(system_dirs.iter().copied());
        dirs.filter(|dir| !dir.as_os_str().as_encoded_bytes().contains(&b':'))
            .find_map(|dir| crate::omp::resolve_with_path("bun", Some(dir.as_os_str())))
            .ok_or(concat!(
                "Bun is required for the macOS service; install Bun, or run ",
                "`cataly service refresh` from a terminal with Bun on PATH"
            ))?
    };
    std::path::absolute(&bun).map_err(|e| format!("Bun path: {e}"))
}

/// Keep Bun alive as the launchd job so macOS attributes headless OMP's privacy checks to Bun.
#[cfg(unix)]
const BUN_LAUNCHER: &str = r#"
const [, envFile, command] = process.argv;
const hub = Bun.spawn([
    "/bin/sh", "-c", 'set -a; if [ -f "$0" ]; then . "$0"; fi; set +a; exec "$1" hub',
    envFile, command,
], { stdin: "inherit", stdout: "inherit", stderr: "inherit" });
for (const signal of ["SIGTERM", "SIGINT", "SIGHUP"]) {
    process.on(signal, () => { if (hub.exitCode === null && hub.signalCode === null) hub.kill(signal); });
}
process.exit(await hub.exited);
"#;

#[cfg(unix)]
fn definition_with_env(
    unit: &Unit<'_>,
    bun: Option<&Path>,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Result<String, String> {
    let xdg = super::xdg_homes(lookup).map(|(name, value)| {
        value
            .into_string()
            .map(|value| (name, value))
            .map_err(|_| format!("{name} is not valid UTF-8; user service paths must be UTF-8"))
    });
    if let Some(bun) = bun {
        let mut text = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n\
  <key>Label</key><string>{LABEL}</string>\n\
  <key>ProgramArguments</key><array><string>"
        );
        xml_text(
            &mut text,
            bun.to_str().ok_or("the Bun path is not valid UTF-8")?,
            "Bun path",
        )?;
        text.push_str("</string><string>--no-env-file</string><string>--eval</string><string>");
        xml_text(&mut text, BUN_LAUNCHER, "Bun launcher")?;
        text.push_str("</string><string>--</string><string>");
        xml_text(
            &mut text,
            &unit.env_file.to_string_lossy(),
            "Service environment file path",
        )?;
        text.push_str("</string><string>");
        xml_text(&mut text, &unit.command.to_string_lossy(), "Cataly path")?;
        text.push_str(
            "</string></array>\n  <key>EnvironmentVariables</key><dict><key>PATH</key><string>",
        );
        xml_text(&mut text, unit.path, "PATH")?;
        if let Some(dir) = bun.parent().and_then(path_part)
            && !unit.path.split(':').any(|entry| entry == dir)
        {
            text.push(':');
            xml_text(&mut text, dir, "Bun directory")?;
        }
        text.push_str("</string>");
        for entry in xdg {
            let (name, value) = entry?;
            let _ = write!(text, "<key>{name}</key><string>");
            xml_text(&mut text, &value, name)?;
            text.push_str("</string>");
        }
        text.push_str(
            "</dict>\n\
  <key>RunAtLoad</key><true/>\n\
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
  <key>ThrottleInterval</key><integer>5</integer>\n\
</dict>\n</plist>\n",
        );
        Ok(text)
    } else {
        let exe = systemd_escape(&unit.command.display().to_string(), false);
        let env_file = systemd_escape(&unit.env_file.display().to_string(), false);
        let path = systemd_escape(unit.path, true);
        let mut text = format!(
            "[Unit]\nDescription=Cataly hub\n\n[Service]\nType=notify\nNotifyAccess=main\n\
Environment=\"PATH={path}\"\nEnvironment=\"MALLOC_ARENA_MAX=1\"\n\
Environment=\"MALLOC_MMAP_THRESHOLD_=131072\"\nEnvironment=\"MALLOC_TRIM_THRESHOLD_=131072\"\n"
        );
        for entry in xdg {
            let (name, value) = entry?;
            let _ = writeln!(
                text,
                "Environment=\"{name}={}\"",
                systemd_escape(&value, true)
            );
        }
        let _ = write!(
            text,
            "EnvironmentFile=-{env_file}\n\
ExecStart={exe} hub\nKillMode=mixed\nOOMPolicy=continue\nRestart=on-failure\nRestartSec=5\nWatchdogSec=30\n\n\
[Install]\nWantedBy=default.target\n"
        );
        Ok(text)
    }
}

/// What became of the environment file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EnvFile {
    /// The file was written by this call (it never replaces one that exists).
    pub(crate) created: bool,
    /// Listed credentials the file does not set.
    pub(crate) missing: Vec<String>,
}

/// Whether a value can stand unquoted in a line both systemd and `sh` read the same way.
fn plain_value(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '-' | '.' | '/' | '+' | '=' | ':' | '@' | ',')
        })
}

/// The names an environment file sets (`NAME=value` lines; comments and blanks skipped).
fn names_set(text: &str) -> HashSet<&str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('=').map(|(name, _)| name.trim()))
        .filter(|n| !n.is_empty())
        .collect()
}

/// Makes sure the owner-only environment file exists. A new one gets each listed credential whose
/// value `lookup` finds (and that needs no quoting), the rest as commented lines to fill in. An
/// existing file is never changed; the result lists what it lacks.
pub(crate) fn env_file(
    path: &Path,
    credentials: &[String],
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<EnvFile, String> {
    if let Some(dir) = path.parent() {
        super::fs::ensure_private_dir(dir).map_err(|e| e.to_string())?;
    }
    if let Some(bytes) = super::fs::read_private(path, ENV_FILE_MAX).map_err(|e| e.to_string())? {
        let text = String::from_utf8_lossy(&bytes);
        let set = names_set(&text);
        let missing = credentials
            .iter()
            .filter(|n| !set.contains(n.as_str()))
            .cloned()
            .collect();
        return Ok(EnvFile {
            created: false,
            missing,
        });
    }
    #[cfg(unix)]
    let mut text = String::from(
        "# Provider keys for the Cataly service: one NAME=value line each, no quotes or spaces.\n\
         # The systemd unit reads this file (EnvironmentFile=); the launchd agent reads it with /bin/sh\n\
         # before it starts the hub. Only the names in [sessions] credentials reach OMP.\n\
         # Keep it mode 600. Restart the service after a change.\n",
    );
    #[cfg(windows)]
    let mut text = String::from(
        "# Provider keys for Cataly at Windows sign-in: one NAME=value line each, no quotes or spaces.\n\
         # Keep this file private. Only names in [sessions] credentials are read.\n",
    );
    let mut missing = Vec::new();
    for name in credentials {
        if let Some(value) = lookup(name).filter(|v| plain_value(v)) {
            let _ = writeln!(text, "{name}={value}");
        } else {
            let _ = writeln!(text, "# {name}=");
            missing.push(name.clone());
        }
    }
    super::fs::create_atomic(path, text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(EnvFile {
        created: true,
        missing,
    })
}

/// The service manager's command line and the session variables it needs.
#[cfg(unix)]
pub(crate) struct Manager {
    program: String,
    env: Vec<(&'static str, String)>,
}

#[cfg(unix)]
impl Manager {
    /// `systemctl` or `launchctl`, with this process's [`SESSION_ENV`] values.
    pub(crate) fn of_session() -> Self {
        let program = if cfg!(target_os = "macos") {
            "launchctl"
        } else {
            "systemctl"
        };
        Self::new(program, |k| std::env::var(k).ok())
    }

    /// `program` with the [`SESSION_ENV`] values `lookup` finds.
    pub(crate) fn new(program: &str, lookup: impl Fn(&str) -> Option<String>) -> Self {
        let env = SESSION_ENV
            .iter()
            .filter_map(|k| lookup(k).filter(|v| !v.is_empty()).map(|v| (*k, v)))
            .collect();
        Self {
            program: program.to_string(),
            env,
        }
    }

    async fn call(&self, args: &[&str]) -> Result<(), String> {
        let done = self.finish(args).await?;
        if done.success() {
            return Ok(());
        }
        Err(self.failure(args, &done))
    }

    /// Runs the manager with `args` to its end, whatever its exit status.
    async fn finish(&self, args: &[&str]) -> Result<Finished, String> {
        let mut command = vec![self.program.clone()];
        command.extend(args.iter().map(ToString::to_string));
        let env: Vec<(&str, &str)> = self.env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        run(&Spec {
            argv: &command,
            cwd: None,
            env: &env,
            timeout: MANAGER_TIMEOUT,
            kill_grace: KILL_GRACE,
            output_cap: 64 * 1024,
            output: Output::Capture,
        })
        .await
        .map_err(|e| e.to_string())
    }

    /// What a manager call that did not succeed said.
    fn failure(&self, args: &[&str], done: &Finished) -> String {
        let said = String::from_utf8_lossy(&done.stderr);
        let mut message = format!(
            "`{} {}` failed: {}",
            self.program,
            args.join(" "),
            said.lines().next().unwrap_or("no message")
        );
        if !cfg!(target_os = "macos") && self.env.is_empty() {
            message.push_str("; XDG_RUNTIME_DIR is not set, run this from your own login session");
        }
        message
    }

    /// launchd's printed job state is not a stable format. Only the exit status tells us
    /// whether a bootstrap can take the label.
    async fn unloaded(&self, target: &str) -> Result<bool, String> {
        let args = ["print", target];
        let done = self.finish(&args).await?;
        match done.exit {
            _ if done.success() => Ok(false),
            Exit::Code(LAUNCHD_NOT_LOADED) => Ok(true),
            _ => Err(self.failure(&args, &done)),
        }
    }

    async fn unload(&self, wait: Duration) -> Result<(), String> {
        let target = format!("{}/{LABEL}", gui_domain());
        let asked = self.call(&["bootout", &target]).await;
        confirm_stop(asked, wait, async || self.unloaded(&target).await).await
    }

    /// Without `-k`, launchd starts an idle agent and leaves a running hub alone.
    async fn kickstart(&self, target: &str) -> Result<(), String> {
        self.call(&["kickstart", target]).await
    }

    /// systemd calls a unit waiting for its automatic restart `activating` and names a queued job.
    async fn at_rest(&self) -> Result<bool, String> {
        let args = [
            "--user",
            "show",
            "--property=ActiveState",
            "--property=Job",
            UNIT,
        ];
        let done = self.finish(&args).await?;
        if !done.success() {
            return Err(self.failure(&args, &done));
        }
        let said = String::from_utf8_lossy(&done.stdout);
        let queued = said
            .lines()
            .filter_map(|l| l.strip_prefix("Job="))
            .any(|job| !matches!(job, "" | "0"));
        let ended = said
            .lines()
            .any(|l| matches!(l, "ActiveState=inactive" | "ActiveState=failed"));
        Ok(ended && !queued)
    }

    /// The manager's arguments, `--user` first for systemd.
    async fn user(&self, args: &[&str]) -> Result<(), String> {
        if cfg!(target_os = "macos") {
            self.call(args).await
        } else {
            let mut all = vec!["--user"];
            all.extend_from_slice(args);
            self.call(&all).await
        }
    }
}

#[cfg(unix)]
fn gui_domain() -> String {
    format!("gui/{}", super::own_uid())
}

/// The definition file of the service Cataly created, from its marker; `None` when it created none.
/// See [`recorded`] for a shell whose environment gives another file.
#[cfg(unix)]
pub(crate) fn created(layout: &Layout) -> Result<Option<PathBuf>, String> {
    recorded(&layout.service_marker(), &file()?)
}

/// The marker holds the file [`enable`] wrote; one naming another file than
/// `path` is refused. That is a shell with another `HOME` (on Linux, or `XDG_CONFIG_HOME`) than the
/// one that created the service: the manager runs the service from the recorded file under the same
/// label, and a definition written from here would carry this shell's config and state homes.
#[cfg(unix)]
fn recorded(marker: &Path, path: &Path) -> Result<Option<PathBuf>, String> {
    let text = match std::fs::read_to_string(marker) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", marker.display())),
    };
    let named = Path::new(&text);
    if named == path
        || (named.is_absolute()
            && super::fs::canonical_file(named)
                .is_ok_and(|a| super::fs::canonical_file(path).is_ok_and(|b| a == b)))
    {
        // Atomic replacement must update the recorded file, not replace a symlink to it.
        return Ok(Some(PathBuf::from(text)));
    }
    let homes = if cfg!(target_os = "macos") {
        "HOME gives"
    } else {
        "HOME and XDG_CONFIG_HOME give"
    };
    Err(format!(
        "the service Cataly created is defined in {text}, but this shell's {homes} {}; run this \
         from the login that created the service",
        path.display()
    ))
}

/// Check before setup or `service enable` changes the config, keys or runtime.
#[cfg(unix)]
pub(crate) fn check_enable(layout: &Layout) -> Result<(), String> {
    enable_target(&layout.service_marker(), &file()?).map(drop)
}

#[cfg(unix)]
fn enable_target(marker: &Path, path: &Path) -> Result<Option<PathBuf>, String> {
    if let Some(owned) = recorded(marker, path)? {
        return Ok(Some(owned));
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => Err(format!(
            "{} exists and was not written by Cataly; move it away first",
            path.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Writes the definition, enables and starts it, and records that Cataly created it.
#[cfg(unix)]
pub(crate) async fn enable(layout: &Layout, unit: &Unit<'_>) -> Result<PathBuf, String> {
    let path = file()?;
    install(
        &path,
        &layout.service_marker(),
        unit,
        &Manager::of_session(),
    )
    .await?;
    Ok(path)
}

/// [`enable`] at an explicit file, marker and manager.
#[cfg(unix)]
async fn install(
    path: &Path,
    marker: &Path,
    unit: &Unit<'_>,
    manager: &Manager,
) -> Result<(), String> {
    if let Some(owned) = enable_target(marker, path)? {
        return replace(&owned, unit, manager, true).await;
    }
    let name = path.to_str().ok_or("the service path is not valid UTF-8")?;
    write_definition(path, unit, true)?;
    if let Err(e) = super::fs::create_atomic(marker, name.as_bytes()) {
        restore(path, None).map_err(|remove| format!("{e}; {remove}"))?;
        return Err(e.to_string());
    }
    if cfg!(target_os = "macos") {
        manager.call(&["bootstrap", &gui_domain(), name]).await
    } else {
        manager.user(&["daemon-reload"]).await?;
        manager.user(&["enable", "--now", UNIT]).await
    }
}

#[cfg(unix)]
fn write_definition(path: &Path, unit: &Unit<'_>, new: bool) -> Result<(), String> {
    let text = definition(unit)?;
    let dir = path.parent().ok_or("the service file has no folder")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if new {
        super::fs::create_atomic(path, text.as_bytes())
    } else {
        super::fs::write_atomic(path, text.as_bytes())
    }
    .map_err(|e| e.to_string())
}

/// Rewrites the service Cataly created with `unit` and has the manager read it again, so the next
/// start runs this version's definition (update and rollback). `None` when Cataly created none.
#[cfg(unix)]
pub(crate) async fn refresh(layout: &Layout, unit: &Unit<'_>) -> Result<Option<PathBuf>, String> {
    let path = file()?;
    let marker = layout.service_marker();
    let done = rewrite(&path, &marker, unit, &Manager::of_session()).await?;
    Ok(done.then_some(path))
}

/// [`refresh`] at an explicit file, marker and manager; `false` when there is no marker.
#[cfg(unix)]
async fn rewrite(
    path: &Path,
    marker: &Path,
    unit: &Unit<'_>,
    manager: &Manager,
) -> Result<bool, String> {
    let Some(owned) = recorded(marker, path)? else {
        return Ok(false);
    };
    replace(&owned, unit, manager, false).await?;
    Ok(true)
}

#[cfg(unix)]
fn rewrite_definition(path: &Path, unit: &Unit<'_>) -> Result<Option<Vec<u8>>, String> {
    let previous = match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    write_definition(path, unit, previous.is_none())?;
    Ok(previous)
}

#[cfg(unix)]
fn restore(path: &Path, previous: Option<&[u8]>) -> Result<(), String> {
    match previous {
        Some(bytes) => super::fs::write_atomic(path, bytes).map_err(|e| e.to_string()),
        None => std::fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display())),
    }
}

#[cfg(unix)]
async fn replace(
    path: &Path,
    unit: &Unit<'_>,
    manager: &Manager,
    enable: bool,
) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        return if enable {
            reenable_agent(path, unit, manager).await
        } else {
            replace_agent(path, unit, manager, STOP_CONFIRM).await
        };
    }
    let previous = rewrite_definition(path, unit)?;
    // A failed reload leaves the old unit loaded. If enable failed after a successful reload,
    // have systemd read the restored unit too.
    let reload = manager.user(&["daemon-reload"]).await;
    let loaded = reload.is_ok();
    let result = if loaded && enable {
        manager.user(&["enable", "--now", UNIT]).await
    } else {
        reload
    };
    if let Err(e) = result {
        restore(path, previous.as_deref())
            .map_err(|why| format!("{e}; could not restore the previous definition: {why}"))?;
        if loaded {
            manager
                .user(&["daemon-reload"])
                .await
                .map_err(|why| format!("{e}; could not reload the previous definition: {why}"))?;
        }
        return Err(e);
    }
    Ok(())
}

/// Unlike refresh, enable has not stopped the hub. A loaded agent keeps its current definition
/// until the next bootstrap; only an unloaded agent needs to be bootstrapped now.
#[cfg(unix)]
async fn reenable_agent(path: &Path, unit: &Unit<'_>, manager: &Manager) -> Result<(), String> {
    let target = format!("{}/{LABEL}", gui_domain());
    let unloaded = manager.unloaded(&target).await?;
    let previous = rewrite_definition(path, unit)?;
    if unloaded {
        return bootstrap_agent(path, manager, previous.as_deref()).await;
    }
    if let Err(e) = manager.kickstart(&target).await {
        restore(path, previous.as_deref())
            .map_err(|why| format!("{e}; could not restore the previous definition: {why}"))?;
        return Err(e);
    }
    Ok(())
}

/// Writes the agent for `unit` at `path` and has launchd load it in place of the loaded one.
/// launchd reads a plist only when it is bootstrapped, so the job is booted out first (the hub is
/// stopped at this point), and bootstrapped only once launchd no longer has it, waiting up to
/// `wait`: `bootout` can return before launchd has torn the job down, and a bootstrap of the same
/// label then collides with it. A job still loaded keeps running from the previous definition,
/// which goes back on disk. When the new plist is not bootstrapped, the previous one goes back and
/// is bootstrapped again, so a refresh does not end with the job removed.
#[cfg(unix)]
async fn replace_agent(
    path: &Path,
    unit: &Unit<'_>,
    manager: &Manager,
    wait: Duration,
) -> Result<(), String> {
    let previous = rewrite_definition(path, unit)?;
    if let Err(loaded) = manager.unload(wait).await {
        let restored = restore(path, previous.as_deref());
        return Err(match restored {
            Ok(()) => format!(
                "the loaded service was not unloaded ({loaded}); the new definition was not \
                 loaded and the previous one is back"
            ),
            Err(again) => format!(
                "the loaded service was not unloaded ({loaded}) and the previous definition was \
                 not put back ({again})"
            ),
        });
    }
    bootstrap_agent(path, manager, previous.as_deref()).await
}

#[cfg(unix)]
async fn bootstrap_agent(
    path: &Path,
    manager: &Manager,
    previous: Option<&[u8]>,
) -> Result<(), String> {
    let domain = gui_domain();
    let plist = path.display().to_string();
    let Err(failed) = manager.call(&["bootstrap", &domain, &plist]).await else {
        return Ok(());
    };
    let manual = format!("load it with `launchctl bootstrap {domain} {plist}`");
    let Some(previous) = previous else {
        return Err(format!(
            "the new service definition was not loaded ({failed}); the service is not loaded, {manual}"
        ));
    };
    let restored = match super::fs::write_atomic(path, previous) {
        Ok(()) => manager.call(&["bootstrap", &domain, &plist]).await,
        Err(e) => Err(e.to_string()),
    };
    Err(match restored {
        Ok(()) => format!(
            "the new service definition was not loaded ({failed}); the previous one is back and loaded"
        ),
        Err(again) => format!(
            "the new service definition was not loaded ({failed}) and the previous one was not loaded \
             again ({again}); the service is not loaded, {manual}"
        ),
    })
}

/// Stops, disables and removes the service Cataly created; anything else is left alone.
#[cfg(unix)]
pub(crate) async fn disable(layout: &Layout) -> Result<Option<PathBuf>, String> {
    let Some(path) = created(layout)? else {
        return Ok(None);
    };
    let manager = Manager::of_session();
    if cfg!(target_os = "macos") {
        manager.unload(STOP_CONFIRM).await?;
    } else {
        manager.user(&["disable", "--now", UNIT]).await?;
    }
    if let Err(e) = std::fs::remove_file(&path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(format!("{}: {e}", path.display()));
    }
    if !cfg!(target_os = "macos") {
        manager.user(&["daemon-reload"]).await?;
    }
    std::fs::remove_file(layout.service_marker()).map_err(|e| e.to_string())?;
    Ok(Some(path))
}

/// Starts the hub through the service Cataly created (used by the restart option).
#[cfg(unix)]
pub(crate) async fn start() -> Result<(), String> {
    start_with(&Manager::of_session()).await
}

#[cfg(unix)]
async fn start_with(manager: &Manager) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        let target = format!("{}/{LABEL}", gui_domain());
        manager.kickstart(&target).await
    } else {
        manager.user(&["start", UNIT]).await
    }
}

/// Stops the service Cataly created and returns once the manager has it at rest, so a restart it had
/// scheduled for a hub that failed (5 s later) does not come. Its registration and definition
/// stay. Only launchd's `bootout` drops such a restart: it unloads the agent from this login, and
/// [`refresh`] loads it again. A stop that cannot be confirmed is an error; without the service
/// there is nothing to stop.
#[cfg(unix)]
pub(crate) async fn stop(layout: &Layout) -> Result<(), String> {
    if created(layout)?.is_none() {
        return Ok(());
    }
    stop_with(&Manager::of_session(), STOP_CONFIRM).await
}

/// [`stop`] with an explicit manager and wait. The state decides: a stop that failed on a service
/// already at rest is no failure.
#[cfg(unix)]
async fn stop_with(manager: &Manager, wait: Duration) -> Result<(), String> {
    if cfg!(target_os = "macos") {
        return manager.unload(wait).await;
    }
    let asked = manager.user(&["stop", UNIT]).await;
    confirm_stop(asked, wait, async || manager.at_rest().await).await
}

#[cfg(unix)]
async fn confirm_stop(
    asked: Result<(), String>,
    wait: Duration,
    at_rest: impl AsyncFn() -> Result<bool, String>,
) -> Result<(), String> {
    let deadline = Instant::now() + wait;
    let why: String = loop {
        match at_rest().await {
            Ok(true) => return Ok(()),
            Ok(false) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok(false) => break "the service manager still runs it or will start it again".into(),
            Err(e) => break e,
        }
    };
    Err(asked.err().unwrap_or(why))
}

/// The command that starts the hub again once it was stopped for good: through the service Cataly
/// created, which on macOS a [`stop`] left unloaded, else in the owner's terminal.
pub(crate) fn start_hint(layout: &Layout) -> &'static str {
    if cfg!(windows) || !layout.service_marker().exists() {
        "cataly hub"
    } else if cfg!(target_os = "macos") {
        "cataly service refresh"
    } else {
        "systemctl --user start cataly.service"
    }
}

/// Has the service manager that runs this hub restart it (the owner's `hub.restart`) as it
/// restarts any service: TERM, which the hub takes as its orderly stop, then a start as [`start`]
/// does. `None` when no service manager runs this hub.
#[cfg(unix)]
pub(crate) async fn restart() -> Option<Result<(), String>> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    restart_with(&Manager::of_session(), |k| std::env::var(k).ok(), &cgroup).await
}

/// [`restart`] with an explicit manager, environment and `/proc/self/cgroup` text.
#[cfg(unix)]
async fn restart_with(
    manager: &Manager,
    env: impl Fn(&str) -> Option<String>,
    cgroup: &str,
) -> Option<Result<(), String>> {
    if cfg!(target_os = "macos") {
        // launchd names its job in the job's environment; the hub's children never get it.
        if env("XPC_SERVICE_NAME")? != LABEL {
            return None;
        }
        let target = format!("{}/{LABEL}", gui_domain());
        return Some(manager.user(&["kickstart", "-k", &target]).await);
    }
    // systemd gives `NOTIFY_SOCKET` to the main process of a notify service (the hub's children
    // never get it), and names that process in `SYSTEMD_EXEC_PID` from version 248 on. The unit
    // is the last part of the hub's control group. `--no-block`: the restart's stop ends the hub.
    env("NOTIFY_SOCKET")?;
    let pid = std::process::id().to_string();
    if env("SYSTEMD_EXEC_PID").is_some_and(|p| p != pid) {
        return None;
    }
    Some(match own_unit(cgroup) {
        Some(unit) => manager.user(&["restart", "--no-block", unit]).await,
        None => Err("this hub's service unit is not in /proc/self/cgroup".into()),
    })
}

/// The service unit in a `/proc/<pid>/cgroup` text: the last part of the unified (`0::`) or
/// systemd (`name=systemd`) hierarchy's path, when that is a `.service`.
#[cfg(unix)]
fn own_unit(cgroup: &str) -> Option<&str> {
    cgroup.lines().find_map(|line| {
        let mut parts = line.splitn(3, ':');
        let (_, controllers, path) = (parts.next()?, parts.next()?, parts.next()?);
        matches!(controllers, "" | "name=systemd")
            .then_some(path)?
            .rsplit('/')
            .next()
            .filter(|unit| unit.ends_with(".service"))
    })
}

#[cfg(test)]
mod recovery_tests {
    use super::{Duration, recovery_delay};
    use crate::cli::exit;

    #[test]
    fn windows_recovery_distinguishes_shutdown_conflict_restart_and_failure() {
        for status in [exit::OK, exit::ALREADY_RUNNING] {
            assert_eq!(
                recovery_delay(i32::from(status), Duration::ZERO, &mut 0),
                None
            );
        }
        let mut attempts = 0;
        for (code, seconds) in [
            (i32::from(exit::INTERNAL), 5),
            (101, 10),
            (0xc000_0005_u32.cast_signed(), 20),
            (101, 40),
            (101, 60),
            (101, 60),
        ] {
            assert_eq!(
                recovery_delay(code, Duration::ZERO, &mut attempts),
                Some(Duration::from_secs(seconds))
            );
            assert_eq!(
                recovery_delay(
                    i32::from(crate::hub::RESTART),
                    Duration::ZERO,
                    &mut attempts
                ),
                Some(Duration::ZERO)
            );
        }
        assert_eq!(
            recovery_delay(1, Duration::from_mins(1), &mut attempts),
            Some(Duration::from_secs(5))
        );
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::super::fs::tests::{make_executable, scratch};
    use super::*;

    const TEST_BUN: &str = "/h/My tools/a&b/bun";

    fn unit<'a>(path: &'a str, env_file: &'a Path) -> Unit<'a> {
        Unit {
            command: Path::new("/h/.local/bin/cataly"),
            path,
            env_file,
        }
    }

    #[test]
    fn definition_restarts_after_failure_with_path_and_keys() {
        let line = path_line([Path::new("/h/.bun/bin"), Path::new("/opt/homebrew/bin")]);
        let env_file = Path::new("/h/.config/cataly/secrets/service.env");
        let bun = cfg!(target_os = "macos").then(|| Path::new("/h/.bun/bin/bun"));
        let text = definition_with_env(&unit(&line, env_file), bun, |_| None).unwrap();
        if cfg!(target_os = "macos") {
            assert!(text.contains(
                "<string>/h/.config/cataly/secrets/service.env</string><string>/h/.local/bin/cataly</string></array>"
            ));
            assert!(text.contains(
                "<key>ProgramArguments</key><array><string>/h/.bun/bin/bun</string><string>--no-env-file</string>"
            ));
            assert!(text.contains(
                "<key>PATH</key><string>/h/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>"
            ));
            assert!(text.contains("<key>SuccessfulExit</key><false/>"));
            assert!(text.contains("<integer>5</integer>"));
        } else {
            assert!(text.contains("ExecStart=/h/.local/bin/cataly hub\nKillMode=mixed\n"));
            assert!(text.contains("\nOOMPolicy=continue\n"));
            assert!(text.contains("Restart=on-failure\nRestartSec=5"));
            assert!(text.contains(
                "Environment=\"PATH=/h/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin\"\n"
            ));
            assert!(text.contains("EnvironmentFile=-/h/.config/cataly/secrets/service.env\n"));
            assert!(text.contains(
                "Environment=\"MALLOC_ARENA_MAX=1\"\nEnvironment=\"MALLOC_MMAP_THRESHOLD_=131072\"\n\
                 Environment=\"MALLOC_TRIM_THRESHOLD_=131072\"\n"
            ));
        }
    }

    #[test]
    fn both_definitions_escape_their_values() {
        let env_file = Path::new("/h/100%/a&b");
        let text = definition(&unit("/x%y", env_file)).unwrap();
        if cfg!(target_os = "macos") {
            assert!(text.contains("<string>/h/100%/a&amp;b</string>"));
        } else {
            assert!(text.contains("EnvironmentFile=-/h/100%%/a&b\n"));
            assert!(text.contains("Environment=\"PATH=/x%%y\"\n"));
        }
    }

    #[test]
    fn systemd_definition_keeps_absolute_xdg_homes() {
        check_absolute_xdg_homes(false);
    }

    #[test]
    fn launchd_definition_keeps_absolute_xdg_homes() {
        check_absolute_xdg_homes(true);
    }

    fn check_absolute_xdg_homes(macos: bool) {
        let vars = [
            ("XDG_CONFIG_HOME", "/h/config home"),
            ("XDG_STATE_HOME", "/h/state"),
            ("XDG_DATA_HOME", "/h/data"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
            ("SECRET", "do-not-copy"),
        ];
        let text = definition_with_env(
            &unit("/bin", Path::new("/h/service.env")),
            macos.then(|| Path::new(TEST_BUN)),
            |name| {
                vars.iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).into())
            },
        )
        .unwrap();
        for (name, value) in &vars[..3] {
            let expected = if macos {
                format!("<key>{name}</key><string>{value}</string>")
            } else {
                format!("Environment=\"{name}={value}\"\n")
            };
            assert!(text.contains(&expected), "missing {expected:?} in {text}");
        }
        assert!(!text.contains("XDG_RUNTIME_DIR"));
        assert!(!text.contains("DBUS_SESSION_BUS_ADDRESS"));
        assert!(!text.contains("SECRET"));
    }

    #[test]
    fn definition_ignores_unset_empty_and_relative_xdg_homes() {
        for macos in [false, true] {
            for value in [None, Some(""), Some("relative"), Some("~/config")] {
                let text = definition_with_env(
                    &unit("/bin", Path::new("/h/service.env")),
                    macos.then(|| Path::new(TEST_BUN)),
                    |_| value.map(OsString::from),
                )
                .unwrap();
                assert!(!text.contains("XDG_"), "{text}");
            }
        }
    }

    #[test]
    fn definition_refuses_non_utf8_xdg_homes() {
        use std::os::unix::ffi::OsStringExt as _;

        let unit = unit("/bin", Path::new("/h/service.env"));
        for macos in [false, true] {
            for name in ["XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME"] {
                let error = definition_with_env(&unit, macos.then(|| Path::new(TEST_BUN)), |key| {
                    (key == name).then(|| OsString::from_vec(b"/h/invalid-\xff".to_vec()))
                })
                .unwrap_err();
                assert!(error.contains(name) && error.contains("UTF-8"), "{error}");
            }
        }
    }

    #[test]
    fn definition_escapes_xdg_homes_for_both_managers() {
        let unit = unit("/bin", Path::new("/h/service.env"));
        let lookup =
            |name: &str| (name == "XDG_STATE_HOME").then(|| "/h/100%/a&b<\"q\">\\x\n\t".into());
        let systemd = definition_with_env(&unit, None, lookup).unwrap();
        assert!(
            systemd.contains("Environment=\"XDG_STATE_HOME=/h/100%%/a&b<\\\"q\\\">\\\\x\\n\\t\"\n"),
            "{systemd}"
        );
        let launchd = definition_with_env(&unit, Some(Path::new(TEST_BUN)), lookup).unwrap();
        assert!(
            launchd.contains("<string>/h/My tools/a&amp;b/bun</string>"),
            "{launchd}"
        );
        assert!(launchd.contains(
            "<key>XDG_STATE_HOME</key><string>/h/100%/a&amp;b&lt;&quot;q&quot;&gt;\\x\n\t</string>"
        ), "{launchd}");
    }

    #[test]
    fn the_macos_service_requires_an_executable_bun() {
        let dir = scratch("service-no-bun");
        let user_bin = dir.join(".bun/bin");
        std::fs::create_dir_all(&user_bin).unwrap();
        std::fs::write(user_bin.join("bun"), b"not executable").unwrap();
        let error = service_bun(None, Some(&dir), &[]).unwrap_err();
        assert!(error.contains("Bun is required"), "{error}");
    }

    #[test]
    fn launchd_finds_bun_installed_after_the_old_agent() {
        let dir = scratch("service-legacy-path");
        let user_tools = dir.join(".bun/bin");
        let brew_tools = dir.join("homebrew/bin");
        let original_tools = dir.join("old path");
        for tools in [&user_tools, &brew_tools, &original_tools] {
            std::fs::create_dir_all(tools).unwrap();
        }
        let legacy_path = Some(original_tools.as_os_str());
        let homebrew = &[brew_tools.as_path()];
        let homebrew_bun = brew_tools.join("bun");
        let user_bun = user_tools.join("bun");
        let path_bun = original_tools.join("bun");
        for (candidate, home) in [
            (&homebrew_bun, Path::new("relative")),
            (&user_bun, &*dir),
            (&path_bun, &*dir),
        ] {
            std::fs::write(candidate, b"").unwrap();
            make_executable(candidate);
            assert_eq!(
                service_bun(legacy_path, Some(home), homebrew).unwrap(),
                *candidate
            );
        }

        let path = original_tools.to_str().unwrap();
        let unit = unit(path, Path::new("/h/service.env"));
        let text = definition_with_env(&unit, Some(&user_bun), |_| None).unwrap();
        assert!(text.contains(&format!("<array><string>{}</string>", user_bun.display())));
        assert!(text.contains(&format!(
            "<key>PATH</key><string>{path}:{}</string>",
            user_tools.display()
        )));
    }

    #[test]
    fn launchd_refuses_bun_paths_that_would_make_an_invalid_plist() {
        let unit = unit("/bin", Path::new("/h/service.env"));
        for bun in ["/h/invalid\u{1}/bun", "/h/invalid\u{ffff}/bun"] {
            let error = definition_with_env(&unit, Some(Path::new(bun)), |_| None).unwrap_err();
            assert!(error.starts_with("Bun path"), "{error}");
        }
        let text = definition_with_env(&unit, Some(Path::new("/h/a\rb/bun")), |_| None).unwrap();
        assert!(text.contains("<array><string>/h/a&#13;b/bun</string>"));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn the_launchd_command_passes_credentials_signals_and_exit_status() {
        use tokio::io::{AsyncBufReadExt as _, BufReader};

        let dir = scratch("service-bun");
        let command = dir.join("hub & service");
        let env_file = dir.join("private keys");
        let plist = dir.join("service.plist");
        std::fs::write(&env_file, "PROBE_KEY='two words'\n").unwrap();
        std::fs::write(dir.join(".env"), "UNEXPECTED=read\n").unwrap();
        std::fs::write(
            &command,
            "#!/bin/sh\n\
             printf '%s\\n' \"$1:$PROBE_KEY:${UNEXPECTED-unset}\"\n\
             if [ -z \"$WAIT\" ]; then exit 42; fi\n\
             trap 'echo reloaded' HUP\n\
             trap 'echo stopped; exit 0' TERM\n\
             echo listening\n\
             tries=0\n\
             while [ \"$tries\" -lt 60 ]; do\n\
               /bin/sleep 0.1\n\
               tries=$((tries + 1))\n\
             done\n\
             exit 1\n",
        )
        .unwrap();
        make_executable(&command);
        let unit = Unit {
            command: &command,
            path: "/usr/bin:/bin",
            env_file: &env_file,
        };
        std::fs::write(&plist, definition(&unit).unwrap()).unwrap();
        let args = std::process::Command::new("/usr/bin/plutil")
            .args(["-extract", "ProgramArguments", "json", "-o", "-"])
            .arg(plist)
            .output()
            .unwrap();
        assert!(args.status.success(), "{args:?}");
        let args: Vec<String> = serde_json::from_slice(&args.stdout).unwrap();
        let (bun, args) = args.split_first().unwrap();
        let mut launch = tokio::process::Command::new(bun);
        launch
            .args(args)
            .current_dir(&*dir)
            .env_clear()
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);

        let failed = launch.output().await.unwrap();
        assert_eq!(failed.status.code(), Some(42));
        assert_eq!(failed.stdout, b"hub:two words:unset\n");

        let mut child = launch.env("WAIT", "1").spawn().unwrap();
        let pid =
            rustix::process::Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap()).unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        tokio::time::timeout(Duration::from_secs(5), async {
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                "hub:two words:unset"
            );
            assert_eq!(lines.next_line().await.unwrap().unwrap(), "listening");
            rustix::process::kill_process(pid, rustix::process::Signal::HUP).unwrap();
            assert_eq!(lines.next_line().await.unwrap().unwrap(), "reloaded");
            rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
            assert_eq!(lines.next_line().await.unwrap().unwrap(), "stopped");
            assert!(child.wait().await.unwrap().success());
        })
        .await
        .unwrap();
    }

    #[test]
    fn path_line_keeps_order_drops_repeats_and_unusable_folders() {
        let dirs = [
            Path::new("/a"),
            Path::new("/usr/bin"),
            Path::new("/a"),
            Path::new("/b:c"),
            Path::new("/q\"x"),
        ];
        assert_eq!(
            path_line(dirs),
            "/a:/usr/bin:/usr/local/bin:/bin:/usr/sbin:/sbin"
        );
    }

    #[test]
    fn env_file_is_owner_only_written_once_and_reports_what_it_lacks() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("service-env");
        let path = dir.join("secrets/service.env");
        let names = vec![
            "ANTHROPIC_API_KEY".to_string(),
            "OPENAI_API_KEY".to_string(),
            "ODD_KEY".to_string(),
        ];
        let lookup = |k: &str| match k {
            "ANTHROPIC_API_KEY" => Some("sk-ant-1".to_string()),
            "ODD_KEY" => Some("has space".to_string()),
            _ => None,
        };
        let first = env_file(&path, &names, lookup).unwrap();
        assert_eq!(
            first,
            EnvFile {
                created: true,
                missing: vec!["OPENAI_API_KEY".into(), "ODD_KEY".into()],
            }
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\nANTHROPIC_API_KEY=sk-ant-1\n"), "{text}");
        assert!(text.contains("\n# OPENAI_API_KEY=\n"), "{text}");
        assert!(!text.contains("has space"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let dir_mode = std::fs::metadata(dir.join("secrets"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);

        // An existing file is left as the owner wrote it.
        std::fs::write(&path, "OPENAI_API_KEY=sk-2\n").unwrap();
        let again = env_file(&path, &names, |_| None).unwrap();
        assert_eq!(
            again,
            EnvFile {
                created: false,
                missing: vec!["ANTHROPIC_API_KEY".into(), "ODD_KEY".into()],
            }
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "OPENAI_API_KEY=sk-2\n"
        );
    }

    #[tokio::test]
    async fn the_manager_gets_the_session_variables_and_nothing_else() {
        let dir = scratch("service-manager");
        let log = dir.join("calls");
        let fake = dir.join("fake-manager");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$* | XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR DBUS=$DBUS_SESSION_BUS_ADDRESS SECRET=$CATALY_TEST_SECRET\" >> '{}'\n",
                log.display()
            ),
        )
        .unwrap();
        make_executable(&fake);
        let manager = Manager::new(&fake.display().to_string(), |k| match k {
            "XDG_RUNTIME_DIR" => Some("/run/user/1000".into()),
            "DBUS_SESSION_BUS_ADDRESS" => Some("unix:path=/run/user/1000/bus".into()),
            "CATALY_TEST_SECRET" => Some("leak".into()),
            _ => None,
        });
        let file = dir.join("units/cataly.service");
        let marker = dir.join("marker");
        let env_file = dir.join("service.env");
        let line = path_line([Path::new("/h/.bun/bin")]);
        install(&file, &marker, &unit(&line, &env_file), &manager)
            .await
            .unwrap();
        let calls = std::fs::read_to_string(&log).unwrap();
        let session = "| XDG_RUNTIME_DIR=/run/user/1000 DBUS=unix:path=/run/user/1000/bus SECRET=";
        if cfg!(target_os = "macos") {
            let expected = format!(
                "bootstrap gui/{} {} {session}\n",
                super::super::own_uid(),
                file.display()
            );
            assert_eq!(calls, expected);
        } else {
            assert_eq!(
                calls,
                format!(
                    "--user daemon-reload {session}\n--user enable --now cataly.service {session}\n"
                )
            );
        }
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            definition(&unit(&line, &env_file)).unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            file.display().to_string()
        );

        // A definition Cataly did not write is never replaced.
        std::fs::remove_file(&marker).unwrap();
        let err = install(&file, &marker, &unit(&line, &env_file), &manager)
            .await
            .unwrap_err();
        assert!(err.contains("was not written by Cataly"), "{err}");
    }

    #[tokio::test]
    async fn a_failing_manager_without_a_session_says_why() {
        let dir = scratch("service-nobus");
        let fake = dir.join("fake-manager");
        std::fs::write(
            &fake,
            "#!/bin/sh\necho 'Failed to connect to bus' >&2\nexit 1\n",
        )
        .unwrap();
        make_executable(&fake);
        let manager = Manager::new(&fake.display().to_string(), |_| None);
        let err = manager.user(&["daemon-reload"]).await.unwrap_err();
        assert!(err.contains("Failed to connect to bus"), "{err}");
        if !cfg!(target_os = "macos") {
            assert!(err.contains("XDG_RUNTIME_DIR is not set"), "{err}");
        }
    }

    #[tokio::test]
    async fn refresh_rewrites_and_reloads_before_start_only_with_the_marker() {
        let dir = scratch("service-refresh");
        let log = dir.join("calls");
        let fake = dir.join("fake-manager");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = print ]; then exit 113; fi\n",
                log.display()
            ),
        )
        .unwrap();
        make_executable(&fake);
        let manager = Manager::new(&fake.display().to_string(), |_| None);
        let file = dir.join("units/cataly.service");
        let marker = dir.join("marker");
        let env_file = dir.join("service.env");
        let line = path_line([Path::new("/h/.bun/bin")]);

        // No marker: nothing is written and the manager is not called.
        assert!(
            !rewrite(&file, &marker, &unit(&line, &env_file), &manager)
                .await
                .unwrap()
        );
        assert!(!file.exists());
        assert!(!log.exists());

        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "old text").unwrap();
        std::fs::write(&marker, file.display().to_string()).unwrap();
        assert!(
            rewrite(&file, &marker, &unit(&line, &env_file), &manager)
                .await
                .unwrap()
        );
        start_with(&manager).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            definition(&unit(&line, &env_file)).unwrap()
        );
        let calls = std::fs::read_to_string(&log).unwrap();
        if cfg!(target_os = "macos") {
            let domain = format!("gui/{}", super::super::own_uid());
            assert_eq!(
                calls,
                format!(
                    "bootout {domain}/{LABEL}\nprint {domain}/{LABEL}\nbootstrap {domain} {}\n\
                     kickstart {domain}/{LABEL}\n",
                    file.display()
                )
            );
        } else {
            assert_eq!(calls, "--user daemon-reload\n--user start cataly.service\n");
        }
    }

    /// A service created from one home is never rewritten, enabled or removed from a shell whose
    /// environment gives another definition file: the manager is not called and nothing is
    /// written beside the recorded file.
    #[tokio::test]
    async fn a_service_created_from_another_home_is_left_alone() {
        let dir = scratch("service-other-home");
        let log = dir.join("calls");
        let fake = dir.join("fake-manager");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display()),
        )
        .unwrap();
        make_executable(&fake);
        let manager = Manager::new(&fake.display().to_string(), |_| None);
        let created = dir.join("a/agents/dev.cataly.hub.plist");
        let here = dir.join("b/agents/dev.cataly.hub.plist");
        let marker = dir.join("marker");
        let env_file = dir.join("service.env");
        let line = path_line([Path::new("/h/.bun/bin")]);
        std::fs::create_dir_all(created.parent().unwrap()).unwrap();
        std::fs::write(&created, "old text").unwrap();
        std::fs::write(&marker, created.display().to_string()).unwrap();

        let refreshed = rewrite(&here, &marker, &unit(&line, &env_file), &manager)
            .await
            .unwrap_err();
        let enabled = install(&here, &marker, &unit(&line, &env_file), &manager)
            .await
            .unwrap_err();
        for err in [refreshed, enabled] {
            assert!(
                err.contains(&created.display().to_string())
                    && err.contains(&here.display().to_string()),
                "{err}"
            );
        }
        assert!(!dir.join("b").exists());
        assert!(!log.exists());
        assert_eq!(std::fs::read_to_string(&created).unwrap(), "old text");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            created.display().to_string()
        );

        // The same file reached through a link is the recorded one.
        std::os::unix::fs::symlink(dir.join("a"), dir.join("link")).unwrap();
        assert_eq!(
            recorded(&marker, &dir.join("link/agents/dev.cataly.hub.plist")).unwrap(),
            Some(created)
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_refused_reload_or_enable_restores_the_recorded_unit() {
        let dir = scratch("service-reload");
        let path = dir.join("cataly.service");
        let env_file = dir.join("service.env");
        let unit = unit("/bin", &env_file);
        std::fs::write(&path, "old unit").unwrap();
        for action in ["daemon-reload", "enable"] {
            let fake = dir.join(action);
            std::fs::write(
                &fake,
                format!("#!/bin/sh\nif [ \"$2\" = {action} ]; then echo refused >&2; exit 1; fi\n"),
            )
            .unwrap();
            make_executable(&fake);
            let manager = Manager::new(fake.to_str().unwrap(), |_| None);
            let err = replace(&path, &unit, &manager, action == "enable")
                .await
                .unwrap_err();
            assert!(err.contains("refused"), "{err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "old unit");
        }
    }

    #[tokio::test]
    async fn repeated_enable_starts_an_agent_without_interrupting_a_running_hub() {
        let dir = scratch("service-reenable");
        let file = dir.join("dev.cataly.hub.plist");
        let alias = dir.join("alias.plist");
        let marker = dir.join("marker");
        let env_file = dir.join("service.env");
        let unit = unit("/bin", &env_file);
        std::fs::write(&marker, file.to_str().unwrap()).unwrap();
        std::os::unix::fs::symlink(&file, &alias).unwrap();

        let domain = gui_domain();
        let target = format!("{domain}/{LABEL}");
        for (status, action) in [
            (0, format!("kickstart {target}")),
            (113, format!("bootstrap {domain} {}", file.display())),
        ] {
            std::fs::write(&file, "old agent").unwrap();
            let log = dir.join(format!("calls-{status}"));
            let fake = dir.join(format!("launchctl-{status}"));
            std::fs::write(
                &fake,
                format!(
                    "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = print ]; then exit {status}; fi\n",
                    log.display()
                ),
            )
            .unwrap();
            make_executable(&fake);
            let manager = Manager::new(fake.to_str().unwrap(), |_| None);
            if cfg!(target_os = "macos") {
                install(&alias, &marker, &unit, &manager).await.unwrap();
            } else {
                let owned = enable_target(&marker, &alias).unwrap().unwrap();
                reenable_agent(&owned, &unit, &manager).await.unwrap();
            }
            assert_eq!(
                std::fs::read_to_string(&log).unwrap(),
                format!("print {target}\n{action}\n")
            );
            assert_eq!(std::fs::read_link(&alias).unwrap(), file);
            assert_eq!(
                std::fs::read_to_string(&file).unwrap(),
                definition(&unit).unwrap()
            );
        }
    }

    /// launchd may still be tearing the job down when `bootout` returns, or refuse it: the new
    /// agent is bootstrapped only once launchd no longer has the job, and a job that stays loaded
    /// keeps its previous definition on disk.
    #[tokio::test]
    async fn an_agent_is_bootstrapped_only_once_the_old_job_is_gone() {
        let dir = scratch("service-teardown");
        let log = dir.join("calls");
        let file = dir.join("agents/dev.cataly.hub.plist");
        let env_file = dir.join("service.env");
        let line = path_line([Path::new("/h/.bun/bin")]);
        let target = format!("gui/{}/{LABEL}", super::super::own_uid());
        let bootstrap = format!(
            "bootstrap gui/{} {}",
            super::super::own_uid(),
            file.display()
        );
        // A launchctl that answers `bootout` with `stop` and reports the job loaded for the first
        // `loaded` state queries.
        let fake = |name: &str, stop: i32, loaded: usize| {
            let fake = dir.join(name);
            let queries = dir.join(format!("{name}.queries"));
            std::fs::write(
                &fake,
                format!(
                    "#!/bin/sh\necho \"$*\" >> '{log}'\ncase \"$1\" in\n\
                     bootout) [ {stop} = 0 ] || echo 'Boot-out failed: 5: Input/output error' >&2\n\
                         exit {stop} ;;\n\
                     print) echo . >> '{queries}'\n\
                         if [ $(wc -l < '{queries}') -gt {loaded} ]; then exit 113; fi\n\
                         echo 'state = running' ;;\nesac\n",
                    log = log.display(),
                    queries = queries.display(),
                ),
            )
            .unwrap();
            make_executable(&fake);
            Manager::new(&fake.display().to_string(), |_| None)
        };
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "old text").unwrap();

        // Refused and still loaded: nothing is bootstrapped and the previous definition is back.
        let manager = fake("refuses", 5, 1000);
        let err = replace_agent(&file, &unit(&line, &env_file), &manager, Duration::ZERO)
            .await
            .unwrap_err();
        assert!(
            err.contains("Boot-out failed: 5") && err.contains("the previous one is back"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old text");
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            [format!("bootout {target}"), format!("print {target}")]
        );

        // Torn down after the bootout returned: the bootstrap waits for it.
        std::fs::remove_file(&log).unwrap();
        let manager = fake("slow", 0, 2);
        replace_agent(
            &file,
            &unit(&line, &env_file),
            &manager,
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        let print = format!("print {target}");
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            [
                format!("bootout {target}"),
                print.clone(),
                print.clone(),
                print,
                bootstrap
            ]
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            definition(&unit(&line, &env_file)).unwrap()
        );
    }

    /// A manager that logs its arguments to `log`, answers a stop with the `stop` status and a state
    /// query with `state` and the `query` status.
    fn stop_manager(at: &Path, log: &Path, (stop, state, query): (i32, &str, i32)) -> Manager {
        std::fs::write(
            at,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in\n\
                 '--user stop '* | 'bootout '*) echo 'stop refused' >&2; exit {stop} ;;\nesac\n\
                 printf '%b\\n' '{state}'\necho 'query refused' >&2\nexit {query}\n",
                log.display()
            ),
        )
        .unwrap();
        make_executable(at);
        Manager::new(&at.display().to_string(), |_| None)
    }

    /// The calls of a stop: the stop itself, then the state query.
    fn stop_calls() -> [String; 2] {
        if cfg!(target_os = "macos") {
            let target = format!("gui/{}/{LABEL}", super::super::own_uid());
            [format!("bootout {target}"), format!("print {target}")]
        } else {
            [
                "--user stop cataly.service".into(),
                "--user show --property=ActiveState --property=Job cataly.service".into(),
            ]
        }
    }

    /// A service waiting for its automatic restart has no process, so only the manager's own word
    /// that it is at rest ends a stop, whatever the stop call returned; and nothing but the stop
    /// is asked of the manager.
    #[tokio::test]
    async fn a_stop_counts_only_once_the_manager_has_the_service_at_rest() {
        type Case = ((i32, &'static str, i32), Option<&'static str>);
        let still = Some("will start it again");
        let cases: Vec<Case> = if cfg!(target_os = "macos") {
            vec![
                ((0, "", 113), None),
                ((3, "", 113), None),
                ((0, "state = spawn scheduled", 0), still),
                ((36, "state = running", 0), Some("stop refused")),
                ((0, "", 1), Some("query refused")),
            ]
        } else {
            vec![
                ((0, "ActiveState=inactive", 0), None),
                ((0, "ActiveState=failed", 0), None),
                ((5, "ActiveState=inactive", 0), None),
                ((0, "ActiveState=activating", 0), still),
                ((0, "Job=42\\nActiveState=inactive", 0), still),
                ((0, "", 0), still),
                ((1, "ActiveState=active", 0), Some("stop refused")),
                ((0, "", 1), Some("query refused")),
            ]
        };
        let dir = scratch("service-stop");
        for (n, (answers, refused)) in cases.iter().chain(cases.iter().rev()).enumerate() {
            let log = dir.join(format!("calls-{n}"));
            let manager = stop_manager(&dir.join(format!("manager-{n}")), &log, *answers);
            let stopped = stop_with(&manager, Duration::ZERO).await;
            match (&stopped, refused) {
                (Ok(()), None) => {}
                (Err(e), Some(want)) => assert!(e.contains(*want), "{answers:?}: {e}"),
                _ => panic!("{answers:?}: {stopped:?}"),
            }
            let calls = std::fs::read_to_string(&log).unwrap();
            assert_eq!(calls.lines().collect::<Vec<_>>(), stop_calls());
        }
    }

    /// The manager may still be ending the service when the stop returns: the state is asked again.
    #[tokio::test]
    async fn a_stop_waits_for_the_service_to_come_to_rest() {
        let dir = scratch("service-stop-wait");
        let log = dir.join("calls");
        let fake = dir.join("fake-manager");
        let ending = dir.join("ending");
        std::fs::write(&ending, "").unwrap();
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{log}'\ncase \"$*\" in\n\
                 '--user stop '* | 'bootout '*) exit 0 ;;\nesac\n\
                 if [ -e '{ending}' ]; then\n\
                     rm '{ending}'\n\
                     echo ActiveState=deactivating\n\
                     exit 0\n\
                 fi\n\
                 if [ \"$1\" = print ]; then exit 113; fi\n\
                 echo ActiveState=inactive\n",
                log = log.display(),
                ending = ending.display(),
            ),
        )
        .unwrap();
        make_executable(&fake);
        let manager = Manager::new(&fake.display().to_string(), |_| None);
        stop_with(&manager, Duration::from_secs(10)).await.unwrap();
        let [stop, query] = stop_calls();
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            [stop.as_str(), query.as_str(), query.as_str()]
        );
    }

    #[tokio::test]
    async fn a_refused_agent_puts_the_previous_one_back_and_loads_it() {
        let dir = scratch("service-agent");
        let log = dir.join("calls");
        let file = dir.join("agents/dev.cataly.hub.plist");
        let env_file = dir.join("service.env");
        let line = path_line([Path::new("/h/.bun/bin")]);
        let domain = format!("gui/{}", super::super::own_uid());
        let plist = file.display().to_string();
        // A launchctl that logs its arguments and refuses a bootstrap when `refuse` holds.
        let fake = |name: &str, refuse: &str| {
            let fake = dir.join(name);
            std::fs::write(
                &fake,
                format!(
                    "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = print ]; then exit 113; fi\nif [ \"$1\" = bootstrap ] && {refuse}; then\n  echo 'Bootstrap failed: 5: Input/output error' >&2\n  exit 5\nfi\n",
                    log.display()
                ),
            )
            .unwrap();
            make_executable(&fake);
            Manager::new(&fake.display().to_string(), |k| {
                (k == "XDG_RUNTIME_DIR").then(|| "/run/user/1000".to_string())
            })
        };
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "old text").unwrap();

        // Only the new plist is refused: the previous one is back and loaded.
        let manager = fake("refuses-new", "[ \"$(cat \"$3\")\" != 'old text' ]");
        let err = replace_agent(&file, &unit(&line, &env_file), &manager, Duration::ZERO)
            .await
            .unwrap_err();
        assert!(
            err.contains("Bootstrap failed: 5: Input/output error")
                && err.contains("the previous one is back and loaded"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old text");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!(
                "bootout {domain}/{LABEL}\nprint {domain}/{LABEL}\nbootstrap {domain} {plist}\n\
                 bootstrap {domain} {plist}\n"
            )
        );

        // Both are refused: the error says the service is not loaded and how to load it.
        let manager = fake("refuses-all", "true");
        let err = replace_agent(&file, &unit(&line, &env_file), &manager, Duration::ZERO)
            .await
            .unwrap_err();
        assert!(
            err.contains("the previous one was not loaded again")
                && err.contains(&format!("launchctl bootstrap {domain} {plist}")),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old text");

        // Accepted: the new plist stays.
        let manager = fake("accepts", "false");
        replace_agent(&file, &unit(&line, &env_file), &manager, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            definition(&unit(&line, &env_file)).unwrap()
        );
    }

    #[tokio::test]
    async fn the_manager_restarts_only_the_service_this_hub_is() {
        let dir = scratch("service-restart");
        let log = dir.join("calls");
        let fake = dir.join("fake-manager");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display()),
        )
        .unwrap();
        make_executable(&fake);
        let manager = Manager::new(&fake.display().to_string(), |_| None);
        let cgroup = "1:name=systemd:/\n0::/user.slice/user-1000.slice/user@1000.service/app.slice/hub-a.service\n";
        let own = std::process::id().to_string();
        let env = |exec_pid: &'static str| {
            let own = own.clone();
            move |k: &str| match k {
                "NOTIFY_SOCKET" => Some("/run/user/1000/systemd/notify".to_string()),
                "SYSTEMD_EXEC_PID" if exec_pid == "own" => Some(own.clone()),
                "SYSTEMD_EXEC_PID" => Some(exec_pid.to_string()),
                "XPC_SERVICE_NAME" if exec_pid == "own" => Some(LABEL.to_string()),
                "XPC_SERVICE_NAME" => Some("0".to_string()),
                _ => None,
            }
        };

        // Started from a shell, or a child of some other service: no manager restarts this hub.
        assert!(restart_with(&manager, |_| None, cgroup).await.is_none());
        assert!(restart_with(&manager, env("1"), cgroup).await.is_none());
        assert!(!log.exists());

        restart_with(&manager, env("own"), cgroup)
            .await
            .unwrap()
            .unwrap();
        let calls = std::fs::read_to_string(&log).unwrap();
        if cfg!(target_os = "macos") {
            let domain = format!("gui/{}", super::super::own_uid());
            assert_eq!(calls, format!("kickstart -k {domain}/{LABEL}\n"));
        } else {
            assert_eq!(calls, "--user restart --no-block hub-a.service\n");
            let scope = "0::/user.slice/user-1000.slice/app.slice/app-term.scope\n";
            let err = restart_with(&manager, env("own"), scope).await.unwrap();
            assert!(err.is_err(), "a scope is not restarted: {err:?}");
        }
    }
}
