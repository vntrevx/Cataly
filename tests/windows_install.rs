//! Native Windows installation: signed assets, a durable activation, and safe removal.

#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

#[cfg(debug_assertions)]
use serde_json::Value;

use support::release::{SEED, V1, key_hex, sign_folder, text};
use support::{BIN, TempRoot};

struct Install {
    dir: TempRoot,
    signed: PathBuf,
    extension: Vec<u8>,
}

impl Install {
    fn new() -> Self {
        let dir = TempRoot::new("cy-windows-install");
        let signed = dir.join("signed");
        std::fs::create_dir(&signed).unwrap();
        std::fs::copy(BIN, signed.join(format!("cataly-{V1}-windows-x64"))).unwrap();
        let output = Self::command_in(&dir, Path::new(BIN))
            .arg("extension")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        std::fs::write(signed.join(format!("cataly-{V1}.ts")), &output.stdout).unwrap();
        sign_folder(&signed, SEED);
        Self {
            dir,
            signed,
            extension: output.stdout,
        }
    }

    fn command_in(dir: &Path, exe: &Path) -> Command {
        let mut cmd = Command::new(exe);
        cmd.env("HOME", dir.join("home"))
            .env("USERPROFILE", dir.join("home"))
            .env("APPDATA", dir.join("roaming"))
            .env("LOCALAPPDATA", dir.join("local"))
            .env("PI_CODING_AGENT_DIR", dir.join("omp-agent"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("XDG_RUNTIME_DIR", dir.join("runtime"))
            .env("CATALY_RELEASE_KEY", key_hex())
            .env("PATH", "")
            .env_remove("CATALY_SOCKET")
            .env_remove("CATALY_FAULT");
        cmd
    }

    fn root(&self) -> PathBuf {
        self.dir.join("local/Cataly")
    }

    fn facade(&self) -> PathBuf {
        self.root().join("bin/cataly.exe")
    }

    fn bridge(&self) -> PathBuf {
        self.dir.join("omp-agent/extensions/cataly.ts")
    }

    fn install(&self) -> Command {
        let mut cmd = Self::command_in(&self.dir, Path::new(BIN));
        cmd.args(["install", "--no-path", "--from"])
            .arg(&self.signed);
        cmd
    }

    fn installed(&self, args: &[&str]) -> Output {
        Self::command_in(&self.dir, &self.facade())
            .args(args)
            .output()
            .unwrap()
    }
}

#[test]
#[cfg(debug_assertions)]
fn a_crash_between_activation_and_extension_publication_repairs_from_the_signed_version() {
    let i = Install::new();
    let interrupted = i
        .install()
        .env("CATALY_FAULT", "install-windows-current")
        .output()
        .unwrap();
    assert!(!interrupted.status.success());
    assert_eq!(
        std::fs::read(i.root().join("current")).unwrap(),
        V1.as_bytes()
    );
    assert!(i.facade().is_file());
    assert!(!i.bridge().exists(), "publication not yet reached");

    let inspected = i.installed(&["status", "--install", "--json"]);
    assert!(inspected.status.success(), "{}", text(&inspected));
    let installation: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(installation["current"]["version"], V1);
    assert_eq!(std::fs::read(i.bridge()).unwrap(), i.extension);
    assert!(
        !i.dir.join("state/cataly").exists(),
        "install must not start the hub"
    );

    let report = i.installed(&["version", "--json"]);
    assert!(report.status.success(), "{}", text(&report));
    let version: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(version["version"], V1);
    assert_eq!(version["target"], "windows-x64");
}

#[test]
fn windows_bootstrap_refuses_altered_assets_and_uninstall_preserves_owner_files() {
    let i = Install::new();
    let asset = i.signed.join(format!("cataly-{V1}.ts"));
    std::fs::write(&asset, b"modified signed asset").unwrap();
    let rejected = i.install().output().unwrap();
    assert!(!rejected.status.success());
    assert!(
        text(&rejected).contains("does not match"),
        "{}",
        text(&rejected)
    );
    assert!(!i.facade().exists());
    assert!(!i.bridge().exists());

    std::fs::write(&asset, &i.extension).unwrap();
    let installed = i.install().output().unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    let config = i.dir.join("config/cataly/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, b"# my settings").unwrap();
    let state = i.dir.join("state/cataly/owner.txt");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    std::fs::write(&state, b"my state").unwrap();
    std::fs::write(i.bridge(), b"my replacement extension").unwrap();
    let removed = i.installed(&["uninstall"]);
    assert!(removed.status.success(), "{}", text(&removed));
    let local = i.dir.join("local");
    let pending = || {
        i.root().exists()
            || std::fs::read_dir(&local).unwrap().flatten().any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".cataly-retired-")
            })
    };
    let until = Instant::now() + Duration::from_secs(10);
    while pending() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !pending(),
        "uninstaller did not remove {}",
        i.root().display()
    );
    assert_eq!(std::fs::read(config).unwrap(), b"# my settings");
    assert_eq!(std::fs::read(state).unwrap(), b"my state");
    assert_eq!(
        std::fs::read(i.bridge()).unwrap(),
        b"my replacement extension"
    );
}
