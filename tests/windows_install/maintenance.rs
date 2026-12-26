//! Setup invokes the verified release directly, not whichever command is first on PATH.

use std::fs;
use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::{NO_WINDOW, TestHub, install_for_wizard, support, text};

fn remove(hub: &TestHub, runtime: &Path) -> Command {
    let mut command = hub.sandboxed(runtime);
    command
        .creation_flags(NO_WINDOW)
        .args(["uninstall", "--stop"]);
    command
}

fn wait_for_cleanup(hub: &TestHub) {
    let local = hub.root.join("local");
    let program = local.join("Cataly");
    hub.until(Duration::from_secs(25), || {
        let mut entries = fs::read_dir(&local).unwrap();
        (!program.exists()
            && !entries.any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".cataly-retired-")
            }))
        .then_some(())
    });
}

#[test]
fn confirmed_uninstall_stops_only_its_hub_and_keeps_state_for_reinstall() {
    let mut hub = TestHub::new("[update]\ncheck = false\n# owner settings\n");
    let runtime = install_for_wizard(&hub);
    let config = fs::read(hub.config_path()).unwrap();
    let bridge = hub.root.join("home/.omp/agent/extensions/cataly.ts");
    hub.start_as(runtime.to_str().unwrap());
    let retained = hub.private_file("state/cataly/owner.txt", "keep");
    let pid = hub.pid();

    let plain = hub.sandboxed(&runtime).arg("uninstall").output().unwrap();
    assert_eq!(plain.status.code(), Some(6), "{}", text(&plain));
    let session = remove(&hub, &runtime)
        .env("CATALY_LAUNCH", "session")
        .output()
        .unwrap();
    assert_eq!(session.status.code(), Some(1), "{}", text(&session));
    let wrong = remove(&hub, &runtime)
        .env("XDG_CONFIG_HOME", hub.root.join("different"))
        .output()
        .unwrap();
    assert_eq!(wrong.status.code(), Some(6), "{}", text(&wrong));
    let notes = hub.private_file("local/Cataly/notes", "not part of the install");
    let blocked = remove(&hub, &runtime).output().unwrap();
    assert_eq!(blocked.status.code(), Some(6), "{}", text(&blocked));
    assert_eq!(hub.json(&["status", "--json"])["pid"], pid);
    assert!(bridge.is_file());
    fs::remove_file(notes).unwrap();

    let removed = remove(&hub, &runtime).output().unwrap();
    assert!(removed.status.success(), "{}", text(&removed));
    assert!(hub.wait_exit(Duration::from_secs(10)).success());
    assert!(!bridge.exists());
    wait_for_cleanup(&hub);
    assert!(hub.state().join("cataly.db").is_file());
    let restored = install_for_wizard(&hub);
    assert!(bridge.is_file());
    hub.start_as(restored.to_str().unwrap());
    assert_eq!(fs::read(hub.config_path()).unwrap(), config);
    assert_eq!(fs::read(retained).unwrap(), b"keep");
    assert_eq!(
        hub.json(&["status", "--json"])["config_digest"],
        support::release::sha256(&config)
    );
}

#[test]
fn purge_cannot_follow_overrides_to_another_installations_data() {
    let hub = TestHub::new("[update]\ncheck = false\n");
    let runtime = install_for_wizard(&hub);
    let config = fs::read(hub.config_path()).unwrap();
    support::create_private_dir(&hub.state());
    let note = hub.private_file("state/cataly/owner-note", "mine");
    let refused = remove(&hub, &runtime).arg("--purge").output().unwrap();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert_eq!(fs::read(note).unwrap(), b"mine");
    assert_eq!(fs::read(hub.config_path()).unwrap(), config);
    assert!(runtime.exists());
    assert!(!hub.root.join("local/Cataly/uninstalling").exists());
}

#[test]
fn confirmed_uninstall_refuses_a_different_image_and_an_unreachable_lock_holder() {
    let mut hub = TestHub::new("[update]\ncheck = false\n");
    let runtime = install_for_wizard(&hub);
    // Same version, state and pipe, but this executable is not from the installation.
    hub.start();
    let refused = remove(&hub, &runtime).output().unwrap();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert_eq!(hub.json(&["status", "--json"])["pid"], hub.pid());
    assert!(hub.stop().success());

    let lock = fs::File::open(hub.state().join("hub.lock")).unwrap();
    lock.try_lock().unwrap();
    let refused = remove(&hub, &runtime).output().unwrap();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert!(runtime.is_file());
    assert!(!hub.root.join("local/Cataly/uninstalling").exists());
    drop(lock);

    // A failed cleanup already revoked startup and removed the bridge. Its tombstone
    // forbids starting the hub, not completing the explicitly requested removal.
    fs::remove_file(hub.root.join("home/.omp/agent/extensions/cataly.ts")).unwrap();
    hub.private_file("local/Cataly/uninstalling", "123-456");
    let retry = remove(&hub, &runtime).output().unwrap();
    assert!(retry.status.success(), "{}", text(&retry));
    wait_for_cleanup(&hub);
}

#[test]
fn confirmed_uninstall_leaves_a_running_job_alone() {
    let mut hub = TestHub::new("");
    let shell = Path::new(&std::env::var_os("SystemRoot").unwrap())
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let argv = serde_json::json!([
        shell,
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "$gate = [IO.Path]::Combine($env:USERPROFILE, 'release'); \
         [IO.File]::WriteAllText([IO.Path]::Combine($env:USERPROFILE, 'ready'), 'running'); \
         while (-not [IO.File]::Exists($gate)) { [Threading.Thread]::Sleep(50) }; \
         [Console]::WriteLine('done')"
    ]);
    hub.write_config(&format!(
        "[jobs.owner]\nkind = 'probe'\nevery = '1h'\nargv = {argv}\ncwd = {}\n",
        support::toml_path(&hub.root)
    ));
    let runtime = install_for_wizard(&hub);
    hub.start_as(runtime.to_str().unwrap());
    // Wait for the actual child, not just a scheduler claim before process creation.
    let ready = hub.root.join("home/ready");
    hub.until(Duration::from_secs(10), || ready.exists().then_some(()));
    assert_eq!(hub.job("owner")["state"], "running");
    let refused = remove(&hub, &runtime).output().unwrap();
    assert_eq!(refused.status.code(), Some(6), "{}", text(&refused));
    assert!(text(&refused).contains("busy"), "{}", text(&refused));
    assert_eq!(hub.job("owner")["state"], "running");
    fs::write(hub.root.join("home/release"), "").unwrap();
    // The child exits before the probe commits its outcome and releases its running claim.
    let finished = hub.until(Duration::from_secs(10), || {
        let job = hub.job("owner");
        (job["state"] != "running").then_some(job)
    });
    assert_eq!(finished["last_run"]["exit_code"], 0, "{finished}");
    assert_eq!(finished["last_run"]["outcome"], "fired", "{finished}");
}
