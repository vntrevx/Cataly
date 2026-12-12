//! Opt-in HKCU sign-in startup. There is no service account or restart supervisor on Windows.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use winsafe::{HKEY, RegistryValue, co};

use super::{ENV_FILE_MAX, Unit, plain_value};
use crate::sys::fs::{read_private, write_atomic};
use crate::sys::install::Layout;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "Cataly";
pub(crate) const STARTUP_ARG: &str = "--cataly-windows-startup";
const STARTUP_MAX: u64 = 64 * 1024;
const PATH_ENV: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "CATALY_SOCKET",
    "PI_CODING_AGENT_DIR",
    "PI_CONFIG_DIR",
];

#[derive(Deserialize, Serialize)]
struct Startup {
    command: String,
    path: String,
    env_file: PathBuf,
    credentials: Vec<String>,
    dirs: Vec<(String, String)>,
}

pub(super) fn path_line<'a>(dirs: impl IntoIterator<Item = &'a Path>) -> String {
    let mut seen = HashSet::new();
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let paths = dirs
        .into_iter()
        .map(Path::to_path_buf)
        .chain(std::env::split_paths(&inherited))
        .filter(|p| p.is_absolute() && !p.as_os_str().to_string_lossy().contains('"'))
        .filter(|p| seen.insert(p.as_os_str().to_ascii_lowercase()));
    std::env::join_paths(paths).map_or_else(|_| String::new(), |v| v.to_string_lossy().into_owned())
}

fn registration(layout: &Layout) -> Result<String, String> {
    if layout.package.is_some() {
        return Err("Windows sign-in startup requires a native install via install.ps1".into());
    }
    let path = std::fs::canonicalize(&layout.command).map_err(|e| e.to_string())?;
    let exe = path.to_str().ok_or("the command path is not Unicode")?;
    if !layout.command.is_absolute() || exe.contains('"') {
        return Err("the command path cannot be a Windows sign-in entry".into());
    }
    let command = format!("\"{exe}\" {STARTUP_ARG}");
    if command.encode_utf16().count() > 259 {
        return Err("the command exceeds the Windows sign-in entry limit".into());
    }
    Ok(command)
}

fn read(layout: &Layout) -> Result<Option<Startup>, String> {
    let path = layout.service_marker();
    read_private(&path, STARTUP_MAX)
        .map_err(|e| e.to_string())?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())))
        .transpose()
}

fn key_error(e: co::ERROR) -> String {
    format!("HKCU\\{RUN_KEY}\\{VALUE}: {e}")
}

fn current(key: &HKEY) -> Result<Option<RegistryValue>, String> {
    match key.RegQueryValueEx(Some(VALUE)) {
        Ok(value) => Ok(Some(value)),
        Err(co::ERROR::FILE_NOT_FOUND) => Ok(None),
        Err(e) => Err(key_error(e)),
    }
}

fn owned(value: &RegistryValue, registration: &Startup) -> bool {
    matches!(value, RegistryValue::Sz(s) if s == &registration.command)
}

pub(crate) fn register(layout: &Layout, unit: &Unit<'_>) -> Result<(), String> {
    if unit.command != layout.command {
        return Err("Windows sign-in must point to the installed facade".into());
    }
    let key = HKEY::CURRENT_USER
        .RegCreateKeyEx(
            RUN_KEY,
            None,
            co::REG_OPTION::NON_VOLATILE,
            co::KEY::QUERY_VALUE | co::KEY::SET_VALUE,
            None,
        )
        .map_err(key_error)?
        .0;
    let command = registration(layout)?;
    if let Some(value) = current(&key)?
        && !read(layout)?.is_some_and(|s| owned(&value, &s))
    {
        return Err(format!(
            "HKCU\\{RUN_KEY}\\{VALUE} is not owned by this installation"
        ));
    }
    let dirs = PATH_ENV
        .iter()
        .filter_map(|name| std::env::var(name).ok().map(|v| ((*name).to_string(), v)))
        .collect();
    let startup = Startup {
        command: command.clone(),
        path: unit.path.into(),
        env_file: unit.env_file.to_path_buf(),
        credentials: unit.credentials.to_vec(),
        dirs,
    };
    let bytes = serde_json::to_vec(&startup).map_err(|e| e.to_string())?;
    write_atomic(&layout.service_marker(), &bytes).map_err(|e| e.to_string())?;
    key.RegSetValueEx(Some(VALUE), RegistryValue::Sz(command))
        .map_err(key_error)
}

pub(crate) fn enable(layout: &Layout, unit: &Unit<'_>) -> Result<PathBuf, String> {
    register(layout, unit)?;
    start_registered(layout)?;
    Ok(layout.service_marker())
}

pub(crate) fn refresh(layout: &Layout, unit: &Unit<'_>) -> Result<Option<PathBuf>, String> {
    if read(layout)?.is_none() {
        return Ok(None);
    }
    register(layout, unit)?;
    Ok(Some(layout.service_marker()))
}

pub(crate) fn disable(layout: &Layout) -> std::future::Ready<Result<Option<PathBuf>, String>> {
    std::future::ready(remove_startup(layout))
}

fn remove_startup(layout: &Layout) -> Result<Option<PathBuf>, String> {
    if layout.package.is_some() {
        return Ok(None);
    }
    let Some(startup) = read(layout)? else {
        return Ok(None);
    };
    match HKEY::CURRENT_USER.RegOpenKeyEx(
        Some(RUN_KEY),
        co::REG_OPTION::default(),
        co::KEY::QUERY_VALUE | co::KEY::SET_VALUE,
    ) {
        Ok(key) => {
            if let Some(value) = current(&key)? {
                if !owned(&value, &startup) {
                    return Err(format!(
                        "HKCU\\{RUN_KEY}\\{VALUE} was replaced; it was not removed"
                    ));
                }
                key.RegDeleteValue(Some(VALUE)).map_err(key_error)?;
            }
        }
        Err(co::ERROR::FILE_NOT_FOUND) => {}
        Err(e) => return Err(key_error(e)),
    }
    let path = layout.service_marker();
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(Some(path)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Some(path)),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub(crate) fn start_registered(layout: &Layout) -> Result<(), String> {
    let startup = read(layout)?.ok_or("Windows sign-in startup has not been enabled")?;
    if startup.command != registration(layout)? {
        return Err("the Windows sign-in entry names a different installation".into());
    }
    let version = layout
        .current_version()
        .ok_or("there is no active release")?;
    let record = layout
        .record(&version)
        .ok_or_else(|| format!("version {version} has no record"))?;
    crate::sys::install::verify_files(layout, &record)?;
    let binary = layout.binary_of(&version);
    let bytes = read_private(&startup.env_file, ENV_FILE_MAX)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{} is missing", startup.env_file.display()))?;
    let text = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
    let mut command = Command::new(binary);
    command.arg("hub").env("PATH", &startup.path);
    for (name, value) in &startup.dirs {
        if PATH_ENV.contains(&name.as_str()) {
            command.env(name, value);
        }
    }
    for line in text.lines() {
        if let Some((name, value)) = line.split_once('=')
            && startup.credentials.iter().any(|key| key == name)
            && plain_value(value)
        {
            command.env(name, value);
        }
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()
        .map(drop)
        .map_err(|e| format!("the hub did not start: {e}"))
}

/// There is no service manager to restart the live hub. The hub does it itself.
pub(crate) fn restart() -> std::future::Ready<Option<Result<(), String>>> {
    std::future::ready(None)
}
