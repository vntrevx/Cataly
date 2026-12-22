use std::env;
use std::io::{self, BufRead, BufReader, Read as _, Write as _};
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::status::Progress;

use winsafe::{self as win, co, prelude::*};

#[path = "onboarding.rs"]
mod onboarding;
#[path = "output.rs"]
mod output;
#[path = "wizard.rs"]
mod wizard;

const TITLE: &str = "Cataly Setup";
const BOOTSTRAP: &str = include_str!(concat!(env!("OUT_DIR"), "/install.ps1"));
// Set by build-windows-setup.ps1. No executable arguments can change the predetermined
// release tag, fixture directory or keys. The bootstrap owns all verification.
const ARGUMENTS: Option<&str> = option_env!("CATALY_SETUP_ARGUMENTS");
const FIXTURE: bool = option_env!("CATALY_SETUP_FIXTURE_BOOTSTRAP").is_some();
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DRIVER: &str = "try {
    if ($ExecutionContext.SessionState.LanguageMode -ne 'FullLanguage') { exit 125 }
    $source = [IO.StreamReader]::new([Console]::OpenStandardInput(), [Text.Encoding]::UTF8)
    $ErrorActionPreference = 'Stop'
    & ([ScriptBlock]::Create($source.ReadToEnd()))
    exit 0
} catch {
    $message = [Text.Encoding]::UTF8.GetBytes($_.Exception.Message + [Environment]::NewLine)
    [Console]::OpenStandardError().Write($message, 0, $message.Length)
    if ($_.Exception -is [TimeoutException]) { exit 124 }
    exit 1
}";

type Installation = Result<String, String>;

// Allow the bootstrap's 30-minute budget plus PowerShell startup and cleanup.
const INSTALL_LIMIT: Duration = Duration::from_mins(31);
const POLL: Duration = Duration::from_millis(50);
const TIMEOUT: &str = "Setup timed out. Work may still be running. Wait for it to finish, then reopen Setup to check the result. Do not delete CatalyData.\n시간이 초과됐어요. 작업이 끝난 뒤 설치 프로그램을 다시 열어 결과를 확인하세요. CatalyData는 지우지 마세요.";
const MAX_OUTPUT: u64 = 1024 * 1024;

fn wait_install(child: &mut Child, deadline: Instant) -> Result<ExitStatus, String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.code() == Some(124) => return Err(TIMEOUT.into()),
            Ok(Some(status)) if status.code() == Some(125) => {
                return Err("Windows policy restricts PowerShell. Ask your administrator to allow Cataly Setup.\nWindows 정책에 따라 PowerShell이 제한되어 있어요. 관리자에게 Cataly 설치 허용을 요청하세요.".into());
            }
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
            _ => {
                // Stop only our bootstrap. Never kill a release switching versions or a hub
                // it started. The timeout screen offers no retry while that work may continue.
                let _ = child.kill();
                return Err(TIMEOUT.into());
            }
        }
    }
}

fn read_output(
    mut input: output::Text,
    progress: Option<&Sender<Progress>>,
) -> io::Result<Vec<u8>> {
    let mut limited = (&mut input).take(MAX_OUTPUT);
    let result = if let Some(progress) = progress {
        capture_output(BufReader::new(&mut limited), progress)?
    } else {
        let mut bytes = Vec::new();
        limited.read_to_end(&mut bytes)?;
        bytes
    };
    if limited.limit() == 0 {
        io::copy(&mut input, &mut io::sink())?;
    }
    Ok(result)
}

fn progress_payload(line: &[u8]) -> Option<Progress> {
    let text = str::from_utf8(line.strip_prefix(b"\x1eG ")?.strip_suffix(b"\n")?).ok()?;
    Progress::parse(text.strip_suffix('\r').unwrap_or(text))
        .filter(|stage| stage.installation(true).is_some())
}

fn capture_output(mut input: impl BufRead, progress: &Sender<Progress>) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    loop {
        let start = output.len();
        if input.read_until(b'\n', &mut output)? == 0 {
            return Ok(output);
        }
        let (_, line) = output.split_at(start);
        if line.starts_with(b"\x1e") {
            if let Some(payload) = progress_payload(line) {
                // Losing the window must not leave a running installer blocked on stdout.
                let _ = progress.send(payload);
            }
            // Even unknown or truncated private records must not enter the install log.
            output.truncate(start);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Package {
    Tagged,
    Latest,
    Repair,
}

impl Package {
    fn arguments(self, embedded: &str, installed: Option<&str>) -> Result<String, String> {
        let mut args = match self {
            Self::Tagged => embedded.to_owned(),
            // Use the bootstrap's stable-release selection, not the Start menu copy's build tag.
            Self::Latest => String::new(),
            Self::Repair => {
                let version = installed
                    .and_then(|name| onboarding::release_name(name.as_bytes()))
                    .ok_or("The installed version changed. Reopen Setup to check it again.")?;
                format!("-Tag 'v{}'", version.trim_start_matches('v'))
            }
        };
        if installed.is_some() {
            args.push_str(" -Update");
        }
        args.push_str(" -RegisterSetup");
        Ok(args)
    }
}

fn install(
    progress: Option<Sender<Progress>>,
    prepare_omp: bool,
    package: Package,
) -> Installation {
    let deadline = Instant::now() + INSTALL_LIMIT;
    let embedded =
        ARGUMENTS.ok_or("This Setup does not have a release tag. Download a released copy.")?;
    let arguments = if FIXTURE {
        embedded.to_owned()
    } else {
        package.arguments(embedded, onboarding::installed_version().as_deref())?
    };
    let system = PathBuf::from(
        win::GetSystemDirectory()
            .map_err(|err| format!("Cannot locate Windows PowerShell: {err}"))?,
    );
    // Pin Windows PowerShell 5.1 to its inbox modules so an inherited PowerShell 7
    // PSModulePath cannot shadow Microsoft.PowerShell.Utility (e.g. Get-FileHash).
    let modules = system.join(r"WindowsPowerShell\v1.0\Modules");
    let mut command = Command::new(system.join(r"WindowsPowerShell\v1.0\powershell.exe"));
    let options = if progress.is_some() {
        command.env("CATALY_SETUP_PROGRESS", "1");
        if prepare_omp && !FIXTURE {
            " -SetupProgress -PrepareOmp"
        } else {
            " -SetupProgress"
        }
    } else {
        command.env_remove("CATALY_SETUP_PROGRESS");
        ""
    };
    let (stdout, outputs) =
        output::Output::start(move |input| read_output(input, progress.as_ref()))
            .map_err(|err| format!("Cannot read installation progress: {err}"))?;
    let (stderr, errors) = output::Output::start(|input| read_output(input, None))
        .map_err(|err| format!("Cannot read installation errors: {err}"))?;
    let mut child = command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            DRIVER,
        ])
        .env("PSModulePath", modules)
        .current_dir(&system)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .map_err(|err| format!("Cannot run Windows PowerShell: {err}"))?;

    // The driver cannot launch anything until its private input reaches EOF. Keep waiting
    // on the process even if PowerShell never reads a script larger than the pipe buffer.
    let (sent, result) = mpsc::channel();
    let input = child.stdin.take();
    thread::Builder::new()
        .spawn(move || {
            let write = input
                .ok_or_else(|| io::Error::other("Windows PowerShell input pipe is missing"))
                .and_then(|mut input| {
                    writeln!(
                        input,
                        "& {{\n{}\n}} {arguments}{options}",
                        BOOTSTRAP.trim_start_matches('\u{feff}')
                    )
                });
            let _ = sent.send(write);
        })
        .map_err(|err| {
            let _ = child.kill();
            format!("Cannot send the signed installer bootstrap: {err}")
        })?;
    let status = wait_install(&mut child, deadline)?;
    let stdout = outputs.finish()?;
    let stderr = errors.finish()?;
    let out = String::from_utf8(stdout)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
    if !status.success() {
        let error = String::from_utf8_lossy(&stderr);
        if error.trim().is_empty() && out.trim().is_empty() {
            return Err(format!(
                "The signed installer returned {status} without an explanation."
            ));
        }
        return Err(format!("{}\n{}", error.trim(), out.trim())
            .trim()
            .to_owned());
    }
    result
        .recv_timeout(Duration::from_secs(1))
        .map_err(|_| "Cannot confirm the signed installer bootstrap was sent.")?
        .map_err(|err| format!("Cannot send the signed installer bootstrap: {err}"))?;
    Ok(out)
}

pub(super) fn run() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let (silent, uninstall) = match (args.next(), args.next()) {
        (None, None) => (false, false),
        (Some(arg), None) if arg.eq_ignore_ascii_case("/silent") => (true, false),
        (Some(arg), None) if !FIXTURE && arg.eq_ignore_ascii_case("/uninstall") => (false, true),
        _ => return ExitCode::FAILURE,
    };
    let result =
        if win::GetNativeSystemInfo().wProcessorArchitecture != co::PROCESSOR_ARCHITECTURE::AMD64 {
            Err("Cataly Setup requires x64 Windows.".into())
        } else if silent {
            install(None, false, Package::Tagged)
        } else {
            match wizard::run(uninstall) {
                Ok(Some(Err(_))) => return ExitCode::FAILURE,
                Ok(Some(result)) => result,
                Ok(None) => return ExitCode::from(2),
                Err(err) => Err(format!("Cannot run the setup window: {err}")),
            }
        };
    match result {
        Ok(output) => {
            if silent {
                let _ = std::io::stdout().write_all(output.as_bytes());
            } else if FIXTURE {
                let _ = win::HWND::NULL.MessageBox(
                    "The signed Cataly fixture installed successfully.",
                    TITLE,
                    co::MB::ICONINFORMATION,
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            if silent {
                let _ = writeln!(std::io::stderr(), "{error}");
            } else {
                let _ = win::HWND::NULL.MessageBox(
                    &error,
                    "Cataly Setup could not install",
                    co::MB::ICONERROR,
                );
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_setup_updates_past_its_tag_but_repair_uses_the_installed_version() {
        let old = "-Tag 'v0.2.32'";
        let installed = Some("0.3.2");
        assert_eq!(
            Package::Latest.arguments(old, installed).unwrap().trim(),
            "-Update -RegisterSetup"
        );
        assert_eq!(
            Package::Repair.arguments(old, installed).unwrap(),
            "-Tag 'v0.3.2' -Update -RegisterSetup"
        );
        assert_eq!(
            Package::Tagged.arguments(old, None).unwrap(),
            "-Tag 'v0.2.32' -RegisterSetup"
        );
        assert!(Package::Repair.arguments(old, None).is_err());
        assert!(
            Package::Repair
                .arguments(old, Some("1.2.3' -From 'X"))
                .is_err()
        );
    }

    #[test]
    fn fragmented_progress_is_separate_from_installer_output() -> io::Result<()> {
        let (sender, receiver) = mpsc::channel();
        let data = b"\x1eG manifest\nfirst\r\n\x1eG signature\r\n\x1eG binary\n\x1eG bridge\n\
                     \x1eG omp-check\n\x1eG omp-download 0\n\x1eG omp-download 42\r\n\
                     \x1eG omp-download 100\n\x1eG omp-verify\n\x1eG omp-ready\n\
                     \x1eG activate\nsecond\xff\n\x1eG finishing\nlast";
        let input = BufReader::with_capacity(2, data.as_slice());
        let output = capture_output(input, &sender)?;
        assert_eq!(output, b"first\r\nsecond\xff\nlast");
        assert_eq!(
            receiver.try_iter().collect::<Vec<_>>(),
            [
                Progress::Manifest,
                Progress::Signature,
                Progress::Binary,
                Progress::Bridge,
                Progress::OmpCheck,
                Progress::Download(0),
                Progress::Download(42),
                Progress::Download(100),
                Progress::Verify,
                Progress::OmpReady,
                Progress::Activate,
                Progress::Finishing,
            ]
        );
        Ok(())
    }

    #[test]
    fn malformed_private_records_reach_neither_progress_nor_logs() -> io::Result<()> {
        let (sender, receiver) = mpsc::channel();
        let data = b"G manifest\n\x1eG omp-download 101\n\x1eG omp-download -1\n\
                     \x1eG omp-download 50 extra\n\x1eG unknown\n\x1eG \xff\n\
                     \x1eS private\n\x1eG finishing";
        assert_eq!(capture_output(data.as_slice(), &sender)?, b"G manifest\n");
        assert!(receiver.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn losing_progress_still_captures_failure_details() -> io::Result<()> {
        let (sender, receiver) = mpsc::channel();
        drop(receiver);
        let data = b"\x1eG signature\nSHA256SUMS.sig does not match\n";
        assert_eq!(
            capture_output(data.as_slice(), &sender)?,
            b"SHA256SUMS.sig does not match\n"
        );
        Ok(())
    }
}
