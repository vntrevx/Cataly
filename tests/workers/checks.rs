//! The light check of idle workers: `hello` and `status` over a connection the hub closes again,
//! every `check` interval, or when the owner opens a worker's details on the ops panel.

use super::*;

const OPS: &str = "600000000000000002";
/// A check, the first in a hub run, a sweep and the panel's once-a-minute edit.
const CHECKED: Duration = Duration::from_secs(150);

/// A hub with the fake `ssh` and an ops room in the fake Discord, and the worker `box` enrolled
/// while the hub is down: the hub has never reached it.
fn ops_hub(fake: &FakeDiscord) -> (TestHub, WorkerBox) {
    let hub = hub();
    let omp = hub.install_fake("omp");
    let token = hub.private_file("token", "fake-token");
    fake.channel(CH, 0, None);
    fake.channel(OPS, 0, None);
    hub.write_config(&format!(
        "[hub]\nlanguage = \"ko\"\n[omp]\npath = \"{}\"\n{}\n\
         [destinations.cataly-ops]\nkind = \"discord\"\nchannel = \"{OPS}\"\n",
        omp.display(),
        fake.config(&token, OWNER, &[CH])
    ));
    let w = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &w, "dev@box", &[]);
    (hub, w)
}

/// Every text of the panel message as it is now.
fn panel_text(fake: &FakeDiscord) -> String {
    fn walk(v: &Value, out: &mut String) {
        match v {
            Value::Object(m) => {
                if let Some(Value::String(s)) = m.get("content") {
                    out.push_str(s);
                    out.push('\n');
                }
                m.values().for_each(|v| walk(v, out));
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = String::new();
    if let Some(panel) = fake.bot_messages(OPS).first() {
        walk(&panel["components"], &mut out);
    }
    out
}

/// `box` in `worker list`.
fn listed(hub: &TestHub) -> Value {
    list(hub).into_iter().find(|w| w["name"] == "box").unwrap()
}

/// The fake `ssh`'s connections to `box` so far.
fn connections(hub: &TestHub) -> usize {
    std::fs::read_to_string(hub.root.join("bin/ssh-data/log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == "dev@box:22")
        .count()
}

/// The owner's press of `box`'s details button; its answer.
fn details(fake: &FakeDiscord) -> Value {
    let message = fake.bot_messages(OPS)[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let before = fake.calls("POST", "/callback").len();
    fake.press(OWNER, OPS, &message, "ops:worker:box");
    fake.wait(WAIT, |f| {
        f.calls("POST", "/callback")
            .get(before)
            .map(|s| s.body.clone())
    })
}

fn details_text(answer: &Value) -> &str {
    answer["data"]["components"][0]["components"][2]["content"]
        .as_str()
        .unwrap()
}

/// An idle worker the hub never reached is checked by itself: its versions, OS and figures reach
/// `worker list` and the panel, its connection is closed again, and no OMP session starts on it.
/// The owner's details press checks it once more.
#[test]
fn an_idle_worker_is_checked_and_shown_on_the_panel() {
    let fake = FakeDiscord::start();
    let (mut hub, w) = ops_hub(&fake);
    let enrolled = connections(&hub);
    hub.start();
    let version = env!("CARGO_PKG_VERSION");
    let checked = hub.until(CHECKED, || {
        let v = listed(&hub);
        v["checked_ms"].is_i64().then_some(v)
    });
    assert_eq!(checked["state"], "idle", "closed again: {checked}");
    assert_eq!(checked["version"], version, "{checked}");
    assert_eq!(checked["omp"], "omp/19.1.1", "{checked}");
    assert_eq!(checked["os"], std::env::consts::OS, "{checked}");
    assert!(checked["resources"]["disk_free_gb"].is_u64(), "{checked}");
    assert!(checked["seen_ms"].is_i64(), "{checked}");
    assert_eq!(connections(&hub), enrolled + 1);
    assert!(
        !w.root.join("bin/omp-data/launch").exists(),
        "a check starts no OMP session"
    );

    let line = format!("🛰️ box ⚪ 쉬는 중 (연결 가능) · Cataly {version} · 작업 세션 0/1 · 부하 ");
    hub.until(CHECKED, || panel_text(&fake).contains(&line).then_some(()));
    // The owner's press shows what the hub knows and checks again, once the last check is 30 s old.
    std::thread::sleep(Duration::from_secs(31));
    let answer = details(&fake);
    let facts = details_text(&answer);
    let prefix = format!("상태: ⚪ 쉬는 중 (연결 가능)\nCataly: {version}\n");
    assert!(facts.starts_with(&prefix), "{facts}");
    assert!(facts.contains("\n부하: `"), "{facts}");
    assert!(
        facts.ends_with("\n🔄 지금 확인하고 있어요. 끝나면 상황판에 반영돼요."),
        "{facts}"
    );
    let again = hub.until(WAIT, || {
        let v = listed(&hub);
        (v["checked_ms"].as_i64() > checked["checked_ms"].as_i64()).then_some(v)
    });
    assert_eq!(again["state"], "idle", "{again}");
    assert_eq!(connections(&hub), enrolled + 2);
    // A second press within the 30 s asks nothing more.
    let soon = details(&fake);
    assert!(!details_text(&soon).contains("🔄"), "{soon}");
    assert_eq!(connections(&hub), enrolled + 2);
    assert!(hub.stop().success());
}

/// A worker whose check fails is offline, with the reason, on the panel too; the owner's press
/// within the minute after the failure does not try it again.
#[test]
fn a_failed_check_shows_the_worker_offline() {
    let fake = FakeDiscord::start();
    let (mut hub, _w) = ops_hub(&fake);
    hub.fixture("ssh", "down", Some(""));
    hub.start();
    let failed = hub.until(CHECKED, || {
        let v = listed(&hub);
        v["checked_ms"].is_i64().then_some(v)
    });
    assert_eq!(failed["state"], "offline", "{failed}");
    assert!(
        failed["reason"]
            .as_str()
            .unwrap()
            .contains("connect to host box"),
        "{failed}"
    );
    hub.until(CHECKED, || {
        panel_text(&fake)
            .contains("🛰️ box 🔴 연결 끊김 · 작업 세션 0/1\n")
            .then_some(())
    });
    let tries = connections(&hub);
    let answer = details(&fake);
    let facts = details_text(&answer);
    assert!(facts.starts_with("상태: 🔴 연결 끊김\n"), "{facts}");
    assert!(!facts.contains("🔄"), "{facts}");
    assert_eq!(connections(&hub), tries);
    // The event is recorded after the state the panel shows: wait for it, then count.
    let kinds = hub.until(WAIT, || {
        let kinds = hub.event_kinds();
        kinds.iter().any(|k| k == "worker.offline").then_some(kinds)
    });
    let offline = kinds.iter().filter(|k| *k == "worker.offline").count();
    assert_eq!(offline, 1, "{kinds:?}");
    assert!(hub.stop().success());
}

#[test]
fn idle_alerts_only_skip_the_selected_workers_lead_notices() {
    let (mut hub, repo) = lane_hub("");
    let names = ["box", "other", "waiting"];
    for name in names {
        let worker = WorkerBox::new(&hub, name, 22);
        enrol(&hub, &worker, &format!("dev@{name}"), &[]);
    }
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(
        &config
            .replace("[workers.box]", "[workers.box]\nidle_alerts = false")
            .replace(
                "[workers.waiting]",
                "[workers.waiting]\nidle_alerts = false",
            ),
    );
    hub.fixture("ssh", "down", Some(""));
    start(&mut hub);
    for name in names {
        assert!(!hub.cli(&["worker", "doctor", name]).status.success());
    }
    // Inspect only events the router has passed, including the quiet online notices.
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let mut query = db
        .prepare(
            "SELECT e.subject, e.kind, i.urgent FROM events e LEFT JOIN inbox i
               ON i.target = 'lead' AND i.identity = 'event:' || e.id
             WHERE e.kind IN ('worker.offline', 'worker.online')
               AND e.id <= (SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'lead_cursor')
             ORDER BY e.subject, e.kind",
        )
        .unwrap();
    let mut routed = |count| {
        hub.until(WAIT, || {
            let rows = query
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<bool>>(2)?,
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            (rows.len() >= count).then_some(rows)
        })
    };
    assert_eq!(routed(3).len(), 3);
    let open = json!({
        "key": "later", "title": "Wait", "brief": "Work.", "worker": "waiting", "cwd": repo,
        "checks": [{ "kind": "command", "argv": ["true"] }]
    });
    let queued = lane(&hub, "open", &open).unwrap();
    assert!(queued["outcome"].as_str().unwrap().starts_with("queued: "));
    std::fs::remove_file(hub.root.join("bin/ssh-data/down")).unwrap();
    for name in names {
        assert!(hub.cli(&["worker", "doctor", name]).status.success());
    }
    assert_eq!(
        routed(6),
        [
            ("box".into(), "worker.offline".into(), None),
            ("box".into(), "worker.online".into(), None),
            ("other".into(), "worker.offline".into(), Some(true)),
            ("other".into(), "worker.online".into(), Some(false)),
            ("waiting".into(), "worker.offline".into(), None),
            ("waiting".into(), "worker.online".into(), Some(false)),
        ]
    );
    assert!(hub.stop().success());
}

/// A lane's connection is never checked over a new one nor closed: the check asks `status` over
/// it, and the lane runs on.
#[test]
fn a_check_reuses_a_lanes_connection() {
    let (mut hub, repo) = lane_hub("");
    let w = WorkerBox::new(&hub, "box", 22);
    enrol(&hub, &w, "dev@box", &[]);
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    hub.write_config(&config.replace("[workers.box]\n", "[workers.box]\ncheck = \"1m\"\n"));
    start(&mut hub);
    let open = json!({
        "key": "held", "title": "Held", "brief": "Work.",
        "checks": [{ "kind": "command", "argv": ["true"] }],
        "cwd": repo, "worker": "box",
    });
    assert_eq!(lane(&hub, "open", &open).unwrap()["outcome"], "started");
    let tries = connections(&hub);
    let checked = hub.until(CHECKED, || {
        let v = listed(&hub);
        v["checked_ms"].is_i64().then_some(v)
    });
    assert_eq!(checked["state"], "online", "{checked}");
    assert_eq!(checked["lanes"], 1, "{checked}");
    assert!(checked["resources"]["load"].is_u64(), "{checked}");
    assert_eq!(connections(&hub), tries);
    let rec = record(&hub, "held");
    assert_eq!(rec["live"], true, "{rec}");
    assert!(rec["lost"].is_null(), "{rec}");
    hub.stop();
}

/// The owner's case: the connection a `worker doctor` left open ends while nothing runs on it, as
/// when a second `worker add` starts a new `serve` of this hub, which ends the older one with TERM.
/// The worker stays idle, with no `worker.offline` event, and its check, due at once, reaches it
/// again and closes that connection.
#[test]
fn an_idle_connection_that_ends_leaves_the_worker_idle() {
    let mut hub = hub();
    let w = WorkerBox::new(&hub, "box", 22);
    let hub_id = enrol(&hub, &w, "dev@box", &[]);
    hub.start();
    let doctor = hub.cli(&["worker", "doctor", "box"]);
    assert!(doctor.status.success(), "{doctor:?}");
    assert_eq!(listed(&hub)["state"], "online");
    // Past the 10 s that make a connection idle, its `serve` ends.
    std::thread::sleep(Duration::from_secs(11));
    let tries = connections(&hub);
    let ended = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let pid = w.serve_pid(&hub_id).unwrap();
    let term = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap();
    assert!(term.success());
    let after_end = hub.until(WAIT, || {
        let v = listed(&hub);
        (v["state"] != "online").then_some(v)
    });
    assert_eq!(after_end["state"], "idle", "{after_end}");
    assert!(after_end["reason"].is_null(), "{after_end}");
    let checked = hub.until(CHECKED, || {
        let v = listed(&hub);
        v["checked_ms"]
            .as_u64()
            .is_some_and(|at| u128::from(at) > ended)
            .then_some(v)
    });
    assert_eq!(checked["state"], "idle", "closed again: {checked}");
    assert!(checked["resources"]["load"].is_u64(), "{checked}");
    assert_eq!(connections(&hub), tries + 1);
    let kinds = hub.event_kinds();
    assert!(!kinds.iter().any(|k| k == "worker.offline"), "{kinds:?}");
    assert!(hub.stop().success());
}
