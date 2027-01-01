//! The native `/super*` commands up to the work session. The fake OMP offers no workflow, so every
//! accepted command here ends in a refusal; a workflow that runs needs stock OMP.

use super::*;
use rusqlite::OptionalExtension;
use std::fmt::Write as _;

const NAMES: [&str; 5] = [
    "super",
    "super-plan",
    "super-research",
    "super-run",
    "super-graph",
];
/// Words found nowhere but in the task.
const MARK: &str = "WORKFLOW-TASK-MARK";
const UNWATCHED: &str = "600000000000000099";

/// A live hub with work sessions and managed Superkit off; `local` declares a plugin folder.
fn workflow_hub(fake: &FakeDiscord, local: bool) -> (TestHub, PathBuf) {
    let (mut hub, cwd) = workflow_setup(fake, local);
    hub.start();
    ready(&hub);
    (hub, cwd)
}

fn workflow_setup(fake: &FakeDiscord, local: bool) -> (TestHub, PathBuf) {
    let hub = relay_hub(fake, &[], "\n[hub]\nlanguage = \"en\"\n");
    let cwd = hub.root.join("work");
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    write!(
        config,
        "\n[lanes]\nmodel = \"fake/primary\"\ncwd = \"{}\"\n",
        cwd.display()
    )
    .unwrap();
    if local {
        let plugin = hub.root.join("superkit-plugin");
        write!(
            config,
            "\n[sessions]\ncap = 2\nsuperkit_local_path = \"{}\"\n",
            plugin.display()
        )
        .unwrap();
    }
    hub.write_config(&config);
    (hub, cwd)
}

fn task(text: &str) -> Value {
    json!([{"name": "task", "type": 3, "value": text}])
}

/// The owner's own command in the test server.
fn slash(id: u64, token: &str, name: &str, room: &str, options: &Value) -> Value {
    json!({
        "id": id.to_string(), "application_id": support::discord::APP, "type": 2,
        "channel_id": room, "guild_id": GUILD, "token": token,
        "member": {"user": {"id": OWNER}},
        "data": {"name": name, "type": 1, "options": options}
    })
}

fn send(fake: &FakeDiscord, command: &Value) {
    fake.gw(Gw::Dispatch("INTERACTION_CREATE", command.clone()));
}

/// The private answer to the command with `token`.
fn answer(fake: &FakeDiscord, token: &str) -> String {
    let message = fake.wait(WAIT, |f| {
        f.original(token).filter(|m| m["content"].is_string())
    });
    assert_eq!(message["flags"], 64, "{token}: {message}");
    message["content"].as_str().unwrap().to_string()
}

/// How often a command was carried out: only one that was taken edits its deferred answer.
fn carried_out(fake: &FakeDiscord, token: &str) -> usize {
    fake.calls("PATCH", &format!("/{token}/messages/@original"))
        .len()
}

/// Waits until the hub has answered a harmless command sent after everything before it.
fn barrier(fake: &FakeDiscord, id: u64) {
    let token = format!("barrier-{id}");
    let status = json!([{"name": "setting", "type": 3, "value": "status"}]);
    send(fake, &slash(id, &token, "superkit", CH, &status));
    assert!(answer(fake, &token).contains("Superkit"));
}

/// Delivers a command Discord has already taken once more, and waits for its second refusal.
fn replay(fake: &FakeDiscord, command: &Value, barrier_id: u64) {
    send(fake, command);
    let callback = format!("/{}/callback", command["token"].as_str().unwrap());
    fake.wait(WAIT, |f| {
        (f.calls("POST", &callback).len() == 2).then_some(())
    });
    barrier(fake, barrier_id);
}

fn work_sessions(hub: &TestHub) -> Vec<Value> {
    hub.json(&["status", "work", "--all", "--json"])
        .as_array()
        .unwrap()
        .clone()
}

fn work_keys(hub: &TestHub) -> Vec<String> {
    work_sessions(hub)
        .iter()
        .map(|w| w["key"].as_str().unwrap().to_string())
        .collect()
}

fn threads_started(fake: &FakeDiscord) -> Vec<support::discord::Seen> {
    fake.calls("POST", "/channels/")
        .into_iter()
        .filter(|call| call.path.ends_with("/threads"))
        .collect()
}

/// No model saw the task and no room shows it; only the private answers may repeat it.
fn assert_task_stayed_private(hub: &TestHub, fake: &FakeDiscord) {
    assert_eq!(prompts_with(hub, &[MARK]), 0);
    let shown: Vec<_> = fake
        .calls("POST", "/channels/")
        .into_iter()
        .chain(fake.calls("PATCH", "/channels/"))
        .filter(|call| call.body.to_string().contains(MARK))
        .collect();
    assert!(shown.is_empty(), "{shown:?}");
}

#[path = "workflow_input.rs"]
mod input;

#[test]
fn discord_workflow_without_superkit_is_refused_before_any_work_starts() {
    let fake = FakeDiscord::start();
    let (mut hub, cwd) = workflow_hub(&fake, false);
    let thread = lane_in_thread(&hub, &fake, id_now(1), &cwd);
    desk_idle(&hub);
    let started = threads_started(&fake).len();

    let mut last = Value::Null;
    for (n, name) in (10..).zip(NAMES) {
        for (offset, room) in [(0, CH), (10, thread.as_str())] {
            let token = format!("{name}-{offset}");
            last = slash(id_now(n + offset), &token, name, room, &task(MARK));
            send(&fake, &last);
            let said = answer(&fake, &token);
            assert!(said.contains("Superkit"), "{token}: {said}");
        }
    }
    let token = last["token"].as_str().unwrap();
    assert_eq!(carried_out(&fake, token), 1);
    replay(&fake, &last, id_now(40));
    assert_eq!(carried_out(&fake, token), 1, "a replay is not carried out");

    // Discord did not take this one, so it must not be carried out.
    fake.script_callbacks(&[400]);
    let refused = slash(id_now(41), "unacknowledged", "super", CH, &task(MARK));
    send(&fake, &refused);
    fake.wait(WAIT, |f| f.calls("POST", "/unacknowledged/callback").pop());
    barrier(&fake, id_now(42));
    assert_eq!(carried_out(&fake, "unacknowledged"), 0);

    assert_eq!(work_keys(&hub), ["w-1"]);
    assert_eq!(threads_started(&fake).len(), started);
    assert_task_stayed_private(&hub, &fake);
    assert!(hub.stop().success());
}

#[test]
fn discord_workflow_in_a_thread_goes_only_to_its_open_work_session() {
    let fake = FakeDiscord::start();
    let (mut hub, cwd) = workflow_hub(&fake, true);
    let thread = lane_in_thread(&hub, &fake, id_now(1), &cwd);
    desk_idle(&hub);
    let started = threads_started(&fake).len();

    let empty = id_now(2).to_string();
    fake.put(FakeDiscord::message(
        CH,
        empty.parse().unwrap(),
        OWNER,
        "just a chat",
    ));
    fake.start_thread(CH, &empty, OWNER);
    let nobody = slash(id_now(3), "nobody", "super-plan", &empty, &task(MARK));
    send(&fake, &nobody);
    let said = answer(&fake, "nobody");
    assert!(said.contains("work session"), "{said}");

    // The thread's own session is asked, and it offers no workflow: the task is not sent as
    // ordinary work instead.
    let owned = slash(id_now(4), "owned", "super-plan", &thread, &task(MARK));
    send(&fake, &owned);
    let refusal = answer(&fake, "owned");
    assert!(refusal.contains("super-plan"), "{refusal}");
    assert_ne!(refusal, said);
    replay(&fake, &owned, id_now(5));
    assert_eq!(carried_out(&fake, "owned"), 1);
    assert_eq!(answer(&fake, "owned"), refusal);

    let sessions = work_sessions(&hub);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["state"], "running", "{sessions:?}");
    assert_eq!(threads_started(&fake).len(), started);
    assert_task_stayed_private(&hub, &fake);
    assert!(hub.stop().success());
}

fn session_thread(session: &Value) -> &str {
    session["thread"]
        .as_str()
        .unwrap()
        .strip_prefix("discord:")
        .unwrap()
}

#[test]
fn discord_workflow_in_a_channel_opens_one_thread_and_one_work_session() {
    let fake = FakeDiscord::start();
    let (mut hub, _) = workflow_hub(&fake, true);
    let id = id_now(1);
    let command = slash(id, "channel", "super-plan", CH, &task(MARK));
    send(&fake, &command);
    answer(&fake, "channel");
    let key = format!("super-plan-{id}");
    assert_eq!(work_keys(&hub), [key.as_str()]);

    replay(&fake, &command, id_now(2));
    assert_eq!(carried_out(&fake, "channel"), 1);
    let started = threads_started(&fake);
    assert_eq!(started.len(), 1, "{started:?}");
    assert!(
        started[0]
            .path
            .ends_with(&format!("/channels/{CH}/threads")),
        "{started:?}"
    );
    assert_eq!(started[0].body["type"], 11, "a public thread");

    let sessions = work_sessions(&hub);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["key"], key.as_str());
    let room = session_thread(&sessions[0]);
    assert_eq!(fake.channel_now(room).unwrap()["parent_id"], CH);
    // The failed start retains the bound session and thread, not a delivery in doubt.
    assert_eq!(sessions[0]["state"], "held");
    assert_eq!(sessions[0]["live"], false);
    assert!(sessions[0]["delivery_doubt"].is_null(), "{sessions:?}");
    assert!(sessions[0]["session_id"].is_string(), "{sessions:?}");
    let file = sessions[0]["session_file"].as_str().unwrap();
    let transcript = std::fs::read_to_string(file).unwrap_or_default();
    assert!(!transcript.contains(MARK), "{transcript}");
    assert!(hub.stop().success());
}

/// Aligning the table for Discord splits this short turn into multiple posts.
fn multipart_reply(first: &str, last: &str) -> String {
    let rows = (0..57)
        .map(|i| format!("| step | {i} |"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{first}\n| Project stage description for this work item | n |\n|---|---|\n{rows}\n{last}"
    )
}

#[test]
fn a_workflow_in_a_bot_channel_keeps_its_original_audience() {
    let fake = FakeDiscord::start();
    let bothub = support::bothub::FakeBothub::start();
    let (mut hub, _) = workflow_setup(&fake, true);
    let config = std::fs::read_to_string(hub.config_path())
        .unwrap()
        .replace("[lead]", "[cataly]");
    hub.write_config(&format!("{config}{}", bothub.config(&hub)));
    let hidden = json!([{"id":GUILD,"type":0,"allow":"0","deny":"1024"}]);
    fake.overwrites(CH, hidden.clone());
    hub.start();
    ready(&hub);
    // Discord creates the rooms before intake watches CH and both bot channels.
    hub.until(WAIT, || {
        (status(&hub)["health"]["watched_channels"] == 3).then_some(())
    });
    let modu = bots::rooms(&fake).unwrap().1.remove("modu").unwrap();
    let check_command = |id, token: &str, channel: &str, expected: &str| {
        send(&fake, &slash(id, token, "super-plan", channel, &task(MARK)));
        let result = answer(&fake, token);
        assert!(result.contains(expected), "{token}: {result}");
    };
    let refused = "does not advertise super-plan";
    let id = id_now(1);
    check_command(id, "start", &modu, refused);
    let key = format!("super-plan-{id}");
    let sessions = work_sessions(&hub);
    let room = session_thread(&sessions[0]);
    assert_eq!(fake.channel_now(room).unwrap()["parent_id"], modu);
    fake.gw(Gw::Dispatch(
        "THREAD_CREATE",
        json!({"id":room,"parent_id":modu}),
    ));
    hub.call(
        "lane",
        json!({"op":"reopen","key":key,"note":"Ordinary work in this thread"}),
    )
    .unwrap();
    desk_idle(&hub);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let reply = |hub: &TestHub, label: &str, text: &str| -> i64 {
        let before = db
            .query_row("SELECT MAX(id) FROM events", [], |row| row.get(0))
            .unwrap();
        hub.fixture("omp", "lane-answer.json", Some(&json!(text).to_string()));
        hub.call(
            "lane",
            json!({"op":"send","key":key,"text":format!("LOCAL_DIRECT_{label}")}),
        )
        .unwrap();
        before
    };
    let not_posted = |hub: &TestHub, after: i64, marker: &str| {
        hub.until(WAIT, || db.query_row(
            "SELECT 1 FROM events WHERE id > ?2 AND kind = 'work.alert' AND fields ->> '$.what' = 'last words not posted' AND fields ->> '$.lane' = ?1",
            rusqlite::params![key, after], |_| Ok(())
        ).optional().unwrap());
        assert!(
            !fake
                .calls("POST", "/channels/")
                .iter()
                .any(|call| call.body.to_string().contains(marker)),
            "{marker}"
        );
    };

    check_command(id_now(2), "normal", room, refused);
    reply(&hub, "normal", "NORMAL_REPLY");
    fake.wait(WAIT, |f| posts_with(f, room, "NORMAL_REPLY").pop());
    desk_idle(&hub);

    // The first part is already visible, but Discord hasn't acknowledged it yet.
    let visible = fake.bot_messages(room).len();
    let ack = fake.hold_create(room);
    let before = reply(
        &hub,
        "parts",
        &multipart_reply("FIRST_OK", "FORBIDDEN_TAIL"),
    );
    fake.wait(WAIT, |f| posts_with(f, room, "FIRST_OK").pop());
    fake.overwrites(&modu, json!([]));
    drop(ack);
    not_posted(&hub, before, "FORBIDDEN_TAIL");
    assert_eq!(fake.bot_messages(room).len(), visible + 1);
    desk_idle(&hub);

    check_command(id_now(3), "wider", room, "audience");
    let before = reply(&hub, "wider", "WIDER_REPLY");
    not_posted(&hub, before, "WIDER_REPLY");
    desk_idle(&hub);

    fake.overwrites(&modu, hidden);
    check_command(id_now(4), "restored", room, refused);
    reply(&hub, "restored", &multipart_reply("RESTORED", "TAIL_OK"));
    fake.wait(WAIT, |f| posts_with(f, room, "TAIL_OK").pop());
    desk_idle(&hub);
    assert!(hub.stop().success());

    // Keep Discord sending configured but resume without Bot Hub or Discord intake.
    let intake = format!("owner = \"{OWNER}\"\nchannels = [\"{CH}\"]\n");
    hub.write_config(&config.replace(&intake, ""));
    fake.overwrites(&modu, json!([]));
    hub.start();
    desk_idle(&hub);
    let before = reply(&hub, "resumed", "RESUMED_REPLY");
    not_posted(&hub, before, "RESUMED_REPLY");
    assert!(hub.stop().success());
}

#[test]
fn discord_workflow_refusals_release_the_only_work_slot() {
    let fake = FakeDiscord::start();
    let (mut hub, _) = workflow_hub(&fake, true);
    // The lead occupies one of two slots. Both distinct requests must reach a new session.
    for (n, token) in [(1, "first"), (2, "second")] {
        let command = slash(id_now(n), token, "super-plan", CH, &task(MARK));
        send(&fake, &command);
        let refusal = answer(&fake, token);
        assert!(
            refusal.contains("does not advertise super-plan"),
            "{refusal}"
        );
        assert!(refusal.contains("no kickoff was sent"), "{refusal}");
    }
    let sessions = work_sessions(&hub);
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    for session in sessions {
        assert_eq!(session["live"], false, "{session}");
        assert_eq!(session["recovering"], false, "{session}");
    }
    assert_task_stayed_private(&hub, &fake);
    assert!(hub.stop().success());
}
