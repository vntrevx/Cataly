//! npm and Bun installs: the `cataly` launcher under Node and Bun (arguments, standard streams,
//! exit status, signals, a missing platform package), and a binary that runs from a package
//! folder: it links its extension, writes a user service that runs it from that folder, and
//! `cataly update` upgrades it through a fake npm or Bun with the ordered hub stop and restart.
//! Everything runs in a temporary home and package prefix.

#![cfg(any(unix, all(windows, target_arch = "x86_64")))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

#[cfg(windows)]
#[path = "package/windows.rs"]
mod windows;

#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};

use support::BIN;
#[cfg(unix)]
use support::github::FakeGithub;
#[cfg(unix)]
use support::release::{
    V1, bump, copy_tree, hub_version, release, stop_hub, target, text, trust_test_key, variant,
    with_env,
};
#[cfg(unix)]
use support::{TestHub, path_without_omp};

#[test]
#[cfg(unix)]
fn npm_pack_preserves_readme_links_and_targets_only_apple_silicon_on_macos() {
    let root = support::TempRoot::new("cy-readme");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"));
    std::fs::create_dir(root.join("scripts")).unwrap();
    std::fs::copy(
        source.join("scripts/npm-pack.sh"),
        root.join("scripts/npm-pack.sh"),
    )
    .unwrap();
    std::fs::copy(source.join("LICENSE"), root.join("LICENSE")).unwrap();
    copy_tree(&source.join("npm"), &root.join("npm"));

    let readme = r##"[upgrade](docs/config.md#names-in-0211)
<a href="docs/config.md#names-in-0211">upgrade</a>
<img src="docs/flow-light.svg" srcset="docs/flow-dark.svg#diagram">
[license](LICENSE)
[external](https://example.com/file#section)
<a href="https://example.com/file#section"><img src="https://example.com/icon.svg"></a>
[anchor](#get-started)
<a href="#get-started">start</a>
<img src="//example.com/image.svg">
"##;
    std::fs::write(root.join("README.md"), readme).unwrap();
    let out = root.join("out");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("cataly-9.9.9.ts"), "export {};").unwrap();
    std::fs::write(out.join("THIRD-PARTY-NOTICES-darwin-arm64.txt"), "notices").unwrap();
    std::fs::write(out.join("binary"), "#!/bin/sh\necho arm64\n").unwrap();
    let pack = |target: &str| {
        Command::new("sh")
            .args(["scripts/npm-pack.sh", "9.9.9"])
            .arg(&out)
            .arg(format!("{target}=out/binary"))
            .current_dir(&*root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &*root)
            .env("TMPDIR", &*root)
            .env("NPM_CONFIG_CACHE", root.join("npm-cache"))
            .env("NPM_CONFIG_UPDATE_NOTIFIER", "false")
            .output()
            .unwrap()
    };
    let rejected = pack("darwin-x64");
    assert!(!rejected.status.success());
    assert!(text(&rejected).contains("not a release target"));
    let packed = pack("darwin-arm64");
    assert!(packed.status.success(), "{}", text(&packed));

    let unpack = |name: &str| {
        let dir = out.join("node_modules").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let result = Command::new("tar")
            .arg("-xzf")
            .arg(out.join(format!("{name}-9.9.9.tgz")))
            .arg("--strip-components=1")
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", text(&result));
        dir
    };
    let launcher = unpack("cataly");
    unpack("cataly-darwin-arm64");
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(launcher.join("package.json")).unwrap()).unwrap();
    assert_eq!(
        manifest["optionalDependencies"],
        serde_json::json!({"cataly-darwin-arm64": "9.9.9"})
    );

    assert_macos_launcher(&launcher);

    assert_eq!(
        std::fs::read_to_string(launcher.join("README.md")).unwrap(),
        r##"[upgrade](https://github.com/vntrevx/Cataly/blob/main/docs/config.md#names-in-0211)
<a href="https://github.com/vntrevx/Cataly/blob/main/docs/config.md#names-in-0211">upgrade</a>
<img src="https://raw.githubusercontent.com/vntrevx/Cataly/main/docs/flow-light.svg" srcset="https://raw.githubusercontent.com/vntrevx/Cataly/main/docs/flow-dark.svg#diagram">
[license](https://github.com/vntrevx/Cataly/blob/main/LICENSE)
[external](https://example.com/file#section)
<a href="https://example.com/file#section"><img src="https://example.com/icon.svg"></a>
[anchor](#get-started)
<a href="#get-started">start</a>
<img src="//example.com/image.svg">
"##
    );
    assert_eq!(
        std::fs::read_to_string(root.join("README.md")).unwrap(),
        readme
    );
}

/// Even with the Apple Silicon package installed, an Intel runtime must not run it.
#[cfg(unix)]
fn assert_macos_launcher(launcher: &Path) {
    let run = |arch: &str| {
        Command::new("node")
            .args([
                "-e",
                "Object.defineProperties(process, {
                    platform: {value: 'darwin'}, arch: {value: process.argv[1]}
                }); require('./bin/cataly.js');",
                arch,
            ])
            .current_dir(launcher)
            .output()
            .unwrap()
    };
    let arm = run("arm64");
    assert!(arm.status.success(), "{}", text(&arm));
    assert_eq!(arm.stdout, b"arm64\n");
    let intel = run("x64");
    assert_eq!(intel.status.code(), Some(1), "{}", text(&intel));
    assert_eq!(intel.stdout, b"");
    let error = String::from_utf8_lossy(&intel.stderr);
    assert!(
        error.contains("darwin x64") && error.contains("Apple Silicon"),
        "{error}"
    );
}

#[cfg(unix)]
fn executable(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A global npm prefix holding the launcher with no platform package installed yet.
fn launcher_files(root: &Path) -> (PathBuf, PathBuf) {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("npm/cataly");
    let package = root.join("lib/node_modules/cataly");
    std::fs::create_dir_all(package.join("bin")).unwrap();
    std::fs::copy(repo.join("package.json"), package.join("package.json")).unwrap();
    let launcher = package.join("bin/cataly.js");
    std::fs::copy(repo.join("bin/cataly.js"), &launcher).unwrap();
    (package, launcher)
}

/// Installs the POSIX process/signal fixture as the platform package when requested.
#[cfg(unix)]
fn launcher_prefix(root: &Path, binary_script: &str, platform: bool) -> PathBuf {
    let (package, launcher) = launcher_files(root);
    if platform {
        let dir = package.join(format!("node_modules/cataly-{}", target()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            format!("{{\"name\":\"cataly-{}\",\"version\":\"0.0.0\"}}", target()),
        )
        .unwrap();
        executable(&dir.join("cataly"), binary_script);
    }
    launcher
}

fn launch(runtime: &str, launcher: &Path, args: &[&str]) -> Output {
    Command::new(runtime)
        .arg(launcher)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// A preload that holds the launcher for a second right after it starts the binary.
#[cfg(unix)]
const SLOW_SPAWN: &str = "const cp = require(\"node:child_process\");\n\
    const spawn = cp.spawn;\n\
    cp.spawn = (...args) => {\n\
    \tconst child = spawn(...args);\n\
    \tcp.spawnSync(\"sleep\", [\"1\"]);\n\
    \treturn child;\n\
    };\n";

/// Starts the launcher with the binary's `wait` (with `preload` loaded first), sends the launcher
/// a TERM once the binary is ready, and checks that the binary got it and its status is the
/// launcher's. A TERM that ends the launcher instead fails within 20 s, the binary killed.
#[cfg(unix)]
fn term_reaches_the_binary(runtime: &str, launcher: &Path, preload: Option<&Path>) {
    let mut command = Command::new(runtime);
    if let Some(preload) = preload {
        command
            .arg(if runtime == "bun" {
                "--preload"
            } else {
                "--require"
            })
            .arg(preload);
    }
    let mut child = command
        .arg(launcher)
        .arg("wait")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Lines are read off this thread, so a binary left running cannot block the test.
    let stdout = child.stdout.take().unwrap();
    let (tx, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let next = || lines.recv_timeout(Duration::from_secs(20)).ok();
    let deadline = Instant::now() + Duration::from_secs(20);
    while next().as_deref() != Some("ready") {
        assert!(
            Instant::now() < deadline,
            "{runtime}: the binary never got ready"
        );
    }
    Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    let status = child.wait().unwrap();
    let said = next();
    if said.as_deref() != Some("got-term") {
        // The binary still runs: end it, so it does not outlive the test.
        let package = launcher.parent().unwrap().parent().unwrap();
        let _ = Command::new("pkill")
            .args(["-KILL", "-f", &package.display().to_string()])
            .status();
    }
    assert_eq!(
        said.as_deref(),
        Some("got-term"),
        "{runtime} {preload:?}: {status}"
    );
    assert_eq!(status.code(), Some(3), "{runtime} {preload:?}");
}

#[test]
#[cfg(unix)]
fn the_launcher_runs_the_platform_binary_under_node_and_bun() {
    let root = support::TempRoot::new("cy-launch");
    let script = "#!/bin/sh\nprintf 'args:%s|' \"$@\"\necho\necho to-stderr >&2\n\
                  case \"$1\" in\nexit) exit \"$2\" ;;\nsignal) kill -TERM $$ ;;\n\
                  wait) trap 'echo got-term; exit 3' TERM; echo ready; while :; do sleep 0.05; done ;;\n\
                  esac\n";
    let launcher = launcher_prefix(&root.join("with"), script, true);
    let missing = launcher_prefix(&root.join("without"), script, false);
    for runtime in ["node", "bun"] {
        let out = launch(runtime, &launcher, &["a", "b c"]);
        assert!(out.status.success(), "{runtime}: {}", text(&out));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "args:a|args:b c|\n",
            "{runtime}"
        );
        assert_eq!(String::from_utf8_lossy(&out.stderr), "to-stderr\n");

        let out = launch(runtime, &launcher, &["exit", "7"]);
        assert_eq!(out.status.code(), Some(7), "{runtime}: {}", text(&out));

        let out = launch(runtime, &launcher, &["signal"]);
        assert!(
            out.status.signal() == Some(15) || out.status.code() == Some(143),
            "{runtime}: {}",
            text(&out)
        );

        // A TERM sent to the launcher reaches the binary, which decides how it ends.
        term_reaches_the_binary(runtime, &launcher, None);
        // Also one sent while the launcher has not gone on after starting the binary (a busy
        // machine): the preload holds it there for a second, and the binary is ready meanwhile.
        let slow = root.join("slow-spawn.js");
        std::fs::write(&slow, SLOW_SPAWN).unwrap();
        term_reaches_the_binary(runtime, &launcher, Some(&slow));

        let out = launch(runtime, &missing, &["version"]);
        assert_eq!(out.status.code(), Some(1), "{runtime}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(
            said.contains(&format!("cataly-{} is not installed", target())),
            "{runtime}: {said}"
        );
    }
}

#[test]
#[cfg(all(windows, target_arch = "x86_64"))]
fn the_launcher_runs_the_windows_exe_under_node_and_bun() {
    let root = support::TempRoot::new("cy-launch");
    let (package, launcher) = launcher_files(&root.join("with"));
    let (_, missing) = launcher_files(&root.join("without"));
    let platform = package.join("node_modules/cataly-windows-x64");
    std::fs::create_dir_all(&platform).unwrap();
    std::fs::write(
        platform.join("package.json"),
        r#"{"name":"cataly-windows-x64","version":"0.0.0"}"#,
    )
    .unwrap();
    let exe = platform.join("cataly.exe");
    std::fs::copy(BIN, &exe).unwrap();
    for runtime in ["node", "bun"] {
        for (args, code) in [(&["version", "--json"][..], 0), (&["not a command"][..], 2)] {
            let direct = Command::new(&exe).args(args).output().unwrap();
            let out = launch(runtime, &launcher, args);
            assert_eq!(out.status.code(), Some(code), "{runtime}: {out:?}");
            assert_eq!(out.stdout, direct.stdout, "{runtime}");
            assert_eq!(out.stderr, direct.stderr, "{runtime}");
        }
        let out = launch(runtime, &missing, &["version"]);
        assert_eq!(out.status.code(), Some(1), "{runtime}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("cataly-windows-x64 is not installed"),
            "{runtime}: {out:?}"
        );
    }
}

/// The sandbox's PATH with the fake tools in `<root>/bin` first.
#[cfg(unix)]
fn fake_path(hub: &TestHub) -> PathBuf {
    let mut path = std::ffi::OsString::from(hub.root.join("bin"));
    path.push(":");
    path.push(path_without_omp());
    PathBuf::from(path)
}

/// This build of Cataly in a package folder, with its extension, as npm or Bun leaves it.
#[cfg(unix)]
fn place_package(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let binary = dir.join("cataly");
    // `cp`, a child, writes the copy: one this process opened for writing could still be open in
    // a child another test forked and has not yet exec'd, and running it would fail with "Text
    // file busy".
    assert!(
        Command::new("cp")
            .arg(BIN)
            .arg(&binary)
            .status()
            .unwrap()
            .success()
    );
    let ext = Command::new(BIN).arg("extension").output().unwrap();
    std::fs::write(dir.join("cataly.ts"), ext.stdout).unwrap();
    binary
}

/// A fake package manager at `<root>/bin/<name>`: it logs its arguments and its `BUN_INSTALL`,
/// refuses anything but `expect <spec>` while `<root>/fail` exists or for an unknown version, and
/// otherwise puts the build of that version into `dir`, as a global install would.
#[cfg(unix)]
fn fake_manager(hub: &TestHub, name: &str, expect: &str, dir: &Path, builds: &[(&str, &Path)]) {
    let cases = builds.iter().fold(String::new(), |mut s, (v, path)| {
        use std::fmt::Write as _;
        let _ = writeln!(s, "'{expect} cataly@{v}') src='{}' ;;", path.display());
        s
    });
    let script = format!(
        "#!/bin/sh\nroot='{root}'\ndir='{dir}'\n\
         echo \"$* BUN_INSTALL=${{BUN_INSTALL:-}}\" >> \"$root/{name}.log\"\n\
         if [ -e \"$root/fail\" ]; then echo 'registry down' >&2; exit 1; fi\n\
         case \"$*\" in\n{cases}*) echo \"unexpected: $*\" >&2; exit 9 ;;\nesac\n\
         cp \"$src\" \"$dir/cataly.part\" && mv \"$dir/cataly.part\" \"$dir/cataly\"\n\
         \"$dir/cataly\" extension > \"$dir/cataly.ts\"\n",
        root = hub.root.display(),
        dir = dir.display(),
    );
    executable(&hub.root.join("bin").join(name), &script);
}

#[cfg(unix)]
fn run_with(hub: &TestHub, program: &Path, args: &[&str]) -> Output {
    with_env(hub, program)
        .env("PATH", fake_path(hub))
        .args(args)
        .output()
        .unwrap()
}

#[cfg(unix)]
fn extension_link(hub: &TestHub) -> PathBuf {
    hub.root.join("home/.omp/agent/extensions/cataly.ts")
}

/// A hub running from an npm package links its extension; `cataly update` stops it in order, has
/// npm install the release's version into the same prefix, starts the new binary from the same
/// path and waits for it to answer with the new version.
#[test]
#[cfg(unix)]
fn an_npm_install_updates_through_npm_and_restarts_the_hub() {
    let v2 = bump(V1, 1);
    let github = FakeGithub::start();
    let mut hub = TestHub::new(&format!(
        "[update]\napi_base = \"{}\"\ncheck = false\n",
        github.base()
    ));
    trust_test_key(&mut hub);
    let new = variant(&v2, false);
    github.publish(&format!("v{v2}"), release(&hub.root.join("r2"), &new, &v2));
    // The binary finds its package through its canonical path; macOS's `/tmp` is a symlink.
    let prefix = std::fs::canonicalize(&hub.root).unwrap().join("npm");
    let dir = prefix.join(format!(
        "lib/node_modules/cataly/node_modules/cataly-{}",
        target()
    ));
    let binary = place_package(&dir);
    let expect = format!("install --global --prefix {}", prefix.display());
    fake_manager(
        &hub,
        "npm",
        &expect,
        &dir,
        &[(V1, Path::new(BIN)), (&v2, &new)],
    );

    let mut first = with_env(&hub, &binary)
        .env("PATH", fake_path(&hub))
        .arg("hub")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    hub.until(Duration::from_secs(30), || {
        (hub_version(&hub).as_deref() == Some(V1)).then_some(())
    });
    assert_eq!(
        std::fs::read_link(extension_link(&hub)).unwrap(),
        dir.join("cataly.ts"),
        "the hub linked its package's extension"
    );

    let out = run_with(&hub, &binary, &["update"]);
    assert!(out.status.success(), "{}", text(&out));
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains(&format!("cataly {V1} -> {v2}")), "{said}");
    assert!(
        said.contains(&format!("npm(으)로 cataly {v2}을(를) 설치하는 중입니다.")),
        "{said}"
    );
    assert!(
        first.wait().unwrap().success(),
        "the old hub stopped in order"
    );
    assert_eq!(hub_version(&hub).as_deref(), Some(v2.as_str()));
    let log = std::fs::read_to_string(hub.root.join("npm.log")).unwrap();
    assert_eq!(
        log.lines().collect::<Vec<_>>(),
        [format!("{expect} cataly@{v2} BUN_INSTALL=")]
    );
    let out = run_with(&hub, &binary, &["version", "--json"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains(&v2));
    assert_eq!(
        std::fs::read_link(extension_link(&hub)).unwrap(),
        dir.join("cataly.ts"),
        "the link still holds, now to the new extension"
    );

    let out = run_with(&hub, &binary, &["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(&format!("cataly {v2} 버전이 최신입니다")),
        "{}",
        text(&out)
    );
    stop_hub(&hub);
}

/// A Bun install: a failing `bun add` changes nothing; a working one installs into the same
/// `BUN_INSTALL`. Rollback is refused with the command to use, the service runs the binary from
/// the package folder, and uninstall removes the extension link and names `bun remove`.
#[test]
#[cfg(unix)]
fn a_bun_install_updates_through_bun() {
    let v2 = bump(V1, 1);
    let github = FakeGithub::start();
    // In English: the npm case above speaks the default Korean.
    let mut hub = TestHub::new(&format!(
        "[hub]\nlanguage = \"en\"\n[update]\napi_base = \"{}\"\ncheck = false\n",
        github.base()
    ));
    trust_test_key(&mut hub);
    hub.install_fake("omp");
    // Both service managers are fakes: on macOS a real `launchctl` would start the hub. launchd
    // has no job loaded.
    for manager in ["systemctl", "launchctl"] {
        executable(
            &hub.root.join("bin").join(manager),
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/manager.log\"\n\
             if [ \"$1\" = print ]; then exit 113; fi\n",
        );
    }
    let new = variant(&v2, false);
    github.publish(&format!("v{v2}"), release(&hub.root.join("r2"), &new, &v2));
    let home = std::fs::canonicalize(&hub.root).unwrap().join("bun");
    let dir = home.join(format!("install/global/node_modules/cataly-{}", target()));
    let binary = place_package(&dir);
    fake_manager(&hub, "bun", "add --global", &dir, &[(&v2, &new)]);

    std::fs::write(hub.root.join("fail"), "").unwrap();
    let out = run_with(&hub, &binary, &["update"]);
    assert_eq!(out.status.code(), Some(6), "held: {}", text(&out));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.starts_with("cataly: held: ")
            && said.contains("registry down")
            && said.contains("nothing changed"),
        "{said}"
    );
    std::fs::remove_file(hub.root.join("fail")).unwrap();

    let out = run_with(&hub, &binary, &["update", "--no-restart"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(&format!("cataly {V1} -> {v2}")),
        "{}",
        text(&out)
    );
    let log = std::fs::read_to_string(hub.root.join("bun.log")).unwrap();
    assert_eq!(
        log.lines().last().unwrap(),
        format!("add --global cataly@{v2} BUN_INSTALL={}", home.display())
    );
    let out = run_with(&hub, &binary, &["version", "--json"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains(&v2));

    let out = run_with(&hub, &binary, &["rollback"]);
    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("bun add --global cataly@<version>"),
        "{}",
        text(&out)
    );

    // The service Cataly created runs the package's binary, a path the next upgrade keeps.
    let root = hub.root.join("home/.local/share/cataly");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("service"), service_file(&hub)).unwrap();
    let out = run_with(&hub, &binary, &["service", "refresh"]);
    assert!(out.status.success(), "{}", text(&out));
    let definition = std::fs::read_to_string(service_file(&hub)).unwrap();
    if cfg!(target_os = "linux") {
        assert!(
            definition.contains(&format!("ExecStart={} hub\n", binary.display())),
            "{definition}"
        );
    } else {
        assert!(
            definition.contains(&format!("<string>{}</string></array>", binary.display())),
            "{definition}"
        );
    }
    std::fs::remove_file(root.join("service")).unwrap();

    std::fs::create_dir_all(extension_link(&hub).parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(dir.join("cataly.ts"), extension_link(&hub)).unwrap();
    let out = run_with(&hub, &binary, &["uninstall"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("bun remove --global cataly"),
        "{}",
        text(&out)
    );
    assert!(std::fs::symlink_metadata(extension_link(&hub)).is_err());
    assert!(binary.exists(), "the package manager's files are its own");
}

/// `cataly update --no-restart` replaces the package's bridge under the running hub. That hub
/// refuses to start a chat and says to restart it, `status --install` names both versions, and an
/// ordinary `cataly update` finishes the switch.
#[test]
#[cfg(unix)]
fn an_old_hub_over_a_newer_package_names_the_restart() {
    let v2 = bump(V1, 1);
    let github = FakeGithub::start();
    let mut hub = TestHub::new(&format!(
        "[hub]\nlanguage = \"en\"\n[cataly]\nmodel = \"fake/chat\"\nautostart = false\n\
         [update]\napi_base = \"{}\"\ncheck = false\n",
        github.base()
    ));
    trust_test_key(&mut hub);
    hub.install_fake("omp");
    hub.fixture("omp", "rpc", Some(""));
    let new = variant(&v2, false);
    github.publish(&format!("v{v2}"), release(&hub.root.join("r2"), &new, &v2));
    let home = std::fs::canonicalize(&hub.root).unwrap().join("bun");
    let dir = home.join(format!("install/global/node_modules/cataly-{}", target()));
    let binary = place_package(&dir);
    fake_manager(&hub, "bun", "add --global", &dir, &[(&v2, &new)]);
    let mut first = with_env(&hub, &binary)
        .env("PATH", fake_path(&hub))
        .arg("hub")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The hub answers status before it can check the bridge on chat start.
    hub.until(Duration::from_secs(30), || {
        (hub_version(&hub).as_deref() == Some(V1)
            && hub.json(&["status", "--json"])["omp"]["meets_minimum"] == true)
            .then_some(())
    });
    let out = run_with(&hub, &binary, &["update", "--no-restart"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(hub_version(&hub).as_deref(), Some(V1));

    let out = run_with(&hub, &binary, &["chat", "start"]);
    assert!(!out.status.success(), "{}", text(&out));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains(&format!("file declares VERSION {v2}, this binary is {V1}"))
            && said.contains("restart the hub"),
        "{said}"
    );
    let out = run_with(&hub, &binary, &["status", "--install", "--json"]);
    assert!(!out.status.success(), "{}", text(&out));
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["current"]["version"], v2.as_str(), "{status}");
    assert_eq!(status["manager"], "bun", "{status}");
    let problems = status["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1, "{status}");
    assert!(
        problems[0]["what"].as_str().unwrap().contains(V1),
        "{status}"
    );

    let out = run_with(&hub, &binary, &["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(first.wait().unwrap().success());
    assert_eq!(hub_version(&hub).as_deref(), Some(v2.as_str()));
    let out = run_with(&hub, &binary, &["status", "--install"]);
    assert!(out.status.success(), "{}", text(&out));
    stop_hub(&hub);
}

/// The service definition file of a test hub's home, as `cataly service enable` records it.
#[cfg(unix)]
fn service_file(hub: &TestHub) -> String {
    let file = if cfg!(target_os = "macos") {
        "home/Library/LaunchAgents/dev.cataly.hub.plist"
    } else {
        "config/systemd/user/cataly.service"
    };
    hub.root.join(file).display().to_string()
}

#[cfg(unix)]
mod update_safety {
    use std::ffi::OsStr;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Output, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::{executable, fake_path, place_package, service_file};
    use crate::support::discord::FakeDiscord;
    use crate::support::github::FakeGithub;
    use crate::support::release::{
        V1, bump, hub_version, stop_hub, target, text, trust_test_key, with_env,
    };
    use crate::support::{BIN, LeadBridge, TestHub, patience, toml_path};

    const OWNER: &str = "400000000000000001";
    const CH: &str = "600000000000000001";

    #[derive(Clone, Copy, Debug)]
    enum StartupCase {
        StopFails,
        FloorUnknown,
        FloorExceeded,
        FloorCompatible,
        /// The new hub crashed: no socket, a free lock, and its restart 5 s away.
        PendingRestart,
        /// As `PendingRestart`, with a service manager that no longer answers.
        StopUnconfirmed,
        /// The new hub crashed with no service of Cataly's to restart it.
        Detached,
        /// A replacement tries to start just as the service manager receives the stop request.
        RacingRestart,
        /// As `PendingRestart`, with a hub started in another terminal while npm puts the earlier
        /// version back.
        SecondTerminal,
        /// As `PendingRestart`, with an npm that cannot put the earlier version back.
        ReinstallFails,
        /// The new version's `service refresh` refuses the config, naming its path and a proxy
        /// whose value holds a line break.
        RefreshRefused,
        /// As `RefreshRefused`, with more output than is kept, cut inside the proxy's value.
        RefreshCut,
        PreStartBadReport,
        NoRestart,
    }

    /// A package manager setting no output may show.
    const PROXY: &str = "http://mask-u:mask-one@h.invalid:1\nmask-two";

    /// Whether `case` leaves a failed new hub that still answers.
    fn failed_hub_answers(case: StartupCase) -> bool {
        matches!(
            case,
            StartupCase::StopFails
                | StartupCase::FloorUnknown
                | StartupCase::FloorExceeded
                | StartupCase::FloorCompatible
        )
    }

    #[derive(Clone, Copy)]
    enum Trigger {
        Auto,
        Manual,
    }

    #[derive(Clone, Copy)]
    struct HubEnvCase {
        service: bool,
        trigger: Trigger,
        with_values: bool,
    }

    fn publish_metadata(github: &FakeGithub, root: &Path, version: &str) {
        let dir = root.join("release-meta");
        std::fs::create_dir_all(&dir).unwrap();
        let assets = [
            "SHA256SUMS".to_string(),
            "SHA256SUMS.sig".to_string(),
            crate::support::release::binary_name(version),
            format!("cataly-{version}.ts"),
        ];
        for name in assets {
            std::fs::write(dir.join(name), []).unwrap();
        }
        github.publish(&format!("v{version}"), dir);
    }

    fn package_layout(hub: &TestHub) -> (PathBuf, PathBuf, PathBuf) {
        let prefix = std::fs::canonicalize(&hub.root).unwrap().join("npm");
        let rel = format!("lib/node_modules/cataly/node_modules/cataly-{}", target());
        let dir = prefix.join(rel);
        let binary = place_package(&dir);
        (prefix, dir, binary)
    }

    fn spawn_hub(hub: &TestHub, binary: &Path, extra_env: &[(&str, &OsStr)]) -> Child {
        let mut cmd = with_env(hub, binary);
        cmd.env("PATH", fake_path(hub))
            .arg("hub")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for &(key, val) in extra_env {
            cmd.env(key, val);
        }
        cmd.spawn().unwrap()
    }

    fn hub_pid(hub: &TestHub) -> Option<u64> {
        let reply = hub.try_request(r#"{"v":1,"id":1,"method":"status","params":{}}"#)?;
        let v: Value = serde_json::from_str(&reply).ok()?;
        v["ok"]["pid"].as_u64()
    }

    #[test]
    fn another_service_definition_holds_the_package_update_before_stop_or_install() {
        let github = FakeGithub::start();
        let hub = TestHub::new(&format!(
            "[update]\napi_base = \"{}\"\ncheck = false\n",
            github.base()
        ));
        hub.install_fake("omp");
        publish_metadata(&github, &hub.root, &bump(V1, 1));
        let (_, _, binary) = package_layout(&hub);
        for program in ["npm", "systemctl", "launchctl"] {
            executable(
                &hub.root.join("bin").join(program),
                "#!/bin/sh\necho called >> \"$HOME/calls\"\nexit 1\n",
            );
        }
        let first = Reaped(spawn_hub(&hub, &binary, &[]));
        hub.until(Duration::from_secs(30), || {
            (hub_version(&hub).as_deref() == Some(V1)).then_some(())
        });
        mark_service(&hub);
        let other = hub.root.join("other/cataly.service");
        std::fs::write(
            hub.root.join("home/.local/share/cataly/service"),
            other.as_os_str().as_bytes(),
        )
        .unwrap();
        let out = super::run_with(&hub, &binary, &["update"]);
        assert_eq!(out.status.code(), Some(6), "{}", text(&out));
        let message = text(&out);
        assert!(message.contains(other.to_str().unwrap()), "{message}");
        assert_eq!(hub_pid(&hub), Some(u64::from(first.0.id())));
        assert!(!hub.root.join("home/calls").exists());
        stop_hub(&hub);
    }

    #[test]
    fn a_files_only_update_restarts_without_reinstalling_the_package() {
        let v2 = bump(V1, 1);
        let github = FakeGithub::start();
        let mut hub = TestHub::new(&format!(
            "[update]\napi_base = \"{}\"\ncheck = false\n",
            github.base()
        ));
        trust_test_key(&mut hub);
        publish_metadata(&github, &hub.root, &v2);
        let (prefix, dir, binary) = package_layout(&hub);
        let next = crate::support::release::variant(&v2, false);
        super::fake_manager(
            &hub,
            "npm",
            &format!("install --global --prefix {}", prefix.display()),
            &dir,
            &[(&v2, &next)],
        );
        let mut first = Reaped(spawn_hub(&hub, &binary, &[]));
        hub.until(Duration::from_secs(30), || {
            (hub_version(&hub).as_deref() == Some(V1)).then_some(())
        });
        let update = |args: &[&str]| {
            let out = super::run_with(&hub, &binary, args);
            assert!(out.status.success(), "{}", text(&out));
        };
        update(&["update", "--no-restart"]);
        update(&["update", "--no-restart"]);
        assert_eq!(hub_pid(&hub), Some(u64::from(first.0.id())));
        assert_eq!(hub_version(&hub).as_deref(), Some(V1));
        update(&["update"]);
        assert_eq!(hub_version(&hub).as_deref(), Some(v2.as_str()));
        assert!(first.0.wait().unwrap().success());
        let pid = hub_pid(&hub).unwrap();
        update(&["update"]);
        assert_eq!(hub_pid(&hub), Some(pid));
        stop_hub(&hub);
        update(&["update"]);
        assert_eq!(hub_pid(&hub), None);
        assert_eq!(
            lines_of(&hub.root.join("npm.log")),
            [format!(
                "install --global --prefix {} cataly@{v2} BUN_INSTALL=",
                prefix.display()
            )]
        );
    }

    fn lines_of(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn count_arg(argv: &[String], want: &str) -> usize {
        argv.iter().filter(|a| a.as_str() == want).count()
    }

    fn mark_service(hub: &TestHub) {
        use std::os::unix::fs::DirBuilderExt as _;
        let root = hub.root.join("home/.local/share/cataly");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .unwrap();
        std::fs::write(root.join("service"), service_file(hub)).unwrap();
    }

    /// Fakes of npm and of the service manager around a new version whose start always fails. Both
    /// write what changes something to `events.log`, in order. The failed start leaves a restart
    /// pending, as `Restart=on-failure` does: it counts as come (`restart`) when it is still
    /// pending while npm puts the earlier version back.
    fn install_startup_fakes(hub: &TestHub, prefix: &Path, dir: &Path, v2: &str, reported: &str) {
        let candidate = hub.root.join("v2-bin");
        let report = json!({
            "version": reported,
            "target": target(),
            "commit": "test",
            "omp_minimum": "",
            "extension_protocol": 1,
            "service_refresh": hub.root.join("refresh.err").exists(),
        });
        let root = hub.root.display();
        let candidate_script = format!(
            "#!/bin/sh\necho \"$*\" >> '{root}/argv.log'\n\
             case \"$1\" in\nversion) printf '%s\\n' '{report}' ;;\n\
             service) cat '{root}/refresh.err' >&2; exit 1 ;;\n\
             extension) printf 'export {{}};\\n' ;;\n*) exit 1 ;;\nesac\n"
        );
        executable(&candidate, &candidate_script);
        std::fs::write(hub.root.join("installed-version"), V1).unwrap();
        let pkg_dir = dir.display();
        let cand = candidate.display();
        let expect = format!("install --global --prefix {}", prefix.display());
        // Has the hook start a hub, as another terminal would, once, when the file `$1` asks for it.
        let other_hub = "other_hub() {\n\
             if [ ! -e \"$root/$1\" ]; then return; fi\n\
             mv \"$root/$1\" \"$root/other-ask\"\n\
             while [ ! -e \"$root/other-done\" ]; do sleep 0.01; done\n\
             }";
        let npm_script = format!(
            "#!/bin/sh\nset -eu\nroot='{root}'\ndir='{pkg_dir}'\n{other_hub}\n\
             echo \"$*\" >> \"$root/argv.log\"\n\
             case \"$*\" in\n'{expect} cataly@{V1}') ver='{V1}'; src='{BIN}' ;;\n\
             '{expect} cataly@{v2}') ver='{v2}'; src='{cand}' ;;\n\
             *) echo \"unexpected: $*\" >&2; exit 9 ;;\nesac\n\
             if [ -e \"$root/restart-pending\" ]; then echo restart >> \"$root/events.log\"; fi\n\
             if [ \"$ver\" = '{V1}' ]; then other_hub second-terminal; fi\n\
             echo \"npm $ver\" >> \"$root/events.log\"\n\
             printf '%s\\n' \"$ver\" >> \"$root/npm.log\"\n\
             if [ \"$ver\" = '{V1}' ] && [ -e \"$root/reinstall-fails\" ]; then\n\
                 echo 'registry down' >&2\n\
                 exit 1\n\
             fi\n\
             printf '%s' \"$ver\" > \"$root/installed-version\"\n\
             cp \"$src\" \"$dir/cataly.part\" && mv \"$dir/cataly.part\" \"$dir/cataly\"\n\
             \"$dir/cataly\" extension > \"$dir/cataly.ts\"\n"
        );
        executable(&hub.root.join("bin/npm"), &npm_script);

        mark_service(hub);
        let svc_script = format!(
            "#!/bin/sh\nset -eu\nroot='{root}'\n{other_hub}\n\
             echo \"$*\" >> \"$root/argv.log\"\n\
             refuse_if_down() {{\n\
                 if [ ! -e \"$root/manager-down\" ]; then return; fi\n\
                 echo 'Failed to connect to bus' >&2\n\
                 exit 1\n\
             }}\n\
             case \"$*\" in\n'--user start '* | 'kickstart '*) ;;\n\
             '--user stop '* | 'bootout '*)\n\
                 other_hub racing-restart\n\
                 echo stop >> \"$root/events.log\"\n\
                 refuse_if_down\n\
                 rm -f \"$root/restart-pending\"\n\
                 exit 0 ;;\n\
             '--user show '*)\n\
                 refuse_if_down\n\
                 state=inactive\n\
                 if [ -e \"$root/restart-pending\" ]; then state=activating; fi\n\
                 echo \"ActiveState=$state\"\n\
                 exit 0 ;;\n\
             'print '*)\n\
                 refuse_if_down\n\
                 if [ -e \"$root/restart-pending\" ]; then exit 0; fi\n\
                 exit 113 ;;\n\
             *' disable '* | 'disable '*) echo disable >> \"$root/events.log\"; exit 0 ;;\n\
             *) exit 0 ;;\nesac\n\
             ver=$(cat \"$root/installed-version\")\n\
             echo \"start $ver\" >> \"$root/events.log\"\n\
             printf '%s\\n' \"$ver\" >> \"$root/starts.log\"\n\
             if [ \"$ver\" != '{V1}' ]; then\n\
                 : > \"$root/restart-pending\"\n\
                 : > \"$root/v2-ask\"\n\
                 while [ ! -e \"$root/v2-done\" ]; do sleep 0.01; done\n\
                 echo 'unit failed' >&2\n\
                 exit 1\n\
             fi\n\
             : > \"$root/v1-ask\"\n\
             while [ ! -e \"$root/v1-done\" ]; do sleep 0.01; done\n"
        );
        for manager in ["systemctl", "launchctl"] {
            executable(&hub.root.join("bin").join(manager), &svc_script);
        }
    }

    fn corrupt_store(db: &Path) {
        // The stopped hub can leave its WAL behind, and SQLite reads page 1 from it over any bytes
        // in the main file; only without it is the store unreadable.
        for side in ["cataly.db-wal", "cataly.db-shm"] {
            match std::fs::remove_file(db.with_file_name(side)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => panic!("{side}: {e}"),
                _ => {}
            }
        }
        std::fs::write(db, b"corrupt-sqlite").unwrap();
    }

    fn raise_floor(db: &Path) {
        let sql = "UPDATE meta SET value = '999' WHERE key = 'min_reader'";
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute(sql, []).unwrap();
    }

    /// Accepts requests until `hub.stop`, recording each method in `log`; an end of input (the
    /// hook's wake-up connection) ends it without a stop.
    fn until_stop(listener: &UnixListener, log: &Path) -> Option<(UnixStream, Value)> {
        for stream in listener.incoming() {
            let stream = stream.ok()?;
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
                return None;
            }
            let request: Value = serde_json::from_str(&line).unwrap_or_default();
            let method = request["method"].as_str().unwrap_or("?").to_string();
            let mut record = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
                .unwrap();
            writeln!(record, "{method}").unwrap();
            if method == "hub.stop" {
                return Some((stream, request));
            }
        }
        None
    }

    /// The failed new hub, still listening on `socket`. Asked to stop, it first runs `on_stop`
    /// (what it writes to the store before it ends), so a floor read before that request sees the
    /// store as it was; it then leaves its socket and accepts, or, unless `stops`, answers with a
    /// broken reply and stays.
    fn failed_v2_hub(
        socket: &Path,
        log: PathBuf,
        stops: bool,
        on_stop: impl FnOnce() + Send + 'static,
    ) -> JoinHandle<()> {
        let _ = std::fs::remove_file(socket);
        let listener = UnixListener::bind(socket).unwrap();
        let socket = socket.to_path_buf();
        std::thread::spawn(move || {
            let Some((mut stream, request)) = until_stop(&listener, &log) else {
                return;
            };
            if !stops {
                let _ = stream.write_all(b"not-json\n");
                let _ = stream.flush();
                return;
            }
            on_stop();
            std::fs::remove_file(&socket).unwrap();
            let reply = json!({"v": request["v"], "id": request["id"], "ok": {}});
            let _ = writeln!(stream, "{reply}");
            let _ = stream.flush();
        })
    }

    fn apply_v2_hook(
        case: StartupCase,
        socket: &Path,
        db: &Path,
        log: PathBuf,
    ) -> Option<JoinHandle<()>> {
        let db = db.to_path_buf();
        match case {
            StartupCase::StopFails => Some(failed_v2_hub(socket, log, false, || {})),
            StartupCase::FloorUnknown => {
                Some(failed_v2_hub(socket, log, true, move || corrupt_store(&db)))
            }
            StartupCase::FloorExceeded => {
                Some(failed_v2_hub(socket, log, true, move || raise_floor(&db)))
            }
            StartupCase::FloorCompatible => Some(failed_v2_hub(socket, log, true, || {})),
            StartupCase::PendingRestart
            | StartupCase::StopUnconfirmed
            | StartupCase::Detached
            | StartupCase::RacingRestart
            | StartupCase::SecondTerminal
            | StartupCase::ReinstallFails
            | StartupCase::RefreshRefused
            | StartupCase::RefreshCut
            | StartupCase::PreStartBadReport
            | StartupCase::NoRestart => None,
        }
    }

    /// Waits until `hub`, started in another terminal, ends or answers on `socket`, and notes which in
    /// `events`; returns it when it runs.
    fn other_hub_settled(mut hub: Child, socket: &Path, events: &Path) -> Option<Child> {
        let deadline = Instant::now() + patience(Duration::from_secs(30));
        let ended = loop {
            if let Some(status) = hub.try_wait().unwrap() {
                break Some(status);
            }
            if UnixStream::connect(socket).is_ok() || Instant::now() >= deadline {
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(events)
            .unwrap();
        match ended {
            Some(status) => writeln!(log, "other hub ended {:?}", status.code()).unwrap(),
            None => writeln!(log, "other hub runs").unwrap(),
        }
        ended.is_none().then_some(hub)
    }

    /// Answers what the fakes ask for while `cataly update` runs; returns the hubs it left running.
    fn spawn_startup_hook(
        hub: &TestHub,
        binary: PathBuf,
        case: StartupCase,
        watch_done: Arc<AtomicBool>,
    ) -> JoinHandle<Vec<Child>> {
        let root = hub.root.clone();
        let socket = hub.socket();
        let db = hub.state().join("cataly.db");
        let path_for_hook = fake_path(hub);
        let hub_env = hub.env.clone();
        std::thread::spawn(move || {
            let start_hub = |program: &Path| {
                let mut cmd = std::process::Command::new(program);
                cmd.env_clear()
                    .env("PATH", &path_for_hook)
                    .env("HOME", root.join("home"))
                    .env("XDG_CONFIG_HOME", root.join("config"))
                    .env("XDG_STATE_HOME", root.join("state"))
                    .env("XDG_RUNTIME_DIR", root.join("run"))
                    .arg("hub")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                for (k, v) in &hub_env {
                    cmd.env(k, v);
                }
                cmd.spawn().unwrap()
            };
            let mut bad_hub = None;
            let mut started = Vec::new();
            while !watch_done.load(Ordering::Acquire) {
                if root.join("v2-ask").exists() {
                    let _ = std::fs::remove_file(root.join("v2-ask"));
                    bad_hub = apply_v2_hook(case, &socket, &db, root.join("v2-requests.log"));
                    std::fs::write(root.join("v2-done"), "").unwrap();
                }
                if root.join("v1-ask").exists() {
                    let _ = std::fs::remove_file(root.join("v1-ask"));
                    started.push(start_hub(&binary));
                    std::fs::write(root.join("v1-done"), "").unwrap();
                }
                if root.join("other-ask").exists() {
                    let _ = std::fs::remove_file(root.join("other-ask"));
                    let other = start_hub(Path::new(BIN));
                    started.extend(other_hub_settled(other, &socket, &root.join("events.log")));
                    std::fs::write(root.join("other-done"), "").unwrap();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if let Some(handle) = bad_hub {
                let _ = UnixStream::connect(socket);
                handle.join().unwrap();
            }
            started
        })
    }

    fn assert_startup_outcome(
        case: StartupCase,
        hub: &TestHub,
        v2: &str,
        out: &Output,
        first: &mut Child,
    ) {
        let npm_calls = lines_of(&hub.root.join("npm.log"));
        let starts = lines_of(&hub.root.join("starts.log"));
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = text(out);
        let store = || {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
            rusqlite::Connection::open_with_flags(hub.state().join("cataly.db"), flags)
        };
        // The failed hub changes the store only once asked to stop (`failed_v2_hub`), so the floor
        // outcomes below show that the stop request came before the floor was read.
        let asked = lines_of(&hub.root.join("v2-requests.log"));
        if failed_hub_answers(case) {
            assert_eq!(
                asked,
                ["hub.stop"],
                "{case:?}: the failed hub was not asked to stop: {detail}"
            );
        }
        match case {
            StartupCase::StopFails => {
                assert_eq!(out.status.code(), Some(8), "{case:?}: {detail}");
                assert!(stderr.contains("the hub did not stop"), "{stderr}");
                assert_eq!(npm_calls, [v2]);
                assert_eq!(starts, [v2]);
                let _ = std::fs::remove_file(hub.socket());
            }
            StartupCase::FloorUnknown => {
                let read = store()
                    .and_then(|c| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)));
                assert!(
                    read.is_err(),
                    "the corrupted store stayed readable: {read:?}"
                );
                assert_eq!(out.status.code(), Some(8), "{case:?}: {detail}");
                assert!(stderr.contains("could not be read"), "{stderr}");
                assert_eq!(npm_calls, [v2]);
                assert_eq!(starts, [v2]);
            }
            StartupCase::FloorExceeded => {
                let sql = "SELECT value FROM meta WHERE key = 'min_reader'";
                let floor = store().and_then(|c| c.query_row(sql, [], |r| r.get::<_, String>(0)));
                assert_eq!(
                    floor.ok().as_deref(),
                    Some("999"),
                    "the raised floor was not stored"
                );
                assert_eq!(out.status.code(), Some(8), "{case:?}: {detail}");
                assert!(stderr.contains("requires schema 999"), "{stderr}");
                assert_eq!(npm_calls, [v2]);
                assert_eq!(starts, [v2]);
            }
            StartupCase::StopUnconfirmed | StartupCase::ReinstallFails => {
                assert_not_back(case, hub, v2, out);
            }
            StartupCase::Detached => {
                assert_eq!(out.status.code(), Some(7), "{case:?}: {detail}");
                assert_eq!(npm_calls, [v2, V1]);
                assert_eq!(starts, Vec::<String>::new());
                assert_eq!(hub_version(hub).as_deref(), Some(V1));
                stop_hub(hub);
            }
            StartupCase::FloorCompatible
            | StartupCase::PendingRestart
            | StartupCase::RacingRestart
            | StartupCase::SecondTerminal => {
                assert_eq!(out.status.code(), Some(7), "{case:?}: {detail}");
                assert!(stderr.contains(&format!("{V1} runs again")), "{stderr}");
                assert_eq!(npm_calls, [v2, V1]);
                assert_eq!(starts, [v2, V1]);
                assert_eq!(hub_version(hub).as_deref(), Some(V1));
                stop_hub(hub);
            }
            StartupCase::RefreshRefused
            | StartupCase::RefreshCut
            | StartupCase::PreStartBadReport => {
                assert_eq!(out.status.code(), Some(7), "{case:?}: {detail}");
                assert!(stderr.contains(&format!("{V1} runs again")), "{stderr}");
                assert_eq!(npm_calls, [v2, V1]);
                assert_eq!(starts, [V1]);
                assert_eq!(hub_version(hub).as_deref(), Some(V1));
                stop_hub(hub);
            }
            StartupCase::NoRestart => {
                let stay = format!("the running hub stays on {V1}");
                assert_eq!(out.status.code(), Some(0), "{case:?}: {detail}");
                assert!(stdout.contains(&stay), "{stdout}");
                assert_eq!(npm_calls, [v2]);
                assert_eq!(starts, Vec::<String>::new());
                assert_eq!(hub_version(hub).as_deref(), Some(V1));
                stop_hub(hub);
                let _ = first.wait();
            }
        }
    }

    /// The outcomes that leave the new version in place although the store allows the earlier one.
    fn assert_not_back(case: StartupCase, hub: &TestHub, v2: &str, out: &Output) {
        let detail = text(out);
        assert_eq!(out.status.code(), Some(8), "{case:?}: {detail}");
        let said: &[&str] = match case {
            StartupCase::ReinstallFails => &["registry down", "if the hub is stopped, start it"],
            _ => &["was not confirmed stopped", "Failed to connect to bus"],
        };
        let stderr = String::from_utf8_lossy(&out.stderr);
        for said in said {
            assert!(stderr.contains(said), "{case:?}: {stderr}");
        }
        let npm_calls = lines_of(&hub.root.join("npm.log"));
        if matches!(case, StartupCase::ReinstallFails) {
            assert_eq!(npm_calls, [v2, V1]);
        } else {
            assert_eq!(npm_calls, [v2]);
        }
        assert_eq!(lines_of(&hub.root.join("starts.log")), [v2]);
        assert_eq!(hub_version(hub), None);
    }

    /// A refused `service refresh` is reported without the package manager's settings it quotes, and
    /// no program got one of them as an argument.
    fn assert_settings_hidden(hub: &TestHub, out: &Output) {
        let detail = text(out);
        assert!(detail.contains("was not rewritten: "), "{detail}");
        assert!(detail.contains("[masked]"), "{detail}");
        let argv = std::fs::read_to_string(hub.root.join("argv.log")).unwrap();
        assert!(argv.contains("service refresh"), "{argv}");
        let config = hub.root.join("config").display().to_string();
        for secret in ["mask-u", "mask-one", "mask-two", &config] {
            assert!(!detail.contains(secret), "{secret}: {detail}");
            assert!(!argv.contains(secret), "{secret}: {argv}");
        }
    }

    /// What npm and the service manager were asked to change, in order: the failed service is
    /// stopped before the store is judged and npm puts the earlier version back, its pending
    /// restart never comes, and it stays registered. A refusal says what is left and how to go on.
    fn assert_startup_events(case: StartupCase, hub: &TestHub, v2: &str, out: &Output) {
        let (npm_new, start_new) = (format!("npm {v2}"), format!("start {v2}"));
        let (npm_old, start_old) = (format!("npm {V1}"), format!("start {V1}"));
        // The earlier version's `service refresh` loads the agent again on macOS, unloading the
        // loaded one first.
        let mut old_starts = vec![start_old.as_str()];
        if cfg!(target_os = "macos") {
            old_starts.insert(0, "stop");
        }
        let mut expected = vec![npm_new.as_str()];
        match case {
            StartupCase::NoRestart => {}
            StartupCase::StopFails => expected.push(&start_new),
            StartupCase::FloorUnknown
            | StartupCase::FloorExceeded
            | StartupCase::StopUnconfirmed => expected.extend([start_new.as_str(), "stop"]),
            StartupCase::FloorCompatible | StartupCase::PendingRestart => {
                expected.extend([start_new.as_str(), "stop", npm_old.as_str()]);
                expected.extend(old_starts);
            }
            // 4: neither a service retry nor another terminal could open the store.
            StartupCase::RacingRestart | StartupCase::SecondTerminal => {
                let refused = "other hub ended Some(4)";
                let during_stop = matches!(case, StartupCase::RacingRestart);
                expected.push(&start_new);
                expected.extend(if during_stop {
                    [refused, "stop"]
                } else {
                    ["stop", refused]
                });
                expected.push(&npm_old);
                expected.extend(old_starts);
            }
            StartupCase::ReinstallFails => {
                expected.extend([start_new.as_str(), "stop", npm_old.as_str()]);
            }
            StartupCase::RefreshRefused | StartupCase::RefreshCut => {
                expected.extend(["stop", npm_old.as_str()]);
                expected.extend(old_starts);
            }
            StartupCase::PreStartBadReport => {
                expected.push(&npm_old);
                expected.extend(old_starts);
            }
            StartupCase::Detached => expected.push(&npm_old),
        }
        let events = lines_of(&hub.root.join("events.log"));
        assert_eq!(events, expected, "{case:?}: {}", text(out));

        let marker = hub.root.join("home/.local/share/cataly/service");
        assert_eq!(marker.exists(), !matches!(case, StartupCase::Detached));

        let hub_left = match case {
            StartupCase::FloorUnknown | StartupCase::FloorExceeded => "and its hub is stopped",
            StartupCase::StopFails | StartupCase::StopUnconfirmed => "check its hub with",
            _ => return,
        };
        let stderr = String::from_utf8_lossy(&out.stderr);
        let start = if cfg!(target_os = "macos") {
            "start it with `cataly service refresh`"
        } else {
            "start it with `systemctl --user start cataly.service`"
        };
        let left = format!("cataly {v2} stays installed");
        for said in [left.as_str(), hub_left, start] {
            assert!(stderr.contains(said), "{case:?}: {stderr}");
        }
        assert!(!stderr.contains("nothing changed"), "{case:?}: {stderr}");
    }

    /// Leaves the files the fakes of `install_startup_fakes` act on in `case`.
    fn prepare_startup_case(case: StartupCase, hub: &TestHub) {
        let (name, content) = match case {
            StartupCase::StopUnconfirmed => ("manager-down", String::new()),
            StartupCase::RacingRestart => ("racing-restart", String::new()),
            StartupCase::SecondTerminal => ("second-terminal", String::new()),
            StartupCase::ReinstallFails => ("reinstall-fails", String::new()),
            StartupCase::RefreshRefused => {
                let config = hub.root.join("config/cataly/config.toml");
                let refused = format!("{} is not a valid config ({PROXY})\n", config.display());
                ("refresh.err", refused)
            }
            // 64 KiB are kept: the cut falls after `http://mask-u:`.
            StartupCase::RefreshCut => {
                let cut = "http://mask-u:".len();
                ("refresh.err", "x".repeat(64 * 1024 - cut) + PROXY)
            }
            _ => return,
        };
        std::fs::write(hub.root.join(name), content).unwrap();
    }

    fn run_startup_case(case: StartupCase) {
        let v2 = bump(V1, 1);
        let github = FakeGithub::start();
        let cfg = format!(
            "[hub]\nlanguage = \"en\"\n[update]\napi_base = \"{}\"\ncheck = false\n",
            github.base()
        );
        let mut hub = TestHub::new(&cfg);
        trust_test_key(&mut hub);
        hub.install_fake("omp");
        publish_metadata(&github, &hub.root, &v2);
        let (prefix, dir, binary) = package_layout(&hub);
        let reported = if matches!(case, StartupCase::PreStartBadReport) {
            "0.0.0"
        } else {
            &v2
        };
        prepare_startup_case(case, &hub);
        install_startup_fakes(&hub, &prefix, &dir, &v2, reported);
        if matches!(case, StartupCase::Detached) {
            std::fs::remove_file(hub.root.join("home/.local/share/cataly/service")).unwrap();
        }

        let mut first = Reaped(spawn_hub(&hub, &binary, &[]));
        hub.until(Duration::from_secs(30), || {
            (hub_version(&hub).as_deref() == Some(V1)).then_some(())
        });

        let finished = Arc::new(AtomicBool::new(false));
        let hook = spawn_startup_hook(&hub, binary.clone(), case, Arc::clone(&finished));
        let args: &[&str] = if matches!(case, StartupCase::NoRestart) {
            &["update", "--no-restart"]
        } else {
            &["update"]
        };
        let refreshes = matches!(case, StartupCase::RefreshRefused | StartupCase::RefreshCut);
        let out = with_env(&hub, &binary)
            .env("PATH", fake_path(&hub))
            .envs(refreshes.then_some(("HTTPS_PROXY", PROXY)))
            .args(args)
            .output()
            .unwrap();
        finished.store(true, Ordering::Release);
        let _started: Vec<Reaped> = hook.join().unwrap().into_iter().map(Reaped).collect();
        assert_startup_events(case, &hub, &v2, &out);
        if refreshes {
            assert_settings_hidden(&hub, &out);
        }
        assert_startup_outcome(case, &hub, &v2, &out, &mut first.0);
    }

    /// A hub process waited for when dropped, and killed first when a failed assertion unwinds, so
    /// the first failure leaves no hub running behind it.
    struct Reaped(Child);

    impl Drop for Reaped {
        fn drop(&mut self) {
            if std::thread::panicking() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }

    #[test]
    fn package_update_startup_failures_check_stop_and_store_before_reinstalling() {
        let cases = [
            StartupCase::StopFails,
            StartupCase::FloorUnknown,
            StartupCase::FloorExceeded,
            StartupCase::FloorCompatible,
            StartupCase::PendingRestart,
            StartupCase::StopUnconfirmed,
            StartupCase::ReinstallFails,
            StartupCase::PreStartBadReport,
            StartupCase::NoRestart,
        ];
        let mut reversed = cases;
        reversed.reverse();
        for list in [&cases[..], &reversed[..]] {
            for &case in list {
                run_startup_case(case);
            }
        }
    }

    /// The hub lock excludes a retry even before the service stops, and a second terminal until
    /// the reinstall finishes.
    #[test]
    fn a_hub_from_another_terminal_never_crosses_the_way_back() {
        for case in [
            StartupCase::RacingRestart,
            StartupCase::SecondTerminal,
            StartupCase::SecondTerminal,
            StartupCase::RacingRestart,
        ] {
            run_startup_case(case);
        }
    }

    #[test]
    fn a_refused_service_refresh_hides_package_manager_settings() {
        for case in [
            StartupCase::RefreshRefused,
            StartupCase::RefreshCut,
            StartupCase::RefreshCut,
            StartupCase::RefreshRefused,
        ] {
            run_startup_case(case);
        }
    }

    /// Without a service Cataly created, the way back asks no service manager for anything.
    #[test]
    fn a_failed_package_start_without_a_service_leaves_the_manager_alone() {
        run_startup_case(StartupCase::Detached);
    }

    fn install_env_fakes(hub: &TestHub, service: bool) -> PathBuf {
        let real_omp = hub.install_fake("omp");
        let moved_omp = hub.root.join("bin/real-omp");
        std::fs::rename(&real_omp, &moved_omp).unwrap();
        let root = hub.root.display();
        let moved = moved_omp.display();
        let omp_wrapper = format!(
            "#!/bin/sh\ntmp='{root}/omp.env.'$$\n\
             printf 'REG=%s\\nPROXY=%s\\nCA=%s\\n' \\\n\
             \"${{NPM_CONFIG_REGISTRY-<unset>}}\" \"${{HTTPS_PROXY-<unset>}}\" \\\n\
             \"${{NODE_EXTRA_CA_CERTS-<unset>}}\" > \"$tmp\" && mv \"$tmp\" '{root}/omp.env'\n\
             exec '{moved}' \"$@\"\n"
        );
        executable(&real_omp, &omp_wrapper);
        for f in ["rpc", "turns"] {
            hub.fixture("omp", f, Some(""));
        }
        let npm_script = format!(
            "#!/bin/sh\nroot='{root}'\n\
             printf 'REG=%s\\nPROXY=%s\\nCA=%s\\nXDG=%s\\nNO=%s\\nHTTP=%s\\nOPENAI=%s\\n' \\\n\
             \"${{NPM_CONFIG_REGISTRY-<unset>}}\" \"${{HTTPS_PROXY-<unset>}}\" \\\n\
             \"${{NODE_EXTRA_CA_CERTS-<unset>}}\" \"${{XDG_CONFIG_HOME-<unset>}}\" \\\n\
             \"${{NO_PROXY-<unset>}}\" \"${{http_proxy-<unset>}}\" \\\n\
             \"${{OPENAI_API_KEY-<unset>}}\" > \"$root/npm.env\"\n\
             msg=\"proxy ${{HTTPS_PROXY-}} reg ${{NPM_CONFIG_REGISTRY-}}\"\n\
             echo \"npm ERR! $msg ca ${{NODE_EXTRA_CA_CERTS-}} failed\" >&2\n\
             exit 1\n"
        );
        executable(&hub.root.join("bin/npm"), &npm_script);
        if service {
            mark_service(hub);
            let svc_ctl = "#!/bin/sh\n\
                if [ \"$*\" = --version ]; then echo 'systemd 250'; exit 0; fi\n\
                case \"$*\" in '--user start '* | 'kickstart '*) echo down >&2; exit 1 ;; esac\n\
                exit 0\n";
            for manager in ["systemctl", "launchctl"] {
                executable(&hub.root.join("bin").join(manager), svc_ctl);
            }
            // The user manager starts the transient unit outside systemd-run's
            // process group. Stopping the hub ends the waiter, not the update.
            let systemd_run = format!(
                "#!/bin/sh\nset -eu\nroot='{root}'\nout_env=\"$root/systemd-run.env\"\n\
                 printf '%s\\n' \"$@\" > \"$root/systemd-run.argv\"\n\
                 printf 'REG=%s\\nPROXY=%s\\nCA=%s\\nXDG=%s\\nNO=%s\\nOPENAI=%s\\n' \\\n\
                 \"${{NPM_CONFIG_REGISTRY-<unset>}}\" \"${{HTTPS_PROXY-<unset>}}\" \\\n\
                 \"${{NODE_EXTRA_CA_CERTS-<unset>}}\" \"${{XDG_CONFIG_HOME-<unset>}}\" \\\n\
                 \"${{NO_PROXY-<unset>}}\" \"${{OPENAI_API_KEY-<unset>}}\" > \"$out_env\"\n\
                 log=''\n\
                 while [ $# -gt 0 ]; do\n\
                     case \"$1\" in\n\
                     --property=StandardOutput=append:*)\n\
                         log=${{1#--property=StandardOutput=append:}} ;;\n\
                     --setenv=*=*) export \"${{1#--setenv=}}\" ;;\n\
                     --setenv=*) name=${{1#--setenv=}}\n\
                         eval \"[ \\\"\\${{$name+set}}\\\" = set ]\" ||\n\
                             {{ echo \"missing-$name\" >&2; exit 21; }}\n\
                         export \"$name\" ;;\n\
                     --*) ;;\n\
                     *) break ;;\n\
                     esac\n\
                     shift\n\
                 done\n\
                 setsid sh -c '\n\
                     \"$@\"\n\
                     code=$?\n\
                     : > \"$0\"\n\
                     exit \"$code\"\n\
                 ' \"$root/unit.done\" \"$@\" < /dev/null >> \"$log\" 2>&1 &\n\
                 wait \"$!\"\n"
            );
            executable(&hub.root.join("bin/systemd-run"), &systemd_run);
        }
        real_omp
    }

    fn discord_package_hub(
        service: bool,
        trigger: Trigger,
    ) -> (FakeGithub, FakeDiscord, TestHub, PathBuf) {
        let v2 = bump(V1, 1);
        let github = FakeGithub::start();
        let discord = FakeDiscord::start();
        discord.channel(CH, 0, None);
        let mut hub = TestHub::new("");
        trust_test_key(&mut hub);
        publish_metadata(&github, &hub.root, &v2);
        let omp = install_env_fakes(&hub, service);
        let token = hub.private_file("discord-token", "fake-token");
        let work = hub.root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let api = github.base();
        let update_cfg = match trigger {
            Trigger::Manual => format!("[update]\napi_base = \"{api}\"\ncheck = false\n"),
            Trigger::Auto => format!(
                "[update]\napi_base = \"{api}\"\ncheck = true\nauto = true\nfirst_after = \"1s\"\n"
            ),
        };
        let discord_cfg = discord.config(&token, OWNER, &[CH]);
        let omp_toml = toml_path(&omp);
        let work_toml = toml_path(&work);
        hub.write_config(&format!(
            "[hub]\nlanguage = \"en\"\n[omp]\npath = {omp_toml}\n{update_cfg}{discord_cfg}\
             [cataly]\nmodel = \"fake/primary\"\ncwd = {work_toml}\n"
        ));
        let (_, _, binary) = package_layout(&hub);
        (github, discord, hub, binary)
    }

    fn trigger_manual_update(hub: &TestHub, discord: &FakeDiscord, msg_id: u64) -> (String, bool) {
        let omp_data = hub.root.join("bin/omp-data");
        std::fs::write(omp_data.join("hold"), format!("{CH}/{msg_id}")).unwrap();
        let (mut bridge, _) = LeadBridge::connect(hub);
        discord.say(FakeDiscord::message(CH, msg_id, OWNER, "update cataly"));
        let cite = format!("discord:{CH}/{msg_id}");
        let input = json!({ "op": "update.install", "message": cite });
        let reply = hub.until(Duration::from_secs(30), || {
            let (said, err) = bridge.tool(&input);
            (!said.contains("is not an owner message")).then_some((said, err))
        });
        drop(bridge);
        std::fs::write(omp_data.join("release"), "").unwrap();
        reply
    }

    fn assert_systemd_unit(hub: &TestHub, xdg: &str, with_values: bool) {
        let argv = lines_of(&hub.root.join("systemd-run.argv"));
        assert_eq!(count_arg(&argv, "--setenv=XDG_CONFIG_HOME"), 1, "{argv:?}");
        assert!(!argv.iter().any(|a| a.contains(xdg)), "{argv:?}");
        let has_openai = argv.iter().any(|a| a.contains("OPENAI_API_KEY"));
        assert!(!has_openai, "{argv:?}");
        let want = usize::from(with_values);
        for key in [
            "NPM_CONFIG_REGISTRY",
            "HTTPS_PROXY",
            "NODE_EXTRA_CA_CERTS",
            "NO_PROXY",
        ] {
            let flag = format!("--setenv={key}");
            assert_eq!(count_arg(&argv, &flag), want, "{argv:?}");
        }
        for secret in ["reg-sec", "prx-sec", "sec-ca.pem", "sk-do-not-forward"] {
            assert!(!argv.iter().any(|a| a.contains(secret)), "{argv:?}");
        }
        let unit_env = std::fs::read_to_string(hub.root.join("systemd-run.env")).unwrap();
        assert!(unit_env.contains("OPENAI=<unset>"), "{unit_env}");
    }

    /// What a failed install with a login in its settings is told as, whatever the manager said.
    fn unquoted(manager: &str, status: i32) -> String {
        let (add, look) = if manager == "npm" {
            let log = "those settings and npm's debug log (`_logs` in its cache folder)";
            ("install", log)
        } else {
            ("add", "those settings")
        };
        format!(
            "`{manager} {add} --global cataly@{}` failed with exit status {status}; its output is \
             not shown because a registry or proxy setting holds a login; to see why, check {look} \
             on this computer and keep what you find private",
            bump(V1, 1)
        )
    }

    fn run_hub_env_case(case: HubEnvCase) {
        let (_github, discord, hub, binary) = discord_package_hub(case.service, case.trigger);
        let api_key = OsStr::new("sk-do-not-forward-1234567890");
        let mut extra = vec![("OPENAI_API_KEY", api_key)];
        if case.with_values {
            let reg = OsStr::new("https://reg-sec@npm.invalid/");
            let proxy = OsStr::new("http://prx-u:prx-sec@127.0.0.1:8080");
            let ca = OsStr::new("/etc/ssl/sec-ca.pem");
            extra.extend([
                ("NPM_CONFIG_REGISTRY", reg),
                ("HTTPS_PROXY", proxy),
                ("NODE_EXTRA_CA_CERTS", ca),
                ("NO_PROXY", OsStr::new("")),
            ]);
        }
        let mut first = Reaped(spawn_hub(&hub, &binary, &extra));
        hub.until(Duration::from_secs(30), || {
            (hub_version(&hub).as_deref() == Some(V1)).then_some(())
        });
        if matches!(case.trigger, Trigger::Manual) {
            hub.until(Duration::from_secs(30), || {
                (hub.json(&["status", "discord", "--json"])["healthy"] == true).then_some(())
            });
            let (said, err) = trigger_manual_update(&hub, &discord, 900_000_000_000_000_010);
            assert!(!err, "{said}");
            let omp_env = std::fs::read_to_string(hub.root.join("omp.env")).unwrap();
            assert_eq!(omp_env, "REG=<unset>\nPROXY=<unset>\nCA=<unset>\n");
        }

        let update_log = hub.state().join("logs/update.log");
        let logged = hub.until(Duration::from_secs(30), || {
            if case.service && !hub.root.join("unit.done").exists() {
                return None;
            }
            std::fs::read_to_string(&update_log)
                .ok()
                .filter(|s| s.contains("\ncataly: ") && s.ends_with('\n'))
        });
        hub.until(Duration::from_secs(30), || first.0.try_wait().unwrap());
        if !case.service {
            hub.until(Duration::from_secs(30), || {
                (hub_version(&hub).as_deref() == Some(V1)).then_some(())
            });
            stop_hub(&hub);
        }

        let xdg = hub.root.join("config").display().to_string();
        let npm_env = std::fs::read_to_string(hub.root.join("npm.env")).unwrap();
        let expected_npm = if case.with_values {
            format!(
                "REG=https://reg-sec@npm.invalid/\nPROXY=http://prx-u:prx-sec@127.0.0.1:8080\n\
                 CA=/etc/ssl/sec-ca.pem\nXDG={xdg}\nNO=\nHTTP=<unset>\nOPENAI=<unset>\n"
            )
        } else {
            format!(
                "REG=<unset>\nPROXY=<unset>\nCA=<unset>\nXDG={xdg}\n\
                 NO=<unset>\nHTTP=<unset>\nOPENAI=<unset>\n"
            )
        };
        assert_eq!(npm_env, expected_npm);
        if case.service {
            assert_systemd_unit(&hub, &xdg, case.with_values);
        }
        if case.with_values {
            assert!(logged.contains(&unquoted("npm", 1)), "{logged}");
            assert!(!logged.contains("npm ERR!"), "{logged}");
        } else {
            assert!(logged.contains("failed: npm ERR!"), "{logged}");
        }
        for secret in ["reg-sec", "prx-sec", "sec-ca.pem", "sk-do-not-forward"] {
            assert!(!logged.contains(secret), "{logged}");
        }
    }

    #[test]
    fn hub_package_updates_forward_manager_env_and_hide_values() {
        let services: &[bool] = if cfg!(target_os = "linux") {
            &[false, true]
        } else {
            &[false]
        };
        let mut cases = Vec::new();
        for &service in services {
            for trigger in [Trigger::Auto, Trigger::Manual] {
                for with_values in [true, false] {
                    cases.push(HubEnvCase {
                        service,
                        trigger,
                        with_values,
                    });
                }
            }
        }
        let mut reversed = cases.clone();
        reversed.reverse();
        for list in [&cases, &reversed] {
            for &case in list {
                run_hub_env_case(case);
            }
        }
    }

    /// The login in [`SETTINGS`]: as the setting holds it, encoded once more and decoded. Each part
    /// holds `-zq`, which nothing else here does.
    const USERINFO: &str = "user-zq:pass-zq%40xw";
    const PASSWORD: &str = "pass-zq%40xw";
    const ENCODED: &str = "pass-zq%2540xw";
    const DECODED: &str = "pass-zq@xw";

    /// One setting the package manager gets, and whether it holds a login.
    type Setting = (&'static str, &'static str, bool);

    const SETTINGS: [Setting; 10] = [
        (
            "NPM_CONFIG_REGISTRY",
            "https://user-zq:pass-zq%40xw@npm.invalid/r/",
            true,
        ),
        (
            "NPM_CONFIG_REGISTRY",
            "https://pass-zq%40xw@npm.invalid/",
            true,
        ),
        (
            "https_proxy",
            "user-zq:pass-zq%40xw@proxy.invalid:8080",
            true,
        ),
        (
            "NPM_CONFIG_REGISTRY",
            "https://npm.invalid/r/?auth=pass-zq%40xw",
            true,
        ),
        (
            "NPM_CONFIG_REGISTRY",
            "https://npm.invalid/r/?job_token=pass-zq%40xw",
            true,
        ),
        (
            "NPM_CONFIG_REGISTRY",
            "https://npm.invalid/r/?Expires=1&Signature=pass-zq%40xw",
            true,
        ),
        ("NPM_CONFIG_REGISTRY", "https://npm.invalid/@scope/", false),
        (
            "NPM_CONFIG_REGISTRY",
            "https://npm.invalid/r/?publictoken=a@b",
            false,
        ),
        ("HTTPS_PROXY", "http://proxy.invalid:8080", false),
        ("NPM_CONFIG_USERCONFIG", "/etc/npm/user@work.npmrc", false),
    ];

    /// What the failing manager says of its setting on its last line.
    #[derive(Clone, Copy, Debug)]
    enum Said {
        Whole,
        Userinfo,
        Password,
        Encoded,
        Decoded,
        /// The setting, with the kept output ending halfway through it.
        Cut,
    }

    impl Said {
        const ALL: [Self; 6] = [
            Self::Whole,
            Self::Userinfo,
            Self::Password,
            Self::Encoded,
            Self::Decoded,
            Self::Cut,
        ];

        /// The manager's output for the setting `value`, and its last line as shown when the
        /// setting holds no login: the whole value, or the start left of it, is masked.
        fn of(self, value: &str) -> (String, String) {
            let (raw, shown) = match self {
                Self::Whole | Self::Cut => (value, "[masked]"),
                Self::Userinfo => (USERINFO, USERINFO),
                Self::Password => (PASSWORD, PASSWORD),
                Self::Encoded => (ENCODED, ENCODED),
                Self::Decoded => (DECODED, DECODED),
            };
            let last = "ERR! via ";
            // 256 KiB of each stream are kept.
            let before = if matches!(self, Self::Cut) {
                "x".repeat(256 * 1024 - 1 - last.len() - value.len() / 2) + "\n"
            } else {
                "ERR! first line\n".to_string()
            };
            (format!("{before}{last}{raw}\n"), format!("{last}{shown}"))
        }
    }

    /// A fake npm or Bun that keeps the environment it got in `manager.env` and says the file
    /// `said` on both streams. It installs `v2-bin` when there is one; else it fails with status 7,
    /// having first removed the installed binary when `breaks` exists. The earlier version always
    /// installs.
    fn quoting_manager(hub: &TestHub, name: &str, dir: &Path) {
        let script = format!(
            "#!/bin/sh\nset -eu\nroot='{root}'\ndir='{dir}'\n\
             case \"$*\" in *' cataly@{V1}')\n\
                 cp '{BIN}' \"$dir/cataly.part\" && mv \"$dir/cataly.part\" \"$dir/cataly\"\n\
                 exit 0 ;;\nesac\n\
             env > \"$root/manager.env\"\n\
             cat \"$root/said\"\n\
             cat \"$root/said\" >&2\n\
             if [ -e \"$root/v2-bin\" ]; then mv \"$root/v2-bin\" \"$dir/cataly\"; exit 0; fi\n\
             if [ -e \"$root/breaks\" ]; then rm \"$dir/cataly\"; fi\n\
             exit 7\n",
            root = hub.root.display(),
            dir = dir.display(),
        );
        executable(&hub.root.join("bin").join(name), &script);
    }

    /// The manager was really given `setting`.
    fn assert_setting_passed(hub: &TestHub, (name, value, _): Setting) {
        let env = lines_of(&hub.root.join("manager.env"));
        assert!(env.contains(&format!("{name}={value}")), "{name}: {env:?}");
    }

    /// Each of `settings` with everything the manager can say of it, then the same in reverse.
    fn quoting_cases(settings: &[Setting]) -> Vec<(Setting, Said)> {
        let mut cases = Vec::new();
        for &setting in settings {
            cases.extend(Said::ALL.map(|said| (setting, said)));
        }
        let mut reversed = cases.clone();
        reversed.reverse();
        cases.append(&mut reversed);
        cases
    }

    /// A hub's files with a package install of `manager` and its fake; no hub runs.
    fn quoting_package(manager: &str) -> (FakeGithub, TestHub, PathBuf) {
        let github = FakeGithub::start();
        let mut hub = TestHub::new(&format!(
            "[hub]\nlanguage = \"en\"\n[update]\napi_base = \"{}\"\ncheck = false\n",
            github.base()
        ));
        trust_test_key(&mut hub);
        hub.install_fake("omp");
        publish_metadata(&github, &hub.root, &bump(V1, 1));
        let (dir, binary) = if manager == "npm" {
            let (_, dir, binary) = package_layout(&hub);
            (dir, binary)
        } else {
            let home = std::fs::canonicalize(&hub.root).unwrap().join("bun");
            let dir = home.join(format!("install/global/node_modules/cataly-{}", target()));
            let binary = place_package(&dir);
            (dir, binary)
        };
        quoting_manager(&hub, manager, &dir);
        (github, hub, binary)
    }

    fn update_with(hub: &TestHub, binary: &Path, (name, value, _): Setting) -> Output {
        with_env(hub, binary)
            .env("PATH", fake_path(hub))
            .env(name, value)
            .arg("update")
            .output()
            .unwrap()
    }

    /// Given a login, npm or Bun can say any part of it in any form, so nothing it said is told;
    /// without one its last line is told as before, the whole setting masked.
    #[test]
    fn a_failed_package_manager_given_a_login_is_not_quoted() {
        let v2 = bump(V1, 1);
        for (manager, add) in [("npm", "install"), ("bun", "add")] {
            let (_github, hub, binary) = quoting_package(manager);
            for (setting, said) in quoting_cases(&SETTINGS) {
                let (raw, shown) = said.of(setting.1);
                std::fs::write(hub.root.join("said"), raw).unwrap();
                let out = update_with(&hub, &binary, setting);
                let why = if setting.2 {
                    unquoted(manager, 7)
                } else {
                    format!("`{manager} {add} --global cataly@{v2}` failed: {shown}")
                };
                let case = format!("{manager} {setting:?} {said:?}");
                assert_eq!(out.status.code(), Some(6), "{case}: {}", text(&out));
                assert_eq!(
                    String::from_utf8_lossy(&out.stderr),
                    format!("cataly: held: {why}; nothing changed\n"),
                    "{case}"
                );
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    format!("installing cataly {v2} with {manager}\n"),
                    "{case}"
                );
                assert_setting_passed(&hub, setting);
            }
        }
    }

    #[test]
    fn a_working_package_manager_given_a_login_is_not_quoted() {
        let v2 = bump(V1, 1);
        for manager in ["npm", "bun"] {
            let (_github, hub, binary) = quoting_package(manager);
            let report = json!({
                "version": v2,
                "target": target(),
                "commit": "test",
                "omp_minimum": "",
                "extension_protocol": 1,
                "service_refresh": false,
            });
            let [setting, ..] = SETTINGS;
            for (setting, said) in quoting_cases(&[setting]) {
                place_package(binary.parent().unwrap());
                executable(
                    &hub.root.join("v2-bin"),
                    &format!("#!/bin/sh\nprintf '%s\\n' '{report}'\n"),
                );
                std::fs::write(hub.root.join("said"), said.of(setting.1).0).unwrap();
                let out = update_with(&hub, &binary, setting);
                let detail = format!("{manager} {said:?}: {}", text(&out));
                assert!(out.status.success(), "{detail}");
                assert!(detail.contains(&format!("{V1} -> {v2}")), "{detail}");
                assert!(!detail.contains("ERR!"), "{detail}");
                assert!(!detail.contains("-zq"), "{detail}");
                assert_setting_passed(&hub, setting);
            }
        }
    }

    /// An update the hub starts, whose npm fails after it broke the install: the earlier version is
    /// put back, and the hub started again tells the owner why from the updater's receipt.
    fn run_told_case(setting: Setting, said: Said) {
        let (name, value, login) = setting;
        let (_github, _discord, hub, binary) = discord_package_hub(false, Trigger::Auto);
        quoting_manager(&hub, "npm", binary.parent().unwrap());
        std::fs::write(hub.root.join("breaks"), "").unwrap();
        let (raw, shown) = said.of(value);
        std::fs::write(hub.root.join("said"), raw).unwrap();
        let mut first = Reaped(spawn_hub(&hub, &binary, &[(name, OsStr::new(value))]));

        let update_log = hub.state().join("logs/update.log");
        let logged = hub.until(Duration::from_secs(60), || {
            std::fs::read_to_string(&update_log)
                .ok()
                .filter(|s| s.contains("\ncataly: ") && s.ends_with('\n'))
        });
        let _ = first.0.wait();
        let told = hub.until(Duration::from_secs(60), || {
            hub_version(&hub)?;
            let event = hub
                .events()
                .into_iter()
                .find(|e| e["kind"] == "update.auto")?;
            Some(event["text"].as_str().unwrap_or_default().to_string())
        });
        stop_hub(&hub);

        let case = format!("{setting:?} {said:?}");
        let v2 = bump(V1, 1);
        let why = if login {
            unquoted("npm", 7)
        } else {
            format!("`npm install --global cataly@{v2}` failed: {shown}")
        };
        let ended = format!("switched back: {why}; {V1} runs again");
        assert!(
            logged.ends_with(&format!("\ncataly: {ended}\n")),
            "{case}: {logged}"
        );
        assert_eq!(
            told,
            format!("The automatic update to {v2} did not install: {ended}"),
            "{case}"
        );
        for seen in [&logged, &told] {
            // The whole setting is masked as before, with a login or not; nothing at all is quoted
            // with one.
            assert!(!seen.contains(value), "{case}: {seen}");
            if login {
                assert!(!seen.contains("-zq"), "{case}: {seen}");
                assert!(!seen.contains("ERR!"), "{case}: {seen}");
            }
        }
        assert_setting_passed(&hub, setting);
    }

    #[test]
    fn a_hub_update_logs_and_tells_no_login_its_package_manager_said() {
        // Each switch back restarts a hub. Exercise the full output matrix in the CLI test.
        let [login, _, _, _, job, signed, plain, ..] = SETTINGS;
        run_told_case(login, Said::Decoded);
        run_told_case(job, Said::Password);
        run_told_case(signed, Said::Decoded);
        run_told_case(plain, Said::Whole);
    }

    #[test]
    fn unforwardable_package_env_fails_before_stopping_the_hub() {
        for trigger in [Trigger::Auto, Trigger::Manual] {
            let (_github, discord, hub, binary) = discord_package_hub(false, trigger);
            let bad_proxy = OsStr::from_bytes(b"bad-proxy-\xff-secret");
            let mut running = spawn_hub(&hub, &binary, &[("HTTPS_PROXY", bad_proxy)]);
            hub.until(Duration::from_secs(30), || {
                (hub_version(&hub).as_deref() == Some(V1)).then_some(())
            });
            let before_pid = hub_pid(&hub).unwrap();

            match trigger {
                Trigger::Manual => {
                    hub.until(Duration::from_secs(30), || {
                        let status = hub.json(&["status", "discord", "--json"]);
                        (status["healthy"] == true).then_some(())
                    });
                    let msg_id = 900_000_000_000_000_020;
                    let (said, err) = trigger_manual_update(&hub, &discord, msg_id);
                    assert!(err, "{said}");
                    assert!(said.contains("HTTPS_PROXY"), "{said}");
                    assert!(!said.contains("bad-proxy"), "{said}");
                    assert!(!said.contains("secret"), "{said}");

                    let bad_reg = OsStr::from_bytes(b"bad-reg-\xfe-secret");
                    let cli = with_env(&hub, &binary)
                        .env("PATH", fake_path(&hub))
                        .env("NPM_CONFIG_REGISTRY", bad_reg)
                        .arg("update")
                        .output()
                        .unwrap();
                    assert_eq!(cli.status.code(), Some(6), "{}", text(&cli));
                    let cli_err = String::from_utf8_lossy(&cli.stderr);
                    assert!(cli_err.contains("NPM_CONFIG_REGISTRY"), "{cli_err}");
                    assert!(!cli_err.contains("bad-reg"), "{cli_err}");
                    assert!(!cli_err.contains("secret"), "{cli_err}");
                }
                Trigger::Auto => {
                    let event = hub.until(Duration::from_secs(20), || {
                        hub.events()
                            .into_iter()
                            .find(|e| e["kind"] == "update.auto")
                    });
                    let note = event["text"].as_str().unwrap_or_default();
                    assert!(note.contains("HTTPS_PROXY"), "{event}");
                    assert!(!note.contains("bad-proxy"), "{event}");
                    assert!(!note.contains("secret"), "{event}");
                }
            }

            assert!(!hub.state().join("logs/update.log").exists());
            assert!(!hub.root.join("npm.env").exists());
            assert_eq!(hub_pid(&hub), Some(before_pid), "the hub kept running");
            stop_hub(&hub);
            let _ = running.wait();
        }
    }
}
