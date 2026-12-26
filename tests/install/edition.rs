//! The 0.3.0 updater probes a staged executable before activation. Its Core build
//! requires a positive response; its Full build refuses that same response.
use std::fs;

use super::*;

#[test]
fn only_a_staged_upgrade_of_an_active_core_install_advertises_core() {
    let hub = sandbox("");
    let program = root(&hub);
    let records = program.join("records");
    let stage = program.join("staging/stage-12-34");
    fs::create_dir_all(&records).unwrap();
    fs::create_dir_all(&stage).unwrap();
    let binary = stage.join("cataly");
    fs::copy(BIN, &binary).unwrap();
    let probe = |path: &Path| {
        let out = run(&hub, path, &["version", "--json"]);
        assert!(out.status.success(), "{}", text(&out));
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        report.get("edition").cloned()
    };
    let record = records.join("0.3.0.json");
    let marker = records.join("0.3.0.core");
    let pointer = program.join("current");
    std::os::unix::fs::symlink("versions/0.3.0", &pointer).unwrap();
    let digest = sha256(b"previous image");
    let mut old = serde_json::json!({"edition": "core", "binary_sha256": digest});
    let save = |receipt: &Value| fs::write(&record, receipt.to_string()).unwrap();
    save(&old);
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(probe(&binary), Some(Value::from("core")));
    assert_eq!(probe(BIN.as_ref()), None);

    // An older rollback may have dropped the field but kept the digest.
    fs::write(&marker, &digest).unwrap();
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o600)).unwrap();
    old["edition"] = "full".into();
    save(&old);
    assert_eq!(probe(&binary), None);
    old.as_object_mut().unwrap().remove("edition");
    save(&old);
    assert_eq!(probe(&binary), Some(Value::from("core")));
    fs::write(&marker, sha256(b"another image")).unwrap();
    assert_eq!(probe(&binary), None);
    fs::write(&marker, digest).unwrap();
    fs::remove_file(&pointer).unwrap();
    std::os::unix::fs::symlink("versions/0.3.1", pointer).unwrap();
    assert_eq!(probe(&binary), None, "a previous release is not active");
}

#[test]
fn cached_bootstrap_can_supply_the_old_name_only_for_identical_signed_bytes() {
    let hub = sandbox("");
    let dir = release(&hub.root.join("assets"), &variant(V1, false), V1);
    let binary = dir.join(binary_name(V1));
    let legacy = dir.join(format!("{}-core", binary_name(V1)));
    let install = || {
        run(
            &hub,
            BIN.as_ref(),
            &["install", "--from", dir.to_str().unwrap()],
        )
    };
    fs::write(&legacy, b"different signed image").unwrap();
    sign_folder(&dir, SEED);
    fs::rename(&binary, &legacy).unwrap();
    let out = install();
    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    assert!(!command_link(&hub).exists());

    // The cached script downloads only the old name, not the canonical one.
    fs::hard_link(&legacy, &binary).unwrap();
    sign_folder(&dir, SEED);
    fs::remove_file(&binary).unwrap();
    let out = install();
    assert!(out.status.success(), "{}", text(&out));
    let (out, status) = status_install(&hub);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(status["current"]["version"], V1);
    assert!(status["current"].get("edition").is_none());
    let before = snapshot(&hub);
    fs::rename(&legacy, &binary).unwrap();
    let out = install_sh(&hub, &dir);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(snapshot(&hub), before);
}
