use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, PipeWriter, Read, Write as _};
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cigar_windows_ipc::{PrivateStorageDirectory, open_owner_only_credential_file};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::{CREATE_NO_WINDOW, POLL, TIMEOUT, output::Output};
use crate::prompt::{Choice, Prompt};
use crate::protocol::{Completion, Questions, chat_link};
use crate::status::{Progress, Report};

#[path = "../../../src/sys/install/windows_retire.rs"]
mod retire;

#[derive(PartialEq, Eq)]
pub(super) enum Mode {
    Connect {
        sign_in: bool,
    },
    Diagnose,
    Recover,
    Remove {
        purge: bool,
        expected: Option<String>,
    },
}

impl Mode {
    // Only a verified, diagnosed client can receive a new removal or a purge request.
    // Without its digest the confirmation is strictly for already pending cleanup.
    fn finishing_removal(&self) -> Result<bool, String> {
        if let Self::Remove {
            expected: None,
            purge,
        } = self
        {
            if *purge {
                return Err("Finishing removal cannot delete local data.".into());
            }
            return Ok(true);
        }
        Ok(false)
    }
}

const PORTAL: &str = "https://discord.com/developers/applications";
const INVITE: &str = "https://discord.com/oauth2/authorize?";
const MAX_LINE: u64 = 8 * 1024;
const RECEIPT_MAX: u64 = 64 * 1024;
const BINARY_MAX: u64 = 128 * 1024 * 1024;
pub(super) const DIAGNOSE_LIMIT: Duration = Duration::from_secs(25);
// Recovery may start the hub (30 s), wait for it (6 s) and start chat (75 s).
pub(super) const RECOVER_LIMIT: Duration = Duration::from_mins(4);
pub(super) const STOP_LIMIT: Duration = Duration::from_secs(15);
pub(super) const REMOVE_LIMIT: Duration = Duration::from_mins(3);

pub(super) enum Guide {
    Portal,
    Invite(String),
}

impl Guide {
    pub(super) fn url(&self) -> &str {
        match self {
            Self::Portal => PORTAL,
            Self::Invite(url) => url,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Diagnosis {
    pub(super) report: Report,
    pub(super) uninstall: bool,
}

impl Diagnosis {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let token = text.strip_suffix(" uninstall");
        Some(Self {
            report: Report::parse(token.unwrap_or(text))?,
            uninstall: token.is_some(),
        })
    }
}

pub(super) enum Event {
    Fresh { omp_found: bool, retained: bool },
    Installed(Receipt),
    Progress(Progress),
    Report(Diagnosis),
    Log(String),
    Choice(Choice<String>),
    Prompt(Prompt<String>),
    Home(String),
    Guide(Guide),
    Notice(String),
    Completion(Completion),
    Fault(&'static str),
    End(Result<(), String>),
}

enum Request {
    Answer(String),
    Stop,
}

pub(super) struct Session {
    request: Sender<Request>,
    events: Receiver<Event>,
    worker: JoinHandle<()>,
}

impl Session {
    pub(super) fn start(mode: Mode) -> io::Result<Self> {
        let (request, requests) = mpsc::channel();
        let (events, event_receiver) = mpsc::sync_channel(64);
        let worker = thread::Builder::new().spawn(move || {
            let result = launch(&mode, &requests, &events);
            let _ = events.send(Event::End(result));
        })?;
        Ok(Self {
            request,
            events: event_receiver,
            worker,
        })
    }

    pub(super) fn receive(&self) -> Result<Event, TryRecvError> {
        self.events.try_recv()
    }

    pub(super) fn answer(&self, answer: String) -> bool {
        self.request.send(Request::Answer(answer)).is_ok()
    }

    pub(super) fn stop(&self) {
        let _ = self.request.send(Request::Stop);
    }

    pub(super) fn stop_and_wait(self) {
        self.stop();
        drop(self.events);
        let deadline = Instant::now() + STOP_LIMIT;
        while !self.worker.is_finished() && Instant::now() < deadline {
            thread::sleep(POLL);
        }
    }
}

#[derive(Deserialize)]
struct Entrypoints {
    launcher_version: String,
    extension: PathBuf,
}

#[derive(Deserialize)]
pub(super) struct Receipt {
    pub(super) version: String,
    target: String,
    pub(super) binary_sha256: String,
}

impl Receipt {
    fn removal_args(
        &self,
        expected: Option<&str>,
        purge: bool,
    ) -> Result<&'static [&'static str], String> {
        // The active release can roll back while the confirmation is open.
        if let Some(hash) = expected {
            if !hash.eq_ignore_ascii_case(&self.binary_sha256) {
                return Err("The installed Cataly changed. Check again before removing it.".into());
            }
            if purge {
                return Ok(&["uninstall", "--stop", "--purge"]);
            }
        } else if matches!(self.version.as_str(), "0.3.0" | "v0.3.0") {
            // Only a verified tombstoned runtime can reach this retry. 0.3.0
            // predates uninstall flags; newer releases can also lack a ticket.
            return Ok(&["uninstall"]);
        }
        Ok(&["uninstall", "--stop"])
    }
}

struct Runtime {
    root: PrivateStorageDirectory,
    directory: PrivateStorageDirectory,
    binary: File,
    receipt: Receipt,
    _current: File,
}

fn local() -> Result<PathBuf, String> {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| "Cannot locate Cataly: LOCALAPPDATA is not an absolute path.".into())
}

// Presence is only a hint for the welcome screen. The signed CLI checks compatibility
// and the managed copy's pinned digest before using a program.
fn omp_found(local: &Path) -> bool {
    local.join(r"omp\omp.exe").is_file()
        || local.join(r"CatalyTools\omp-19.6.0\omp.exe").is_file()
        || env::var_os("PATH").is_some_and(|paths| {
            env::split_paths(&paths)
                .filter(|dir| dir.is_absolute())
                .any(|dir| dir.join("omp.exe").is_file())
        })
}

impl Runtime {
    fn open(retrying: bool) -> Result<Self, String> {
        let program = local()?.join("Cataly");
        let root = private_directory(&program)?;
        match fs::symlink_metadata(root.path().join("uninstalling")) {
            Ok(_) if retrying => {}
            Ok(_) => return Err("Cataly is being uninstalled.".into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if retrying {
                    return Err(
                        "Removal is no longer pending. Check the installation again.".into(),
                    );
                }
            }
            Err(error) => return Err(format!("Cannot check Cataly's uninstall status: {error}")),
        }
        let marker = private_bytes(root.path(), "cataly-install", 256)?;
        if marker != b"Cataly Windows program folder v1\n" {
            return Err("The Cataly program folder has an invalid installation receipt.".into());
        }
        let entries: Entrypoints = serde_json::from_slice(&private_bytes(
            root.path(),
            "entrypoints.json",
            RECEIPT_MAX,
        )?)
        .map_err(|error| format!("Cataly has an invalid entrypoint receipt: {error}"))?;
        if release_name(entries.launcher_version.as_bytes()).is_none()
            || !entries.extension.is_absolute()
            || entries
                .extension
                .file_name()
                .is_none_or(|name| name != "cataly.ts")
        {
            return Err("Cataly has an invalid entrypoint receipt.".into());
        }
        let mut current = private_file(&root.path().join("current"))?;
        let pointer = bounded_bytes(&mut current, 1024)
            .map_err(|error| format!("Cannot read Cataly's active release pointer: {error}"))?;
        let version =
            release_name(&pointer).ok_or("Cataly's active release pointer is invalid.")?;
        let records = private_directory(&root.path().join("records"))?;
        let bytes = private_bytes(records.path(), &format!("{version}.json"), RECEIPT_MAX)?;
        let receipt: Receipt = serde_json::from_slice(&bytes)
            .map_err(|error| format!("Cataly has an invalid release receipt: {error}"))?;
        if receipt.version != version
            || receipt.target != "windows-x64"
            || receipt.binary_sha256.len() != 64
            || !receipt.binary_sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("Cataly has an invalid release receipt.".into());
        }
        let directory = private_directory(&root.path().join("versions").join(version))?;
        let binary = private_file(&directory.path().join("cataly.exe"))?;
        Ok(Self {
            root,
            directory,
            binary,
            receipt,
            _current: current,
        })
    }

    fn spawn(
        mut self,
        mode: &Mode,
        stdout: PipeWriter,
        stderr: PipeWriter,
        deadline: Option<Instant>,
    ) -> Result<(Child, Receipt), String> {
        let executable = self.directory.path().join("cataly.exe");
        let mut hash = Sha256::new();
        let mut input = (&mut self.binary).take(BINARY_MAX + 1);
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let count = input
                .read(&mut buffer)
                .map_err(|error| format!("Cannot verify the installed Cataly: {error}"))?;
            if count == 0 {
                break;
            }
            hash.update(buffer.get(..count).unwrap_or_default());
        }
        let hash = hash.finalize();
        let (expected, _) = self.receipt.binary_sha256.as_bytes().as_chunks::<2>();
        if input.limit() == 0
            || !hash.iter().zip(expected).all(|(actual, hex)| {
                std::str::from_utf8(hex)
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                    == Some(*actual)
            })
        {
            return Err(
                "The installed Cataly does not match its release receipt. Use Install / Update to repair it."
                    .into(),
            );
        }

        // The stable bin facade can be from a release that does not hide its child console.
        // Keep the private release pointer, the executable and its parents pinned through spawn.
        let mut command = Command::new(&executable);
        if let Mode::Remove { purge, expected } = mode {
            command
                .args(self.receipt.removal_args(expected.as_deref(), *purge)?)
                .env("CATALY_SETUP_REMOVAL", "1");
        } else {
            command
                .arg("--internal-windows-onboarding")
                // The installed 0.2.31/32 CLI only sends its model list when requested.
                .env("CATALY_SETUP_MODEL_LIST", "1")
                .env("CATALY_SETUP_HOME_LINK", "1")
                .env("CATALY_SETUP_PROGRESS", "1");
        }
        command
            .current_dir(self.root.path())
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(stderr);
        match mode {
            Mode::Diagnose | Mode::Recover => {
                command.env("CATALY_SETUP_CAPABILITIES", "1");
                command.arg(if *mode == Mode::Diagnose {
                    "--diagnose"
                } else {
                    "--recover"
                });
            }
            Mode::Connect { sign_in } => {
                command.env("CATALY_SETUP_CHAT_LOGIN", "2");
                if *sign_in {
                    command.arg("--start-at-sign-in");
                }
            }
            Mode::Remove { .. } => {}
        }
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(TIMEOUT.into());
        }
        let child = command.spawn().map_err(|error| {
            format!(
                "Cannot open the installed Cataly at {}: {error}.",
                executable.display()
            )
        })?;
        Ok((child, self.receipt))
    }
}

fn private_directory(path: &Path) -> Result<PrivateStorageDirectory, String> {
    PrivateStorageDirectory::open(path, false).map_err(|error| {
        format!(
            "Cannot trust Cataly's program folder {}: {error}.",
            path.display()
        )
    })
}

fn private_file(path: &Path) -> Result<File, String> {
    open_owner_only_credential_file(path).map_err(|error| {
        format!(
            "Cannot open a private Cataly file at {}: {error}.",
            path.display()
        )
    })
}

fn private_bytes(directory: &Path, name: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut file = private_file(&directory.join(name))?;
    bounded_bytes(&mut file, limit).map_err(|error| format!("Cannot read Cataly's {name}: {error}"))
}

fn bounded_bytes(file: &mut File, limit: u64) -> io::Result<Vec<u8>> {
    let mut input = file.take(limit + 1);
    let mut bytes = Vec::new();
    input.read_to_end(&mut bytes)?;
    if input.limit() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file is too large",
        ));
    }
    Ok(bytes)
}

/// Keep the exact release spelling written by the installed CLI; Windows path aliases
/// such as trailing dots are not valid version-directory names.
pub(super) fn release_name(bytes: &[u8]) -> Option<&str> {
    let name = std::str::from_utf8(bytes).ok()?;
    let text = name.strip_prefix('v').unwrap_or(name);
    let core = if let Some((core, pre)) = text.split_once('-') {
        if pre.is_empty()
            || pre.len() > 32
            || pre.ends_with('.')
            || !pre.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
        {
            return None;
        }
        core
    } else {
        text
    };
    let mut parts = core.split('.');
    for _ in 0..3 {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 9 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    parts.next().is_none().then_some(name)
}

pub(super) fn installed_version() -> Option<String> {
    // The interactive startup only checks the layout; hash on the worker immediately before launch.
    Runtime::open(false)
        .ok()
        .map(|runtime| runtime.receipt.version)
}

fn launch(
    mode: &Mode,
    requests: &Receiver<Request>,
    events: &SyncSender<Event>,
) -> Result<(), String> {
    let deadline = match mode {
        Mode::Diagnose => Some(Instant::now() + DIAGNOSE_LIMIT),
        Mode::Recover => Some(Instant::now() + RECOVER_LIMIT),
        Mode::Remove { .. } => Some(Instant::now() + REMOVE_LIMIT),
        Mode::Connect { .. } => None, // A person can take as long as needed at a prompt.
    };
    let diagnostic = *mode == Mode::Diagnose;
    let retrying = mode.finishing_removal()?;
    if diagnostic || retrying {
        let base = local()?;
        let program = base.join("Cataly");
        let pending = || {
            let _ = events.send(Event::Report(Diagnosis {
                report: Report::Retiring,
                uninstall: false,
            }));
            Ok(())
        };
        if diagnostic && program.join("uninstalling").is_file() {
            return pending();
        }
        if let Some((plan, true)) = retire::pending(&program)? {
            if diagnostic {
                return pending();
            }
            return retire::command(&program, &plan, true, true)?
                .spawn()
                .map(drop)
                .map_err(|e| format!("Cannot resume Windows cleanup: {e}"));
        }
        if diagnostic
            && fs::symlink_metadata(&program).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            // A hint only. The installed CLI checks the saved file's owner and contents.
            let config = env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map_or_else(|| base.join("CatalyData"), |path| path.join("cataly"));
            let _ = events.send(Event::Fresh {
                omp_found: omp_found(&base),
                retained: config.join("config.toml").is_file(),
            });
            return Ok(());
        }
    }
    // Before the rename, a confirmed retry still requires the verified active CLI
    // and its tombstone. Never fall through to removing a replacement install.
    let removing = matches!(mode, Mode::Remove { .. });
    let runtime = Runtime::open(retrying)?;
    let reader = |protocol| {
        let events = events.clone();
        Output::start(move |input| {
            read_lines(input, protocol, &events).inspect_err(|_| {
                let _ = events.send(Event::Fault("Cataly's setup output could not be read."));
            })
        })
        .map_err(|err| format!("Cannot read Cataly's output: {err}"))
    };
    let (stdout, progress) = reader(!removing)?;
    let (stderr, errors) = reader(false)?;
    // Report the version only after the binary matched its receipt and started.
    let (mut child, receipt) = runtime.spawn(mode, stdout, stderr, deadline)?;
    if matches!(mode, Mode::Diagnose | Mode::Recover) {
        let _ = events.send(Event::Installed(receipt));
    }
    let status = supervise(&mut child, requests, deadline, diagnostic)?;
    progress.finish()?;
    errors.finish()?;
    if status.success() {
        Ok(())
    } else if removing {
        Err(format!("Cataly could not finish removal ({status})."))
    } else if diagnostic && status.code() == Some(2) {
        let _ = events.send(Event::Report(Diagnosis {
            report: Report::Legacy,
            uninstall: false,
        }));
        Ok(())
    } else if status.code() == Some(2) {
        Err(
            "This installed version does not support Discord setup in this window. Choose Install / Update, then try again."
                .into(),
        )
    } else {
        Err(format!("Cataly stopped with {status}."))
    }
}

fn supervise(
    child: &mut Child,
    requests: &Receiver<Request>,
    mut deadline: Option<Instant>,
    diagnostic: bool,
) -> Result<std::process::ExitStatus, String> {
    let mut stdin = child.stdin.take();
    let mut write_error = None;
    let mut requests = Some(requests);
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|err| format!("Cannot get Cataly's setup result: {err}"))?
        {
            return write_error.map_or(Ok(status), Err);
        }
        if deadline.is_some_and(|end| Instant::now() >= end) {
            // The diagnostic is read-only. Recovery may already have started a hub or be
            // applying changes: disconnect, never terminate a process tree or retry it.
            if diagnostic {
                let _ = child.kill();
            }
            return Err(TIMEOUT.into());
        }
        let Some(receiver) = requests else {
            thread::sleep(POLL);
            continue;
        };
        match receiver.recv_timeout(POLL) {
            Ok(Request::Answer(answer)) => {
                // Never pass credentials in process arguments, environment, or logs.
                if let Some(input) = &mut stdin
                    && let Err(err) = input
                        .write_all(answer.as_bytes())
                        .and_then(|()| input.write_all(b"\n"))
                        .and_then(|()| input.flush())
                {
                    stdin = None;
                    write_error = Some(format!("Cannot send the answer to Cataly: {err}"));
                    deadline = Some(Instant::now() + STOP_LIMIT);
                }
            }
            Ok(Request::Stop) | Err(RecvTimeoutError::Disconnected) => {
                // Close the input so the CLI can stop at a prompt without interrupting a save.
                stdin = None;
                requests = None;
                if diagnostic {
                    let _ = child.kill();
                    return Err("Health check cancelled.".into());
                }
                deadline.get_or_insert_with(|| Instant::now() + STOP_LIMIT);
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn read_lines(input: impl Read, protocol: bool, events: &SyncSender<Event>) -> io::Result<()> {
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    let mut questions = Questions::default();
    let mut protocol_failed = false;
    loop {
        line.clear();
        let count = (&mut input)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Ok(());
        }
        let record = protocol && line.first() == Some(&0x1e);
        let oversized = count as u64 > MAX_LINE;
        if oversized && !line.ends_with(b"\n") {
            input.skip_until(b'\n')?;
        }
        if record && protocol_failed {
            continue;
        }
        let event = if oversized {
            if record {
                Event::Fault("Cataly returned an oversized setup record.")
            } else {
                Event::Log("[A long line of Cataly output was omitted.]".into())
            }
        } else if record {
            let frame = std::str::from_utf8(&line).ok().and_then(|s| {
                s.trim_end_matches(['\r', '\n'])
                    .strip_prefix('\x1e')?
                    .split_once(' ')
            });
            match frame {
                Some((kind @ ("O" | "Q" | "M" | "P" | "S"), text)) => {
                    match questions.decode(kind, text, |choice| {
                        let _ = events.send(Event::Choice(choice));
                    }) {
                        Ok(Some(prompt)) => Event::Prompt(prompt),
                        Ok(None) => continue,
                        Err(reason) => Event::Fault(reason),
                    }
                }
                Some((kind, text)) => parse_record(kind, text),
                None => Event::Fault("Cataly returned an invalid setup record."),
            }
        } else {
            Event::Log(
                String::from_utf8_lossy(&line)
                    .trim_end_matches(['\r', '\n'])
                    .to_owned(),
            )
        };
        protocol_failed |= matches!(event, Event::Fault(_));
        if events.send(event).is_err() {
            return Ok(());
        }
    }
}

fn parse_record(kind: &str, text: &str) -> Event {
    match kind {
        "G" => Progress::parse(text).map(Event::Progress),
        "R" => Diagnosis::parse(text).map(Event::Report),
        "L" if text == PORTAL => Some(Event::Guide(Guide::Portal)),
        "L" if invite_url(text) => Some(Event::Guide(Guide::Invite(text.to_owned()))),
        "N" if !text.trim().is_empty() => Some(Event::Notice(text.to_owned())),
        "H" => chat_link(text)
            .map(Event::Home)
            .or_else(|| Completion::parse(kind, text).map(Event::Completion)),
        "D" | "W" => Completion::parse(kind, text).map(Event::Completion),
        _ => None,
    }
    .unwrap_or(Event::Fault(
        "Cataly returned an invalid setup record. Close Setup and try the installer again.",
    ))
}

fn invite_url(url: &str) -> bool {
    url.strip_prefix(INVITE).is_some_and(|query| {
        !query.is_empty()
            && query.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'&' | b'=' | b'_' | b'-')
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cleanup_retry_cannot_add_a_purge_or_replace_a_confirmed_removal() {
        let remove = |purge, expected| Mode::Remove { purge, expected }.finishing_removal();
        assert_eq!(remove(false, None), Ok(true));
        assert!(remove(true, None).is_err());
        for purge in [false, true] {
            assert_eq!(remove(purge, Some("verified digest".into())), Ok(false));
        }
    }

    #[test]
    fn only_pending_030_removal_uses_the_flagless_command() {
        let args = |version: &str, expected, purge| {
            Receipt {
                version: version.into(),
                target: "windows-x64".into(),
                binary_sha256: "abcd".into(),
            }
            .removal_args(expected, purge)
        };
        for version in ["0.3.0", "v0.3.0"] {
            assert_eq!(args(version, None, false).unwrap(), ["uninstall"]);
            assert!(args(version, Some("changed"), false).is_err());
            assert_eq!(
                args(version, Some("abcd"), false).unwrap(),
                ["uninstall", "--stop"]
            );
        }
        assert_eq!(args("0.3.1", None, false).unwrap(), ["uninstall", "--stop"]);
        assert_eq!(
            args("0.3.1", Some("ABCD"), true).unwrap(),
            ["uninstall", "--stop", "--purge"]
        );
    }

    #[test]
    fn active_release_is_an_exact_single_windows_component() {
        for name in ["1.2.3", "v1.02.999999999", "0.2.16-rc.1"] {
            assert_eq!(release_name(name.as_bytes()), Some(name));
        }
        for name in [
            "",
            ".",
            "..",
            "../1.2.3",
            r"..\1.2.3",
            r"1.2.3\cataly.exe",
            "1.2.3:stream",
            "1.2.3-rc.",
            "1.2.3-",
            "1.2.3\n",
            "1.2.3 ",
            "1.2.3.4",
            "1.2.1000000000",
            "1.2.3-é",
            "1.2.3\0",
        ] {
            assert_eq!(release_name(name.as_bytes()), None, "{name:?}");
        }
        assert_eq!(release_name(b"1.2.3-\xff"), None);
    }

    #[test]
    fn legacy_prompts_cannot_replace_a_structured_question() -> io::Result<()> {
        let output = concat!(
            "\x1eO [\"Model\",\"provider/model\"]\n",
            "\x1eP Current chat: provider/model\n",
            "\x1eS Bot token (not shown):\n",
        );
        let (sender, receiver) = mpsc::sync_channel(3);
        read_lines(output.as_bytes(), true, &sender)?;
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Choice(Choice(crate::prompt::Label::Model, model))) if model == "provider/model"
        ));
        assert!(matches!(receiver.try_recv(), Ok(Event::Fault(_))));
        assert!(receiver.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn a_notice_is_plain_text_even_if_it_contains_a_url() {
        let text = "See https://discord.com/channels/123/456 to check permissions.";
        assert!(matches!(
            parse_record("N", text),
            Event::Notice(notice) if notice == text
        ));
        assert!(matches!(parse_record("N", " "), Event::Fault(_)));
    }

    #[test]
    fn only_control_records_can_make_an_approved_link_clickable() -> io::Result<()> {
        let invite = "https://discord.com/oauth2/authorize?client_id=123&scope=bot&permissions=42";
        let output = format!("Visit {PORTAL}.\r\n\x1eL {PORTAL}\r\n\x1eL {invite}\n");
        let (sender, receiver) = mpsc::sync_channel(3);
        read_lines(output.as_bytes(), true, &sender)?;
        assert!(matches!(receiver.try_recv(), Ok(Event::Log(_))));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Guide(Guide::Portal))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Guide(Guide::Invite(url))) if url == invite
        ));
        for url in [
            "https://discord.com.evil.test/oauth2/authorize?scope=bot",
            "https://discord.com/developers/applications-other",
            "https://discord.com/oauth2/authorize/extra?scope=bot",
            "https://discord.com/oauth2/authorize?next=https://evil.test",
        ] {
            assert!(matches!(parse_record("L", url), Event::Fault(_)));
        }
        Ok(())
    }

    #[test]
    fn only_stdout_control_records_can_open_a_home_channel() -> io::Result<()> {
        let home = "\x1eH 123/456\n\x1eH https://discord.com/channels/123/456\n";
        let (sender, receiver) = mpsc::sync_channel(4);
        read_lines(home.as_bytes(), false, &sender)?;
        read_lines(home.as_bytes(), true, &sender)?;
        assert!(matches!(receiver.try_recv(), Ok(Event::Log(_))));
        assert!(matches!(receiver.try_recv(), Ok(Event::Log(_))));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Home(url)) if url == "https://discord.com/channels/123/456"
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Completion(Completion::Home(_)))
        ));
        Ok(())
    }
}
