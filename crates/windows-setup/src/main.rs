//! Per-user Windows Setup front end for the signed Cataly release.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::ExitCode;

#[cfg(windows)]
mod windows;

#[cfg(windows)]
fn main() -> ExitCode {
    windows::run()
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("Cataly Setup runs on x64 Windows.");
    ExitCode::FAILURE
}
