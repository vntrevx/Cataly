use std::cell::RefCell;
use std::env;
use std::io::Write as _;
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::rc::Rc;
use std::thread::{self, JoinHandle};

use winsafe::{self as win, co, gui, prelude::*};

const TITLE: &str = "Cataly Setup";
const BOOTSTRAP: &str = include_str!(concat!(env!("OUT_DIR"), "/install.ps1"));
// Set by build-windows-setup.ps1. No executable arguments can change the predetermined
// release tag, fixture directory or keys. The bootstrap owns all verification.
const ARGUMENTS: Option<&str> = option_env!("CATALY_SETUP_ARGUMENTS");
const FIXTURE: bool = option_env!("CATALY_SETUP_FIXTURE_BOOTSTRAP").is_some();
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TIMER: usize = 1;
const DRIVER: &str = "try {
    $source = [IO.StreamReader]::new([Console]::OpenStandardInput(), [Text.Encoding]::UTF8)
    $ErrorActionPreference = 'Stop'
    & ([ScriptBlock]::Create($source.ReadToEnd()))
    exit 0
} catch {
    $message = [Text.Encoding]::UTF8.GetBytes($_.Exception.Message + [Environment]::NewLine)
    [Console]::OpenStandardError().Write($message, 0, $message.Length)
    exit 1
}";

type Installation = Result<String, String>;

fn install() -> Installation {
    let arguments =
        ARGUMENTS.ok_or("This Setup does not have a release tag. Download a released copy.")?;
    let system = PathBuf::from(
        win::GetSystemDirectory()
            .map_err(|err| format!("Cannot locate Windows PowerShell: {err}"))?,
    );
    let mut child = Command::new(system.join(r"WindowsPowerShell\v1.0\powershell.exe"))
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            DRIVER,
        ])
        .current_dir(&system)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("Cannot run Windows PowerShell: {err}"))?;

    // Pass the unchanged script over a private pipe, not a temporary executable
    // file or a command line whose length limits the bootstrap's size.
    let sent = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("Windows PowerShell input pipe is missing"))
        .and_then(|mut input| {
            writeln!(
                input,
                "& {{\n{}\n}} {arguments}",
                BOOTSTRAP.trim_start_matches('\u{feff}')
            )
        });
    let reply = child
        .wait_with_output()
        .map_err(|err| format!("Cannot get the install result: {err}"))?;
    let out = String::from_utf8_lossy(&reply.stdout);
    if !reply.status.success() {
        let error = String::from_utf8_lossy(&reply.stderr);
        if error.trim().is_empty() && out.trim().is_empty() {
            return Err(format!(
                "The signed installer returned {} without an explanation.",
                reply.status
            ));
        }
        return Err(format!("{}\n{}", error.trim(), out.trim())
            .trim()
            .to_owned());
    }
    sent.map_err(|err| format!("Cannot send the signed installer bootstrap: {err}"))?;
    Ok(out.into_owned())
}

fn wizard() -> win::AnyResult<Option<Installation>> {
    let window = gui::WindowMain::new(gui::WindowMainOpts {
        title: TITLE,
        size: gui::dpi(420, 135),
        class_icon: gui::Icon::Id(101),
        ..Default::default()
    });
    let label = gui::Label::new(
        &window,
        gui::LabelOpts {
            text: "Install the signed Cataly release for your Windows account.",
            position: gui::dpi(18, 20),
            size: gui::dpi(382, 52),
            ..Default::default()
        },
    );
    let install_button = gui::Button::new(
        &window,
        gui::ButtonOpts {
            text: "&Install",
            position: gui::dpi(310, 82),
            control_style: co::BS::DEFPUSHBUTTON,
            ..Default::default()
        },
    );
    let worker = Rc::new(RefCell::new(None::<JoinHandle<Installation>>));
    let installed = Rc::new(RefCell::new(None));
    install_button.on().bn_clicked({
        let worker = worker.clone();
        let window = window.clone();
        let install_button = install_button.clone();
        move || {
            label
                .hwnd()
                .SetWindowText("Checking the signed release and installing Cataly. Please wait.")?;
            install_button.hwnd().EnableWindow(false);
            window.hwnd().SetTimer(TIMER, 150, None)?;
            *worker.borrow_mut() = Some(thread::Builder::new().spawn(install)?);
            Ok(())
        }
    });
    window.on().wm_timer(TIMER, {
        let worker = worker.clone();
        let window = window.clone();
        let installed = installed.clone();
        move || {
            let mut worker = worker.borrow_mut();
            if worker.as_ref().is_some_and(JoinHandle::is_finished)
                && let Some(worker) = worker.take()
            {
                *installed.borrow_mut() = Some(
                    worker
                        .join()
                        .unwrap_or_else(|_| Err("The installer stopped unexpectedly.".into())),
                );
                window.close();
            }
            Ok(())
        }
    });
    window.on().wm(co::WM::CLOSE, {
        let worker = worker.clone();
        let window = window.clone();
        move |_| {
            if worker.borrow().is_none() {
                window.hwnd().DestroyWindow()?;
            }
            Ok(0)
        }
    });
    let result = window.run_main(None);
    if let Some(worker) = worker.borrow_mut().take() {
        // Don't return while the installer is still working, even if the window
        // ended with an error instead of following its normal Close handling.
        let _ = worker.join();
    }
    result?;
    Ok(installed.take())
}

fn launch_configuration() -> Result<(), String> {
    // Match the signed native installer's default program directory. Never use
    // PATH or a shell to resolve or invoke the installed configuration command.
    let program = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or("LOCALAPPDATA is not an absolute path.")?
        .join("Cataly");
    Command::new(program.join(r"bin\cataly.exe"))
        .arg("setup")
        .current_dir(&program)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .map_err(|err| err.to_string())?;
    Ok(())
}

fn show_success() {
    if FIXTURE {
        let _ = win::HWND::NULL.MessageBox(
            "The signed Cataly fixture installed successfully.",
            TITLE,
            co::MB::ICONINFORMATION,
        );
        return;
    }
    let answer = win::HWND::NULL.MessageBox(
        "Cataly is installed. Open cataly setup in a new terminal now?\n\nIf you don't have OMP yet, get it from https://omp.sh first.",
        TITLE,
        co::MB::YESNO | co::MB::DEFBUTTON2 | co::MB::ICONINFORMATION,
    );
    if answer == Ok(co::DLGID::YES)
        && let Err(err) = launch_configuration()
    {
        let _ = win::HWND::NULL.MessageBox(
            &format!("Cataly is installed, but could not open setup: {err}\n\nOpen a new terminal and run cataly setup."),
            TITLE,
            co::MB::ICONWARNING,
        );
    }
}

pub(super) fn run() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let silent = match args.next() {
        None => false,
        Some(arg) if arg.eq_ignore_ascii_case("/silent") && args.next().is_none() => true,
        Some(_) => return ExitCode::FAILURE,
    };
    let result =
        if win::GetNativeSystemInfo().wProcessorArchitecture != co::PROCESSOR_ARCHITECTURE::AMD64 {
            Err("Cataly Setup requires x64 Windows.".into())
        } else if silent {
            install()
        } else {
            match wizard() {
                Ok(Some(result)) => result,
                Ok(None) => return ExitCode::from(2),
                Err(err) => Err(format!("Cannot run the setup window: {err}")),
            }
        };
    match result {
        Ok(output) => {
            if silent {
                let _ = std::io::stdout().write_all(output.as_bytes());
            } else {
                show_success();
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
