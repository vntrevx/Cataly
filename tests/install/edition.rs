//! No edition flag on a rerun: use the active native installation, not the release default.
use super::*;

fn implicit(hub: &TestHub, dir: &Path) -> Output {
    with_env(hub, Path::new("sh"))
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"))
        .arg(dir)
        .output()
        .unwrap()
}

#[test]
fn bootstrap_keeps_the_active_edition_on_reinstall_and_upgrade() {
    let hub = sandbox("");
    let first = release(&hub.root.join("first"), &variant(V1, false), V1);
    let out = install_sh(&hub, &first);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(status_install(&hub).1["current"]["edition"], EDITION);
    let before = snapshot(&hub);
    let out = implicit(&hub, &first);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(snapshot(&hub), before);

    // A pre-Core CLI settling rollback roles omits edition, even for a Core release.
    let file = root(&hub).join(format!("records/{V1}.json"));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("edition");
    std::fs::write(&file, serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    assert_eq!(status_install(&hub).1["current"]["edition"], EDITION);
    let before = snapshot(&hub);
    let out = implicit(&hub, &first);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(snapshot(&hub), before);
    let version = bump(V1, 1);
    let next = release(&hub.root.join("next"), &variant(&version, false), &version);
    let out = implicit(&hub, &next);
    assert!(out.status.success(), "{}", text(&out));
    let (out, status) = status_install(&hub);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(status["current"]["version"], version);
    assert_eq!(status["current"]["edition"], EDITION);
    assert_eq!(status["previous"]["edition"], EDITION);
    assert_eq!(
        status["current"]["binary_sha256"],
        sha256(&std::fs::read(next.join(binary_name(&version))).unwrap())
    );
}
