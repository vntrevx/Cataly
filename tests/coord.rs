//! Coordination acceptance checks through the real hub with fake OMP and `gh`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use support::TestHub;

const WAIT: Duration = Duration::from_secs(40);

/// A hub with lane settings; Unix also supplies the fake OMP and `gh` used by the queue tests.
fn coord_hub(extra: &str) -> (TestHub, PathBuf) {
    #[cfg(unix)]
    let mut hub = TestHub::new("");
    #[cfg(windows)]
    let hub = TestHub::new("");
    #[cfg(unix)]
    let omp = {
        let omp = hub.install_fake("omp");
        hub.install_fake("gh");
        for f in ["rpc", "turns"] {
            hub.fixture("omp", f, Some(""));
        }
        let bin = hub.root.join("bin");
        let mut path = bin.into_os_string();
        path.push(":");
        path.push(support::path_without_omp());
        hub.env.push(("PATH".into(), PathBuf::from(path)));
        format!("[omp]\npath = {}\n", support::toml_path(&omp))
    };
    #[cfg(windows)]
    let omp = "";
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    hub.write_config(&format!(
        "{omp}[lanes]\nmodel = \"fake/primary\"\ncwd = {}\nobjection = \"2s\"\n{extra}",
        support::toml_path(&work)
    ));
    (hub, work)
}

fn start(hub: &mut TestHub) {
    hub.start();
    #[cfg(unix)]
    hub.until(WAIT, || {
        hub.json(&["status", "--json"])["omp"]
            .is_object()
            .then_some(())
    });
}

fn open_params(key: &str) -> Value {
    json!({
        "key": key,
        "title": format!("Work {key}"),
        "brief": "Do the work.",
        "checks": [{ "kind": "command", "argv": ["true"] }],
    })
}

fn record(hub: &TestHub, key: &str) -> Value {
    hub.call("lane", json!({ "op": "status", "key": key }))
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["key"] == key)
        .cloned()
        .unwrap_or(Value::Null)
}

/// Upgrading never drops dependencies from an already queued launch and runs it early.
#[test]
fn legacy_predecessor_launch_stays_held_and_can_be_cancelled() {
    let (mut hub, _) = coord_hub("");
    start(&mut hub);
    let input = open_params("old-queue");
    let mut rejected = input.clone();
    rejected["op"] = json!("open");
    rejected["after"] = json!(["not-finished"]);
    assert!(hub.call("lane", rejected).unwrap_err().contains("after"));
    assert!(hub.stop().success());
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let doc = json!({
        "key": "old-queue", "input": input, "after": ["not-finished"], "priority": 5,
        "created_ms": 0, "expires_ms": i64::MAX, "state": "pending",
        "told": null, "note": null
    });
    db.execute(
        "INSERT INTO coord (kind,id,version,at_ms,doc) VALUES ('queued','old-queue',1,0,?1)",
        [doc.to_string()],
    )
    .unwrap();
    drop(db);
    start(&mut hub);
    let queued = hub
        .call("lane", json!({"op": "queued", "key": "old-queue"}))
        .unwrap();
    assert_eq!(queued["queued"][0]["ready"], false);
    assert!(
        queued["queued"][0]["held"]
            .as_str()
            .unwrap()
            .contains("predecessor launches were removed")
    );
    assert!(
        hub.call("lane", json!({"op": "start", "key": "old-queue"}))
            .unwrap_err()
            .contains("predecessor launches were removed")
    );
    assert_eq!(record(&hub, "old-queue"), Value::Null);
    hub.call("lane", json!({"op": "cancel", "key": "old-queue"}))
        .unwrap();
    assert!(hub.stop().success());
}

/// A launch 0.2.10 queued with a `pr_policy` check is never started without it: it shows as
/// refused with the reason, the lead is told once to queue it again with a command check, and
/// starting it is refused.
#[test]
fn a_queued_launch_with_a_retired_check_is_refused_and_told_once() {
    let (mut hub, _) = coord_hub("");
    start(&mut hub);
    assert!(hub.stop().success());
    let mut input = open_params("old-policy");
    input["checks"] = json!([{ "kind": "pr_policy", "repo": "o/r", "number": 7 }]);
    let doc = json!({
        "key": "old-policy", "input": input, "after": [], "priority": 5,
        "created_ms": 0, "expires_ms": i64::MAX, "state": "pending",
        "told": null, "note": null
    });
    rusqlite::Connection::open(hub.state().join("cataly.db"))
        .unwrap()
        .execute(
            "INSERT INTO coord (kind,id,version,at_ms,doc) VALUES ('queued','old-policy',1,0,?1)",
            [doc.to_string()],
        )
        .unwrap();
    start(&mut hub);
    let queued = hub
        .call("lane", json!({"op": "queued", "key": "old-policy"}))
        .unwrap();
    assert_eq!(queued["queued"][0]["ready"], false);
    let held = queued["queued"][0]["held"].as_str().unwrap().to_string();
    assert!(
        held.starts_with("refused: ") && held.contains("pr_policy is no longer supported"),
        "{held}"
    );
    let told = |hub: &TestHub| {
        hub.events()
            .into_iter()
            .filter(|e| e["kind"] == "work.queued" && e.to_string().contains("refused"))
            .count()
    };
    hub.until(WAIT, || (told(&hub) == 1).then_some(()));
    assert!(
        hub.call("lane", json!({"op": "start", "key": "old-policy"}))
            .unwrap_err()
            .contains("pr_policy is no longer supported")
    );
    assert_eq!(record(&hub, "old-policy"), Value::Null);
    // The entry remembers it was told, so a later sweep (after a restart too) tells nothing new.
    assert!(hub.stop().success());
    let told_doc: String = rusqlite::Connection::open(hub.state().join("cataly.db"))
        .unwrap()
        .query_row(
            "SELECT json_extract(doc, '$.told') FROM coord WHERE kind = 'queued' AND id = 'old-policy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(told_doc, held);
    start(&mut hub);
    assert_eq!(told(&hub), 1);
    hub.call("lane", json!({"op": "cancel", "key": "old-policy"}))
        .unwrap();
    assert!(hub.stop().success());
}

#[test]
fn config_check_warns_once_for_each_supported_alias() {
    let hub = TestHub::new(
        "[lead]\nmodel = 'fake/chat'\nlane_threads = 'lead'\n\
         [lanes]\nmodel = 'fake/work'\n\
         [workers.box]\ndestination = 'dev@box'\nlanes = 2\n",
    );
    let checked = hub.json(&["config", "check", "--json"]);
    let warnings = checked["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 5, "{warnings:?}");
    for (alias, replacement) in [
        ("lead ", "cataly"),
        ("lanes ", "work"),
        ("lead.lane_threads ", "lead.work_threads"),
        ("lead.lane_threads value \"lead\" ", "\"cataly\""),
        ("workers.box.lanes ", "workers.box.work"),
    ] {
        let matches = warnings.iter().filter(|warning| {
            warning
                .as_str()
                .and_then(|text| text.strip_prefix(alias))
                .is_some_and(|notice| notice.contains("deprecated") && notice.contains(replacement))
        });
        assert_eq!(matches.count(), 1, "{alias}: {warnings:?}");
    }

    hub.write_config(
        "[cataly]\nmodel = 'fake/chat'\nwork_threads = 'cataly'\n\
         [work]\nmodel = 'fake/work'\n\
         [workers.box]\ndestination = 'dev@box'\nwork = 2\n",
    );
    let checked = hub.json(&["config", "check", "--json"]);
    assert_eq!(checked["warnings"], json!([]));
}

/// Review, merge, event commands, the planner, work items, published files, learned rules, slots,
/// transcription, the Slack member role, the load notices, lane oversight and retired lane limits
/// are gone: their ops are unknown, and their settings still pass `config check` with one warning each.
#[test]
fn removed_features_settings_are_accepted_and_ignored() {
    let (mut hub, _) = coord_hub(
        "max = 1\nstart_budget = \"180s\"\nceiling_minutes = 20\n\
         ceiling_tokens = 3000\nceiling_cost = 2.0\n\
         [coord]\nboard = [\"discord:600000000000000101\"]\n\
         [coord.review]\ncommand = [\"/bin/echo\", \"VERDICT: approve\"]\n\
         [coord.events]\nfinished = [\"/bin/echo\", \"{key}\"]\n\
         [coord.planner]\nenabled = true\nmax_open = 2\nnotes_hour = 8\ndecision_label = \"x\"\n\
         interval = \"10m\"\nmax_starts = 3\nimport_label = \"cataly\"\n\
         [coord.slots]\ncount = 2\nload = 80\nsizes = { build = 1 }\n\
         [[coord.publish]]\ndir = \"/srv/pub\"\nurl = \"https://x.test/p\"\n\
         [lanes.identities]\n\"o/r\" = \"owner@example.com\"\n\
         [lanes.shell]\ndeny = [\"(\"]\nallow = 3\n\
         [transcribe]\ncommand = [\"/bin/echo\"]\nmax_mib = 25\n\
         [slack]\nrole = \"member\"\n\
         [jobs.host]\nkind = \"pressure\"\nenabled = false\nalert_load = 150\nready_load = 80\n\
         max_sessions = 20\nmin_free_memory = 0\nmin_free_disk_gb = 0\n\
         [lanes.oversight]\nenabled = false\nfirst_reminder = \"10m\"\nsecond_reminder = \"20m\"\n\
         stall = \"40m\"\nbusy = \"20m\"\nquiet = 20\nsweep = \"5m\"\nthread_quiet = \"20m\"\n\
         [jobs.host.templates]\n\"pressure.alert\" = \"host {cause}\"\n\
         \"pressure.clear\" = \"host fine\"\n\"pressure.ready\" = \"ready\"\n\"pressure.busy\" = \"busy\"\n",
    );
    let check = hub.cli(&["config", "check"]);
    assert!(check.status.success(), "{check:?}");
    let said = String::from_utf8_lossy(&check.stdout);
    for key in [
        "coord.review",
        "coord.events",
        "coord.planner.enabled",
        "coord.planner.max_open",
        "coord.planner.decision_label",
        "coord.planner.interval",
        "coord.planner.max_starts",
        "coord.planner.import_label",
        "coord.planner.notes_hour",
        "coord.slots",
        "coord.publish",
        "coord.board",
        "lanes.shell",
        "lanes.max",
        "lanes.start_budget",
        "lanes.ceiling_minutes",
        "lanes.ceiling_tokens",
        "lanes.ceiling_cost",
        "lanes.identities",
        "transcribe",
        "slack.role",
        "jobs.host.alert_load",
        "jobs.host.ready_load",
        "jobs.host.max_sessions",
        "lanes.oversight.enabled",
        "lanes.oversight.first_reminder",
        "lanes.oversight.second_reminder",
        "lanes.oversight.stall",
        "lanes.oversight.busy",
        "lanes.oversight.quiet",
        "lanes.oversight.sweep",
        "lanes.oversight.thread_quiet",
        "jobs.host.templates.pressure.alert",
        "jobs.host.templates.pressure.clear",
        "jobs.host.templates.pressure.ready",
        "jobs.host.templates.pressure.busy",
    ] {
        assert_eq!(
            said.matches(&format!("warning: {key} belongs to a removed feature"))
                .count(),
            1,
            "{said}"
        );
    }
    assert!(!said.contains("min_free"), "{said}");
    start(&mut hub);
    for op in [
        "review",
        "merge",
        "item-add",
        "items",
        "plan",
        "plan-status",
        "publish",
        "files",
        "rule-add",
        "rule-retire",
        "rules",
        "slots",
        "ceiling",
        "priority",
    ] {
        let refused = hub
            .call("lane", json!({ "op": op, "pr": "o/r#7" }))
            .unwrap_err();
        assert!(
            refused.contains(&format!("unknown work-session op '{op}'")),
            "{refused}"
        );
    }
    assert!(hub.stop().success());
}

/// A retired manual repair cannot replace a panel's persisted identity.
#[test]
fn board_found_is_retired_and_preserves_the_uncertain_panel() {
    let (mut hub, _) = coord_hub("");
    start(&mut hub);
    assert!(hub.stop().success());
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let destination = "panel:600000000000000101";
    let doc = json!({
        "message": null, "state": "doubt", "body": "earlier panel", "at_ms": 1,
        "attempts": 1
    });
    db.execute(
        "INSERT INTO coord (kind,id,version,at_ms,doc) VALUES ('board',?1,1,1,?2)",
        [destination, &doc.to_string()],
    )
    .unwrap();
    start(&mut hub);
    let params = json!({
        "op": "board-found", "destination": destination, "message": "700000000000000001",
    });
    assert!(
        hub.call("lane", params)
            .unwrap_err()
            .contains("unknown work-session op")
    );
    let saved: String = db
        .query_row(
            "SELECT doc FROM coord WHERE kind = 'board' AND id = ?1",
            [destination],
            |row| row.get(0),
        )
        .unwrap();
    let saved: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(saved["message"], Value::Null);
    assert_eq!(saved["state"], "doubt");
    assert_eq!(saved["attempts"], 1);
    assert!(hub.stop().success());
}
