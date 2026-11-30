//! Contract suite, Discord end to end against stock OMP (milestone 2 checks 1, 2 and 7, and the wake
//! measurement of DESIGN 2.3): the hub with intake on the fake Discord (`tests/support/discord.rs`)
//! and the lead on stock OMP with the loopback fake model, in an isolated agent directory. Runs only
//! with `CATALY_CONTRACT_OMP=1` (`CATALY_CONTRACT_OMP_PATH` selects the executable).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use support::TestHub;
use support::discord::{FakeDiscord, Gw};
use support::model::{FakeModel, models_yml};

const OWNER: &str = "400000000000000001";
const OTHER: &str = "400000000000000002";
const CH: &str = "600000000000000001";
const WAIT: Duration = Duration::from_secs(120);

fn enabled() -> bool {
    let on = std::env::var("CATALY_CONTRACT_OMP").as_deref() == Ok("1");
    if !on {
        eprintln!("skipped: set CATALY_CONTRACT_OMP=1 to run the OMP contract suite");
    }
    on
}

fn installed_omp() -> PathBuf {
    if let Some(path) = std::env::var_os("CATALY_CONTRACT_OMP_PATH") {
        return PathBuf::from(path);
    }
    let path = std::env::var_os("PATH").expect("PATH");
    std::env::split_paths(&path)
        .map(|dir| dir.join("omp"))
        .find(|p| p.is_file())
        .expect("omp on PATH")
}

/// A hub whose lead runs stock OMP on the fake model and whose intake uses the fake Discord.
fn hub(fake: &FakeDiscord, model: &FakeModel, discord_extra: &str) -> TestHub {
    hub_with_lead_dir(fake, model, discord_extra, Some("work"))
}

fn hub_with_lead_dir(
    fake: &FakeDiscord,
    model: &FakeModel,
    discord_extra: &str,
    lead_dir: Option<&str>,
) -> TestHub {
    let mut hub = TestHub::new("");
    let agent = hub.root.join("agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("models.yml"),
        models_yml(model.port, &["primary"]),
    )
    .unwrap();
    hub.env.push(("PI_CODING_AGENT_DIR".into(), agent));
    let token = hub.private_file("token", "fake-token");
    fake.channel(CH, 0, None);
    let cwd = lead_dir.map_or_else(String::new, |dir| {
        let dir = hub.root.join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        format!("cwd = \"{}\"\n", dir.display())
    });
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[sessions]\nextra_flags = [\"--no-skills\", \"--no-rules\", \"--no-context-files\"]\n\
         [lead]\nmodel = \"fake/primary\"\n{cwd}{}{discord_extra}",
        installed_omp().display(),
        fake.config(&token, OWNER, &[CH])
    ));
    hub
}

fn settled(hub: &TestHub) -> Value {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let lead = hub.json(&["lead", "status", "--json"]);
        let discord = hub.json(&["discord", "status", "--json"]);
        if lead["phase"] == "live"
            && lead["session"]["status"] == "idle"
            && lead["sent"] == 0
            && lead["waiting"] == 0
            && discord["healthy"] == true
            && discord["counts"]["answers_waiting"] == 0
        {
            return discord;
        }
        if std::time::Instant::now() >= deadline {
            let inbox = hub.json(&["lead", "inbox", "--json"]);
            panic!("not settled within {WAIT:?}: lead {lead}\ndiscord {discord}\ninbox {inbox}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn reference(c: &support::discord::Seen) -> Option<String> {
    c.body["message_reference"]["message_id"]
        .as_str()
        .map(str::to_string)
}

/// Checks 1 and 2 with stock OMP, the end-to-end wake latency, RSS with Discord connected and the
/// lead attached, and reconnect to catch-up complete.
#[test]
fn discord_requests_against_stock_omp() {
    if !enabled() {
        return;
    }
    let fake = FakeDiscord::start();
    let model = FakeModel::start();
    let mut hub = hub(&fake, &model, "");
    hub.start();
    settled(&hub);
    // The recap the bridge's start queues is a quiet note: it waits (not counted as waiting) and
    // goes out with the first wake.
    let notes = hub.until(WAIT, || {
        let inbox = hub.json(&["lead", "inbox", "--json"]);
        (!inbox.as_array()?.is_empty()).then_some(inbox)
    });
    assert_eq!(notes.as_array().unwrap().len(), 1, "{notes}");
    assert_eq!(notes[0]["wakes"], false, "{notes}");
    assert!(
        notes[0]["preview"].as_str().unwrap().starts_with("[recap]"),
        "{notes}"
    );
    assert_eq!(hub.json(&["lead", "status", "--json"])["notes"], 1);
    let mut id = 800_000_000_000_000_100u64;
    let wakes = 40;
    for n in 0..wakes {
        id += 1;
        fake.say(FakeDiscord::message(CH, id, OWNER, &format!("hello {n}")));
        let created = fake.wait_creates(n + 1, WAIT);
        assert_eq!(reference(&created[n]), Some(id.to_string()));
        assert_eq!(created[n].body["content"], "ok");
        settled(&hub);
        if n == 0 {
            let inbox = hub.json(&["lead", "inbox", "--json"]);
            assert_eq!(
                inbox,
                serde_json::json!([]),
                "the recap went out with the first wake"
            );
        }
    }
    let s = settled(&hub);
    assert_eq!(s["counts"]["owed_settled"], wakes, "{s}");
    assert_eq!(fake.calls("PUT", "/reactions/%F0%9F%91%80/").len(), wakes);
    fake.wait(WAIT, |f| {
        (f.calls("PUT", "/reactions/%E2%9C%85/").len() == wakes).then_some(())
    });
    // Check 2: a second message while the lead works is a follow-up answered after the first. The
    // lead works once the model has the slow request: the session status reads `unknown` during a
    // turn (no fresh readback, HOST req. 36), so it cannot tell.
    let (slow, next) = (id + 1, id + 2);
    let asked = model.seen().len();
    fake.say(FakeDiscord::message(CH, slow, OWNER, "SLOW please"));
    hub.until(WAIT, || (model.seen().len() > asked).then_some(()));
    fake.say(FakeDiscord::message(CH, next, OWNER, "and then this"));
    let created = fake.wait_creates(wakes + 2, WAIT);
    assert_eq!(reference(&created[wakes]), Some(slow.to_string()));
    assert_eq!(reference(&created[wakes + 1]), Some(next.to_string()));
    settled(&hub);
    // Reconnects: each op 7 is resumed and caught up.
    for n in 0..5 {
        fake.gw(Gw::Op7);
        fake.wait_connections(n + 2, WAIT);
        settled(&hub);
    }
    let stats = hub.json(&["stats", "--json"]);
    eprintln!(
        "MEASURE discord_wake={} catch_up={} rss_discord_lead={} hub_wake={} agent_start={}",
        stats["discord_wake_latency"],
        stats["discord_catch_up_latency"],
        stats["rss_bytes"],
        stats["wake_latency"],
        stats["agent_start_latency"]
    );
    assert!(
        stats["discord_wake_latency"]["count"].as_u64().unwrap() >= u64::try_from(wakes).unwrap()
    );
    assert!(hub.stop().success());
}

#[test]
fn owner_message_restarts_a_home_lead_on_the_same_transcript() {
    if !enabled() {
        return;
    }
    let fake = FakeDiscord::start();
    let model = FakeModel::start();
    let mut hub = hub_with_lead_dir(&fake, &model, "", None);
    hub.start();
    settled(&hub);
    let before = hub.json(&["lead", "status", "--json"])["session"].clone();
    let source = 800_000_000_000_000_301u64;
    fake.say(FakeDiscord::message(
        CH,
        source,
        OWNER,
        &format!("Restart the lead\nCALL cataly_lead {{\"op\":\"lead.restart\",\"message\":\"discord:{CH}/{source}\"}}"),
    ));
    // Fail with the tool response, rather than timing out on the restart event if admission fails.
    let tool = hub.until(Duration::from_secs(10), || {
        model.bodies().iter().find_map(|body| {
            body["messages"]
                .as_array()?
                .iter()
                .find_map(|msg| (msg["role"] == "tool").then(|| msg["content"].to_string()))
        })
    });
    assert!(tool.contains("lead restart accepted"), "{tool}");
    let result = hub.until(Duration::from_secs(15), || {
        hub.events().into_iter().find(|event| {
            event["kind"] == "owner.op"
                && event["text"]
                    .as_str()
                    .is_some_and(|s| s.contains("lead.restart"))
        })
    });
    assert!(
        result["text"].as_str().unwrap().ends_with("restarted"),
        "{result}"
    );
    let after = hub.json(&["lead", "status", "--json"]);
    assert_eq!(after["phase"], "live", "{after}");
    assert_ne!(after["session"]["handle"], before["handle"], "{after}");
    for field in ["session_id", "session_file", "cwd"] {
        assert_eq!(after["session"][field], before[field], "{after}");
    }
    assert!(hub.stop().success());
}

/// Check 7 with stock OMP: the `ask` tool's question (structured questions over rpc-ui) is posted
/// with buttons; a press by someone else is refused; the owner's press answers OMP, and the turn's
/// final answer is posted.
#[test]
fn ask_tool_answered_from_discord() {
    if !enabled() {
        return;
    }
    let fake = FakeDiscord::start();
    let model = FakeModel::start();
    let mut hub = hub(&fake, &model, "form_default_after = \"10m\"\n");
    hub.start();
    settled(&hub);
    let source = 800_000_000_000_000_201u64;
    fake.say(FakeDiscord::message(CH, source, OWNER, "ASK me something"));
    let q = fake.wait(WAIT, |f| {
        f.bot_messages(CH)
            .into_iter()
            .find(|m| m["components"].as_array().is_some_and(|c| !c.is_empty()))
    });
    assert!(
        q["content"].as_str().unwrap().contains("Pick a color"),
        "{q}"
    );
    let qid = q["id"].as_str().unwrap();
    let blue = q["components"][0]["components"][1]["custom_id"]
        .as_str()
        .unwrap();
    fake.press(OTHER, CH, qid, blue);
    let refusal = fake.wait(WAIT, |f| f.calls("POST", "/callback").into_iter().next());
    assert_eq!(refusal.body["type"], 4);
    fake.press(OWNER, CH, qid, blue);
    let answer = fake.wait(WAIT, |f| {
        f.creates()
            .into_iter()
            .find(|c| reference(c) == Some(source.to_string()))
    });
    assert_eq!(answer.body["content"], "ok");
    let lead = hub.json(&["lead", "status", "--json"]);
    assert!(
        lead["session"]["dialogs"].as_array().unwrap().is_empty(),
        "{lead}"
    );
    assert!(hub.stop().success());
}

/// Measurement (DESIGN 2.3): hub RSS with Discord connected, the lead attached and every owner job
/// kind live (`github` and `pr` on the fake `gh`, `quota` on stock OMP, `backup` on a local tree,
/// `health`, `items`, `pressure`), idle 10 s after one answered request.
#[test]
fn rss_with_discord_lead_and_owner_jobs() {
    if !enabled() {
        return;
    }
    let fake = FakeDiscord::start();
    let model = FakeModel::start();
    let probe = TestHub::new("");
    let gh = probe.install_fake("gh");
    let tree = probe.root.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&tree)
        .env("HOME", &probe.root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(git.success());
    let watched = probe.private_file("watched", "x");
    let jobs = format!(
        "\n[jobs.gh]\nkind = \"github\"\ngh = \"{gh}\"\nnotifications = false\nlogin = \"me\"\n\
         repos = [{{ repo = \"o/r\", authors = [\"me\"] }}]\n\
         [jobs.pr]\nkind = \"pr\"\ngh = \"{gh}\"\nlogin = \"me\"\n\
         [jobs.q]\nkind = \"quota\"\n\
         [jobs.bk]\nkind = \"backup\"\ndir = \"{}\"\nname = \"Backup\"\nemail = \"b@example.org\"\n\
         [jobs.h]\nkind = \"health\"\nfiles = [{{ path = \"{}\", max_age = \"1h\" }}]\n\
         [jobs.mail]\nkind = \"items\"\nargv = [\"echo\", \"one\"]\n\
         [jobs.host]\nkind = \"pressure\"\n",
        tree.display(),
        watched.display(),
        gh = gh.display()
    );
    let mut hub = hub(&fake, &model, &jobs);
    hub.start();
    settled(&hub);
    fake.say(FakeDiscord::message(
        CH,
        800_000_000_000_000_300,
        OWNER,
        "hello",
    ));
    fake.wait_creates(1, WAIT);
    settled(&hub);
    std::thread::sleep(Duration::from_secs(10));
    let listed = hub.json(&["job", "list", "--json"]).to_string();
    for name in ["gh", "pr", "q", "bk", "h", "mail", "host"] {
        assert!(listed.contains(&format!("\"{name}\"")), "{listed}");
    }
    let stats = hub.json(&["stats", "--json"]);
    eprintln!("MEASURE rss_discord_lead_owner_jobs={}", stats["rss_bytes"]);
    assert!(hub.stop().success());
}
