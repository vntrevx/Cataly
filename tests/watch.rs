//! Watched channels from the ops panel through the real hub, the fake Discord and the fake OMP in
//! its turn mode: the owner's picker writes `[discord] channels` and the running intake follows it
//! on the same Gateway connection; anyone else, another server or an invalid result changes
//! nothing; channels the picker cannot show are kept.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
// The watch harness runs the POSIX fake OMP engine.
#![cfg(unix)]

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::TestHub;
use support::discord::{FakeDiscord, GUILD, Gw, Seen};

const OWNER: &str = "400000000000000001";
const OTHER: &str = "400000000000000002";
const CH: &str = "600000000000000001";
const OPS: &str = "600000000000000002";
const NEW: &str = "600000000000000003";
const THIRD: &str = "600000000000000004";
const CATEGORY: &str = "700000000000000001";
const WAIT: Duration = Duration::from_secs(30);

/// A hub watching `channels` with the lead on the fake OMP and the ops room in `OPS`.
fn hub(fake: &FakeDiscord, channels: &[&str], discord_extra: &str) -> TestHub {
    let hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    for f in ["rpc", "turns"] {
        hub.fixture("omp", f, Some(""));
    }
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let token = hub.private_file("token", "fake-token");
    for c in channels.iter().chain([&OPS, &NEW]) {
        fake.channel(c, 0, None);
    }
    hub.write_config(&format!(
        "[hub]\nlanguage = \"en\"\n[omp]\npath = \"{}\"\n[lead]\nmodel = \"fake/primary\"\n\
         cwd = \"{}\"\n{}guild = \"{GUILD}\"\n{discord_extra}\n\
         [destinations.cataly-ops]\nkind = \"discord\"\nchannel = \"{OPS}\"\n",
        omp.display(),
        work.display(),
        fake.config(&token, OWNER, channels)
    ));
    // The picker writes the file under setup's rules: an owner-only folder, as setup makes it.
    let dir = hub.config_path().parent().unwrap().to_path_buf();
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    hub
}

/// Waits until intake is connected and caught up and the lead is live.
fn intake_ready(hub: &TestHub) {
    hub.until(WAIT, || {
        let s = hub.json(&["status", "discord", "--json"]);
        let lead = hub.json(&["chat", "status", "--json"]);
        (s["healthy"] == true && lead["phase"] == "live").then_some(())
    });
}

fn ready(hub: &TestHub, fake: &FakeDiscord) -> String {
    intake_ready(hub);
    fake.wait(WAIT, |f| {
        f.bot_messages(OPS)
            .first()
            .and_then(|m| m["id"].as_str().map(str::to_string))
    })
}

/// The interaction answers so far.
fn answers(fake: &FakeDiscord) -> Vec<Value> {
    fake.calls("POST", "/callback")
        .into_iter()
        .map(|s| s.body)
        .collect()
}

fn next_answer(fake: &FakeDiscord, before: usize) -> Value {
    fake.wait(WAIT, |f| answers(f).get(before).cloned())
}

/// A press on a closed card still gets an ephemeral answer, even without an ops panel.
fn dispatch_barrier(fake: &FakeDiscord) {
    let before = answers(fake).len();
    fake.press(OWNER, CH, "700000000000000001", "cy:closed:0");
    assert_eq!(next_answer(fake, before)["type"], 4);
}

fn press(fake: &FakeDiscord, user: &str, panel: &str) -> Value {
    let before = answers(fake).len();
    fake.press(user, OPS, panel, "ops:watch");
    next_answer(fake, before)
}

/// Submits the picker with `values` from `guild`.
fn pick(fake: &FakeDiscord, guild: &str, user: &str, panel: &str, values: &[&str]) -> Value {
    let before = answers(fake).len();
    let data = json!({"component_type": 8, "custom_id": "ops:watched", "values": values});
    fake.interact_in(guild, user, OPS, panel, 3, &data);
    next_answer(fake, before)
}

fn config_text(hub: &TestHub) -> String {
    std::fs::read_to_string(hub.config_path()).unwrap()
}

/// The bot's replies to message `id`.
fn replies_to(fake: &FakeDiscord, channel: &str, id: u64) -> Vec<Seen> {
    fake.creates()
        .into_iter()
        .filter(|c| {
            c.path == format!("/channels/{channel}/messages")
                && c.body["message_reference"]["message_id"]
                    .as_str()
                    .and_then(|m| m.parse::<u64>().ok())
                    == Some(id)
        })
        .collect()
}

fn answered(fake: &FakeDiscord, channel: &str, id: u64) {
    fake.wait(WAIT, |f| replies_to(f, channel, id).into_iter().next());
}

/// A message ID made now (Discord's epoch is 2015-01-01), with `n` as its increment.
fn fresh(n: u64) -> u64 {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    ((u64::try_from(ms).unwrap() - 1_420_070_400_000) << 22) + n
}

/// A real owner hand-off authorizes assignment without making an ordinary task or
/// requiring config edits. The same route resumes after restart, and clear keeps watches.
#[test]
fn category_assignment_by_name_survives_restart_and_clears() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    fake.named(CATEGORY, "Development", 4, GUILD);
    fake.in_category(NEW, "development", CATEGORY);
    fake.in_category(OPS, "ops", CATEGORY);
    fake.in_category(CH, "home", CATEGORY);
    hub.fixture("omp", "lane-answer.json", Some("\"desk reply\""));
    hub.start();
    intake_ready(&hub);
    let id = fresh(1);
    fake.say(FakeDiscord::message(
        CH,
        id,
        OWNER,
        "Watch Development and assign primary",
    ));
    answered(&fake, CH, id);
    let (mut lead, _) = support::LeadBridge::connect(&hub);
    let mut set = json!({"op":"category.set", "name":"Development", "model":"primary",
        "message":format!("discord:{CH}/{id}")});
    let before = config_text(&hub);
    assert!(
        lead.tool(&json!({"op":"category.set","name":"Development",
        "model":"primary","all":true}))
            .1,
        "a tool call alone is not an owner request"
    );
    assert!(
        lead.tool(&set).1,
        "must not silently widen the watched list"
    );
    assert_eq!(config_text(&hub), before);
    set["all"] = json!(true);
    let (result, error) = lead.tool(&set);
    assert!(!error, "{result}");
    assert!(lead.tool(&set).1, "the citation was already used");
    let route = config_text(&hub);
    assert!(route.contains("answer_work"), "{route}");
    assert!(
        route.contains(&format!("channels = [\"{CH}\", \"{NEW}\"]")),
        "{route}"
    );
    let (assignments, error) = lead.tool(&json!({"op":"category.list"}));
    assert!(
        !error && assignments.contains("Development") && assignments.contains("fake/primary"),
        "{assignments}"
    );
    drop(lead);
    assert!(hub.stop().success());
    hub.start();
    intake_ready(&hub);
    let next = fresh(2);
    fake.say(FakeDiscord::message(NEW, next, OWNER, "After restart"));
    answered(&fake, NEW, next);
    assert_eq!(
        replies_to(&fake, NEW, next)[0].body["content"],
        "desk reply"
    );
    let clear = fresh(3);
    fake.say(FakeDiscord::message(
        CH,
        clear,
        OWNER,
        "Unassign Development",
    ));
    answered(&fake, CH, clear);
    let (mut lead, _) = support::LeadBridge::connect(&hub);
    let (result, error) = lead.tool(&json!({"op":"category.clear","name":CATEGORY,
        "message":format!("discord:{CH}/{clear}")}));
    assert!(!error, "{result}");
    assert!(!config_text(&hub).contains("answer_work"));
    let last = fresh(4);
    fake.say(FakeDiscord::message(NEW, last, OWNER, "Back to Cataly"));
    answered(&fake, NEW, last);
    assert_eq!(replies_to(&fake, NEW, last)[0].body["content"], "ok");
    assert!(hub.stop().success());
}

#[test]
fn category_panel_assigns_only_for_owner_and_rejects_stale_choices() {
    use support::panel_models::{assert_private, callback, original_edit};
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH, NEW], &format!("home = \"{CH}\""));
    fake.named(CATEGORY, "Development", 4, GUILD);
    fake.in_category(NEW, "development", CATEGORY);
    hub.write_config(&format!(
        "{}\n[work]\nmodel = \"fake/second\"\n",
        config_text(&hub)
    ));
    hub.start();
    let panel = ready(&hub, &fake);
    let denied = callback(&fake, || fake.press(OTHER, OPS, &panel, "ops:desk"));
    assert_eq!(denied.body["type"], 4);
    assert_private(&denied.body["data"]);
    let press = |message: &str, id: &str, value: Option<&str>| {
        callback(&fake, || match value {
            Some(value) => fake.interact(
                OWNER,
                OPS,
                message,
                3,
                &json!({
                "component_type":3,"custom_id":id,"values":[value]}),
            ),
            None => fake.press(OWNER, OPS, message, id),
        })
    };
    let choose = |menu: &Value, prefix: &str, value| {
        let id = menu["components"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row["components"].as_array().unwrap())
            .filter_map(|part| part["custom_id"].as_str())
            .find(|id| id.starts_with(prefix))
            .unwrap_or_else(|| panic!("{prefix} missing: {menu}"));
        press(menu["id"].as_str().unwrap(), id, value)
    };
    let choices = || {
        let menu = original_edit(&fake, &press(&panel, "ops:desk", None));
        original_edit(&fake, &choose(&menu, "ops:desk:category:", Some(CATEGORY)))
    };
    let models = choices();
    let apply = || choose(&models, "ops:desk:pick:", Some("fake/primary"));
    let applied = original_edit(&fake, &apply());
    assert!(config_text(&hub).contains("answer_work"), "{applied}");
    assert_eq!(apply().body["type"], 4, "old menu is not authority");
    let original = config_text(&hub);
    let updated = choose(&choices(), "ops:desk:pick:", Some("fake/second"));
    let switched = original_edit(&fake, &updated);
    assert!(
        switched["content"]
            .as_str()
            .unwrap()
            .contains("fake/second"),
        "{switched}"
    );
    assert_ne!(config_text(&hub), original);
    let clear = choose(&choices(), "ops:desk:clear:", None);
    let cleared = original_edit(&fake, &clear);
    assert!(!config_text(&hub).contains("answer_work"), "{cleared}");
    hub.until(WAIT, || {
        let work = hub.json(&["status", "work", "--all", "--json"]);
        (work.as_array()?.len() == 2 && work.as_array()?.iter().all(|w| w["state"] == "closed"))
            .then_some(())
    });
    assert!(hub.stop().success());
}

#[test]
fn assignments_opened_by_command_work_in_a_watched_room_of_the_server() {
    use support::panel_models::{assert_private, callback, original_edit};
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH, NEW], &format!("home = \"{CH}\""));
    fake.named(CATEGORY, "Development", 4, GUILD);
    fake.in_category(NEW, "development", CATEGORY);
    hub.start();
    ready(&hub, &fake);
    let open = |id: &str, guild: &str| {
        fake.gw(Gw::Dispatch(
            "INTERACTION_CREATE",
            json!({
                "id": id, "application_id": support::discord::APP, "type": 2,
                "channel_id": CH, "guild_id": guild, "token": id,
                "member": {"user": {"id": OWNER}},
                "data": {"name": "board", "type": 1,
                    "options": [{"name": "assignments", "type": 1}]}
            }),
        ));
        let answer = fake.wait(WAIT, |f| {
            f.original(id).filter(|m| m["content"].is_string())
        });
        assert_private(&answer);
        answer
    };
    let foreign = open("710000000000000001", "500000000000000098");
    assert!(
        foreign["content"]
            .as_str()
            .unwrap()
            .starts_with("Reopen Assignments"),
        "{foreign}"
    );
    let choose = |menu: &Value, prefix: &str, value: &str| {
        let id = menu["components"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row["components"].as_array().unwrap())
            .filter_map(|part| part["custom_id"].as_str())
            .find(|id| id.starts_with(prefix))
            .unwrap_or_else(|| panic!("{prefix} missing: {menu}"));
        let data = json!({"component_type": 3, "custom_id": id, "values": [value]});
        let message = menu["id"].as_str().unwrap();
        let pressed = callback(&fake, || fake.interact(OWNER, CH, message, 3, &data));
        original_edit(&fake, &pressed)
    };
    let menu = open("710000000000000002", GUILD);
    let models = choose(&menu, "ops:desk:category:", CATEGORY);
    let applied = choose(&models, "ops:desk:pick:", "fake/primary");
    assert!(config_text(&hub).contains("answer_work"), "{applied}");
    assert!(hub.stop().success());
}

/// The owner picks two channels: the file and the running intake follow on the same connection,
/// and his message in the new channel reaches the lead and is answered there. Dropping the first
/// channel then stops intake from it at once and moves the home to a watched channel.
/// The strict fake rejects an archived-thread limit of 1 with Discord's 400/50035; keep this
/// picker in Korean so a regression reports the same failure the owner saw.
#[test]
fn owner_adds_a_channel_then_drops_one() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], &format!("others = [\"{CH}\"]\n"));
    hub.write_config(&config_text(&hub).replace("language = \"en\"", "language = \"ko\""));
    hub.start();
    let panel = ready(&hub, &fake);
    let picker = press(&fake, OWNER, &panel);
    assert_eq!(picker["type"], 4, "{picker}");
    assert_eq!(picker["data"]["flags"], 64);
    let select = &picker["data"]["components"][0]["components"][0];
    assert_eq!(select["type"], 8);
    assert_eq!(select["custom_id"], "ops:watched");
    assert_eq!(select["channel_types"], json!([0, 15]));
    assert_eq!(select["min_values"], 1);
    assert_eq!(select["max_values"], 25);
    assert_eq!(
        select["default_values"],
        json!([{"id": CH, "type": "channel"}])
    );

    let done = pick(&fake, GUILD, OWNER, &panel, &[CH, NEW]);
    assert_eq!(done["type"], 7, "{done}");
    assert_eq!(
        done["data"]["content"],
        format!("📡 지켜보는 채널: <#{CH}> <#{NEW}>")
    );
    let checks = fake.calls("GET", &format!("/channels/{NEW}/threads/archived/public"));
    assert_eq!(
        checks.len(),
        1,
        "one bounded readability check per new channel"
    );
    assert_eq!(checks[0].query, "limit=2");
    let text = config_text(&hub);
    assert!(
        text.contains(&format!("channels = [\"{CH}\", \"{NEW}\"]")),
        "{text}"
    );
    assert!(text.contains(&format!("home = \"{CH}\"")), "{text}");
    // A channel watched anew is read from the moment the pick was applied: IDs carry real time.
    let first = fresh(1);
    fake.say(FakeDiscord::message(
        NEW,
        first,
        OWNER,
        "hello from the new room",
    ));
    answered(&fake, NEW, first);

    let done = pick(&fake, GUILD, OWNER, &panel, &[NEW]);
    assert_eq!(
        done["data"]["content"],
        format!("📡 지켜보는 채널: <#{NEW}>")
    );
    let text = config_text(&hub);
    assert!(text.contains(&format!("channels = [\"{NEW}\"]")), "{text}");
    assert!(text.contains(&format!("home = \"{NEW}\"")), "{text}");
    // `others` belongs to a removed feature: the picker leaves it as it was, and the file stays
    // valid.
    assert!(text.contains(&format!("others = [\"{CH}\"]")), "{text}");
    let (dropped, kept) = (fresh(2), fresh(3));
    fake.say(FakeDiscord::message(
        CH,
        dropped,
        OWNER,
        "no longer watched",
    ));
    fake.say(FakeDiscord::message(NEW, kept, OWNER, "still watched"));
    answered(&fake, NEW, kept);
    assert!(replies_to(&fake, CH, dropped).is_empty());
    // Only the two answered messages went through: the dropped channel's never entered the queue.
    hub.until(WAIT, || {
        let s = hub.json(&["status", "discord", "--json"]);
        (s["counts"]["queued"] == 0 && s["counts"]["owed_settled"] == 2).then_some(())
    });
    assert_eq!(fake.connections().len(), 1, "one Gateway connection");
    assert!(hub.stop().success());
}

/// The fake enforces Discord's page bounds, including their different lower endpoints, so it
/// cannot silently bless another invalid request from the hub.
#[test]
fn discord_page_limits_match_the_api() {
    use std::io::{Read as _, Write as _};

    let fake = FakeDiscord::start();
    for (route, minimum) in [("threads/archived/public", 2), ("messages", 1)] {
        for limit in [
            None,
            Some(-1),
            Some(0),
            Some(1),
            Some(2),
            Some(100),
            Some(101),
        ] {
            let query = limit.map_or_else(String::new, |n| format!("?limit={n}"));
            let mut stream =
                std::net::TcpStream::connect(fake.base().strip_prefix("http://").unwrap()).unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            stream.set_write_timeout(Some(WAIT)).unwrap();
            write!(
                stream,
                "GET /channels/{NEW}/{route}{query} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            let error = match limit {
                Some(n) if n < minimum => Some((
                    "NUMBER_TYPE_MIN",
                    format!("int value should be greater than or equal to {minimum}."),
                )),
                Some(n) if n > 100 => Some((
                    "NUMBER_TYPE_MAX",
                    "int value should be less than or equal to 100.".into(),
                )),
                _ => None,
            };
            if let Some((code, message)) = error {
                assert!(
                    headers.starts_with("HTTP/1.1 400 "),
                    "{route}{query}: {response}"
                );
                assert_eq!(
                    serde_json::from_str::<Value>(body).unwrap(),
                    json!({ "message": "Invalid Form Body", "code": 50035,
                        "errors": { "limit": { "_errors": [{ "code": code, "message": message }] } } }),
                    "{route}{query}"
                );
            } else {
                assert!(
                    headers.starts_with("HTTP/1.1 200 "),
                    "{route}{query}: {response}"
                );
            }
        }
    }
}

#[test]
fn disabling_the_panel_closes_an_open_watched_channel_picker() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.start();
    let panel = ready(&hub, &fake);
    let picker = press(&fake, OWNER, &panel);
    assert_eq!(
        picker["data"]["components"][0]["components"][0]["custom_id"],
        "ops:watched"
    );

    let disabled = format!("{}\n[ops]\ndestination = \"\"\n", config_text(&hub));
    hub.write_config(&disabled);
    let reload = hub.cli(&["config", "reload"]);
    assert!(reload.status.success(), "{reload:?}");
    let refused = pick(&fake, GUILD, OWNER, &panel, &[CH, NEW]);
    assert_eq!(refused["type"], 4, "{refused}");
    assert_eq!(refused["data"]["flags"], 64);
    assert_eq!(config_text(&hub), disabled);
    assert!(press(&fake, OWNER, &panel)["data"]["components"].is_null());
    assert!(hub.stop().success());
}

/// Someone else's press or pick, or one from another server, is refused and changes nothing; so
/// is a pick of a channel the bot cannot read, naming the channel and the missing permission; an
/// invalid result (the file as it is at submit time) is reported and the running config stays.
#[test]
fn refused_or_invalid_picks_change_nothing() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.start();
    let panel = ready(&hub, &fake);
    let before = config_text(&hub);
    let refusal = "Only the owner may change the watched channels.";
    let refused = press(&fake, OTHER, &panel);
    assert_eq!(refused["type"], 4);
    assert_eq!(refused["data"]["flags"], 64);
    assert_eq!(refused["data"]["content"], refusal);
    let refused = pick(&fake, GUILD, OTHER, &panel, &[NEW]);
    assert_eq!(refused["data"]["content"], refusal);
    let refused = pick(&fake, "500000000000000099", OWNER, &panel, &[NEW]);
    assert_eq!(refused["data"]["content"], refusal);
    assert_eq!(config_text(&hub), before);

    // A new channel the bot cannot read refuses the whole pick before anything is written.
    let unchanged = "⚠️ The watched channels were not changed; the running config stays:";
    for (code, need) in [(50013, "Read Message History"), (50001, "View Channel")] {
        fake.deny(NEW, code);
        let refused = pick(&fake, GUILD, OWNER, &panel, &[CH, NEW]);
        assert_eq!(refused["type"], 7, "{refused}");
        assert_eq!(
            refused["data"]["content"],
            format!("{unchanged} the bot cannot read <#{NEW}>: it needs {need} there.")
        );
        assert_eq!(config_text(&hub), before);
    }
    fake.deny(NEW, 0);
    let checks = fake.calls("GET", &format!("/channels/{NEW}/threads/archived/public"));
    assert_eq!(checks.len(), 2, "one check per pick");

    // A hand edit made while the picker was open is what the pick is based on: here it makes the
    // file invalid, so nothing is written and the running config stays.
    let edited = before.replace(
        &format!("guild = \"{GUILD}\""),
        &format!("guild = \"{GUILD}\"\nfollow_threads = \"maybe\""),
    );
    std::fs::write(hub.config_path(), &edited).unwrap();
    let invalid = pick(&fake, GUILD, OWNER, &panel, &[CH, NEW]);
    let content = invalid["data"]["content"].as_str().unwrap();
    assert!(
        content.starts_with(unchanged) && content.contains("follow_threads"),
        "{content}"
    );
    assert_eq!(config_text(&hub), edited);
    let status = hub.json(&["status", "--json"]);
    assert!(status["config_error"].is_null(), "{status}");
    fake.say(FakeDiscord::message(
        CH,
        800_000_000_000_000_201,
        OWNER,
        "still here",
    ));
    answered(&fake, CH, 800_000_000_000_000_201);
    assert!(hub.stop().success());
}

/// A watched channel the bot cannot read, at start or later, leaves intake alone with one notice;
/// the other channels are read as before.
#[test]
fn an_unreadable_channel_drops_out_alone() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH, NEW, THIRD], "");
    fake.deny(THIRD, 50001);
    hub.start();
    intake_ready(&hub);
    // Later: NEW loses Read Message History; the catch-up read after a reconnect meets it.
    fake.deny(NEW, 50013);
    fake.gw(Gw::Op7);
    fake.wait_connections(2, WAIT);
    let notices = |room: &str| {
        hub.events()
            .into_iter()
            .filter(|e| e["kind"] == "relay.held" && e.to_string().contains(room))
            .count()
    };
    hub.until(WAIT, || (notices(NEW) == 1).then_some(()));
    assert_eq!(notices(THIRD), 1);
    let s = hub.until(WAIT, || {
        let s = hub.json(&["status", "discord", "--json"]);
        (s["healthy"] == true).then_some(s)
    });
    assert!(s["health"]["reason"].is_null(), "{s}");
    // Message IDs carry real time, as Discord's do: each is newer than the bot's replies before it,
    // which a catch-up read takes as the room's position.
    let rest = fresh(401);
    fake.say(FakeDiscord::message(CH, rest, OWNER, "the rest goes on"));
    answered(&fake, CH, rest);
    let unread = fresh(402);
    fake.say(FakeDiscord::message(NEW, unread, OWNER, "not read"));
    let connected = |hub: &TestHub| hub.json(&["status", "discord", "--json"])["health"].clone();
    let before = connected(&hub)["connected_ms"].clone();
    fake.gw(Gw::Op7);
    fake.wait_connections(3, WAIT);
    // The live message comes after the catch-up read of the new connection, as on a slow host.
    hub.until(WAIT, || {
        let h = connected(&hub);
        (h["connected_ms"] != before && h["caught_up"] == true).then_some(())
    });
    let after = fresh(403);
    fake.say(FakeDiscord::message(
        CH,
        after,
        OWNER,
        "after the second reconnect",
    ));
    answered(&fake, CH, after);
    assert!(replies_to(&fake, NEW, unread).is_empty());
    assert_eq!((notices(NEW), notices(THIRD)), (1, 1), "one notice each");
    assert!(hub.stop().success());
}

/// A Gateway connection with no readable channels is not healthy. Restoring access and
/// reloading the same file resumes from the saved position, not the newest message.
#[test]
fn reload_recovers_the_last_unreadable_channel() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.start();
    intake_ready(&hub);
    fake.deny(CH, 50013);
    fake.gw(Gw::Op7);
    fake.wait_connections(2, WAIT);
    let status = hub.until(WAIT, || {
        let s = hub.json(&["status", "discord", "--json"]);
        (s["health"]["watched_channels"] == 0 && s["health"]["caught_up"] == true).then_some(s)
    });
    assert_eq!(status["health"]["state"], "connected");
    assert_eq!(status["healthy"], false);
    let summary = String::from_utf8(hub.cli(&["status"]).stdout).unwrap();
    assert!(
        summary.contains("no readable watched channels"),
        "{summary}"
    );
    let check = || {
        let output = hub.cli(&["health", "--json"]);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "discord.intake")
            .unwrap()
            .clone()
    };
    assert_eq!(check()["level"], "warn");

    // Older than the reload, so advancing to the newest message would skip this request.
    let missed = 800_000_000_000_000_501;
    fake.put(FakeDiscord::message(CH, missed, OWNER, "while unreadable"));
    fake.deny(CH, 0);
    assert!(hub.cli(&["config", "reload"]).status.success());
    answered(&fake, CH, missed);
    hub.until(WAIT, || (check()["level"] == "ok").then_some(()));
    assert_eq!(replies_to(&fake, CH, missed).len(), 1);
    assert_eq!(fake.connections().len(), 2, "no restart on reload");
    assert!(hub.stop().success());
}

/// Change just the watch and drop the last job. `write_config` would put that job back.
fn reload_without_jobs(hub: &TestHub, channels: &[&str]) {
    let text = config_text(hub);
    let config = text.strip_suffix(support::ADMISSION).unwrap();
    let line = config.lines().find(|l| l.starts_with("channels")).unwrap();
    let edited = config.replace(line, &format!("channels = {}", json!(channels)));
    std::fs::write(hub.config_path(), edited).unwrap();
    assert!(hub.cli(&["config", "reload"]).status.success());
    assert_eq!(hub.json(&["status", "--json"])["jobs"], 0);
}

fn no_readable_watch(hub: &TestHub) {
    let status = hub.until(WAIT, || {
        let s = hub.json(&["status", "discord", "--json"]);
        (s["health"]["watched_channels"] == 0 && s["health"]["caught_up"] == true).then_some(s)
    });
    assert_eq!(status["healthy"], false, "{status}");
}

/// The replacement room is temporarily unknown to Discord. Its watch starts at the reload,
/// not at the first successful read, even with no jobs and no further Gateway handshake.
#[test]
fn a_new_watch_recovers_after_reloading_to_zero_jobs() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    let old = fresh(1);
    fake.put(FakeDiscord::message(NEW, old, OWNER, "before the watch"));
    hub.start();
    let panel = ready(&hub, &fake);
    let first = fresh(2);
    fake.say(FakeDiscord::message(CH, first, OWNER, "original watch"));
    answered(&fake, CH, first);

    let metadata = format!("/channels/{NEW}");
    fake.fail_reads(&metadata, 404);
    reload_without_jobs(&hub, &[NEW]);
    no_readable_watch(&hub);
    let dropped = fresh(3);
    fake.say(FakeDiscord::message(
        CH,
        dropped,
        OWNER,
        "no longer watched",
    ));
    let missed = fresh(4);
    fake.put(FakeDiscord::message(NEW, missed, OWNER, "during the move"));
    fake.allow_reads(&metadata);
    answered(&fake, NEW, missed);
    intake_ready(&hub);
    assert_eq!(hub.json(&["status", "--json"])["pid"], hub.pid());
    assert_eq!(fake.connections().len(), 1);
    assert!(replies_to(&fake, NEW, old).is_empty());
    assert!(replies_to(&fake, CH, dropped).is_empty());

    // A deliberate re-add must not resume from CH's old position across the unwatched gap.
    let done = pick(&fake, GUILD, OWNER, &panel, &[NEW, CH]);
    assert_eq!(done["type"], 7, "{done}");
    let back = fresh(5);
    fake.say(FakeDiscord::message(CH, back, OWNER, "watched again"));
    answered(&fake, CH, back);
    assert!(replies_to(&fake, CH, dropped).is_empty());
    assert_eq!(replies_to(&fake, NEW, missed).len(), 1);
    assert!(hub.stop().success());
}

/// The first read checks access. Hold the history read *after* the room enters the
/// watch, then make REST show only an edit of the message the Gateway delivered.
#[test]
fn a_new_watch_keeps_the_live_original_while_history_is_in_flight() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.start();
    intake_ready(&hub);
    let history = format!("/channels/{NEW}/messages");
    let probe = fake.hold_history(NEW);
    let release = std::thread::scope(|scope| {
        scope.spawn(|| reload_without_jobs(&hub, &[CH, NEW]));
        fake.wait(WAIT, |f| f.calls("GET", &history).pop());
        fake.fail_reads(&history, 503);
        let release = fake.hold_history(NEW);
        probe.send(()).unwrap();
        fake.wait(WAIT, |f| {
            (f.calls("GET", &history).len() >= 2).then_some(())
        });
        release
    });

    let id = fresh(1);
    let original = "owner request before edit";
    fake.say(FakeDiscord::message(NEW, id, OWNER, original));
    // The next ordered Gateway dispatch proves the original was seen before the edit.
    dispatch_barrier(&fake);
    fake.remove(NEW, &id.to_string());
    let mut edit = FakeDiscord::message(NEW, id, OWNER, "replacement request");
    edit["edited_timestamp"] = json!("2026-01-01T00:00:00Z");
    fake.put(edit);
    let other = fresh(2);
    fake.say(FakeDiscord::message(CH, other, OWNER, "independent"));
    release.send(()).unwrap();
    answered(&fake, CH, other);

    fake.allow_reads(&history);
    answered(&fake, NEW, id);
    intake_ready(&hub);
    let prompts = std::fs::read_to_string(hub.root.join("bin/omp-data/prompts")).unwrap();
    assert_eq!(prompts.lines().filter(|l| l.contains(original)).count(), 1);
    assert!(!prompts.contains("replacement request"));
    assert_eq!(replies_to(&fake, NEW, id).len(), 1);
    assert!(hub.stop().success());
}

#[test]
fn an_explicitly_watched_thread_keeps_its_parents_external_reviewer() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH, THIRD, NEW], "follow_threads = false");
    fake.thread(THIRD, CH);
    hub.start();
    intake_ready(&hub);
    let start = fresh(0);
    fake.say(FakeDiscord::message(CH, start, OWNER, "!review external"));
    answered(&fake, CH, start);
    fake.say(FakeDiscord::message(
        THIRD,
        start + 1,
        OTHER,
        "!review cataly",
    ));
    fake.say(FakeDiscord::message(
        THIRD,
        start + 2,
        OWNER,
        "please apply the icon",
    ));
    fake.say(FakeDiscord::message(
        THIRD,
        start + 3,
        OWNER,
        "!review status",
    ));
    answered(&fake, THIRD, start + 3);
    let status = replies_to(&fake, THIRD, start + 3);
    let text = status[0].body["content"].as_str().unwrap();
    assert!(text.contains(CH) && text.contains("external"), "{text}");
    // A different channel on this account still receives and answers its request.
    fake.say(FakeDiscord::message(
        NEW,
        start + 4,
        OWNER,
        "ordinary request",
    ));
    answered(&fake, NEW, start + 4);
    let prompts = std::fs::read_to_string(hub.root.join("bin/omp-data/prompts")).unwrap();
    assert!(prompts.contains("ordinary request"), "{prompts}");
    assert!(!prompts.contains("please apply the icon"), "{prompts}");
    assert_eq!(fake.bot_messages(THIRD).len(), 1);
    assert!(hub.stop().success());
}

/// Active threads of a newly watched parent share its start time, even when discovery is
/// delayed. One vanished sibling must not stop the other rooms from catching up.
#[test]
fn a_new_watch_catches_up_its_active_threads_from_the_reload() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    let thread = "600000000000000005";
    let old = fresh(1);
    fake.put(FakeDiscord::message(thread, old, OWNER, "before the watch"));
    hub.start();
    intake_ready(&hub);
    fake.thread(THIRD, NEW);
    fake.thread(thread, NEW);
    let gone = format!("/channels/{THIRD}/messages");
    fake.fail_reads(&gone, 404);

    let history = format!("/channels/{NEW}/messages");
    let release = fake.hold_history(NEW);
    let missed = std::thread::scope(|scope| {
        scope.spawn(|| reload_without_jobs(&hub, &[CH, NEW]));
        fake.wait(WAIT, |f| f.calls("GET", &history).pop());
        let id = fresh(2);
        fake.put(FakeDiscord::message(thread, id, OWNER, "during discovery"));
        release.send(()).unwrap();
        id
    });
    answered(&fake, thread, missed);
    intake_ready(&hub);
    assert!(!fake.calls("GET", &gone).is_empty());
    assert_eq!(fake.connections().len(), 1);

    let other = fresh(3);
    fake.put(FakeDiscord::message(CH, other, OWNER, "missed in home"));
    fake.gw(Gw::Op7);
    fake.wait_connections(2, WAIT);
    answered(&fake, CH, other);
    intake_ready(&hub);
    assert!(replies_to(&fake, thread, old).is_empty());
    assert_eq!(replies_to(&fake, thread, missed).len(), 1);
    assert!(hub.stop().success());
}

/// Only a forum or media starter shares the ID of its own thread. In a thread
/// opened from a message that ID belongs to the original in the parent.
#[test]
fn a_live_thread_delivers_each_owner_message_once_in_either_order() {
    for (kind, linked) in [(15, false), (16, false), (0, true), (0, false)] {
        for thread_first in [true, false] {
            live_thread_order(kind, linked, thread_first);
        }
    }
}

fn live_thread_order(kind: u64, linked: bool, thread_first: bool) {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH, NEW], "");
    fake.channel(NEW, kind, None);
    hub.start();
    intake_ready(&hub);
    let thread = fresh(101);
    let room = thread.to_string();
    let mut messages = Vec::new();
    let mut create = if linked {
        let parent = FakeDiscord::message(NEW, thread, OWNER, "original");
        fake.put(parent.clone());
        messages.push(parent);
        let create = fake.start_thread_unseen(NEW, &room, OWNER);
        // Discord's reference-only starter is not another owner request.
        messages.push(json!({
            "id": (thread + 1).to_string(), "channel_id": room, "type": 21,
            "message_reference": {"message_id": room, "channel_id": NEW, "guild_id": GUILD}
        }));
        create
    } else {
        fake.thread(&room, NEW);
        json!({"id": room, "type": 11, "guild_id": GUILD, "parent_id": NEW})
    };
    create["newly_created"] = json!(true);
    let first = if kind == 0 { thread + 2 } else { thread };
    let original = FakeDiscord::message(&room, first, OWNER, "first in thread");
    messages.push(original.clone());
    for message in &messages {
        if message["channel_id"] == room {
            fake.put(message.clone());
        }
    }
    if thread_first {
        fake.gw(Gw::Dispatch("THREAD_CREATE", create.clone()));
    }
    for message in messages {
        fake.gw(Gw::Dispatch("MESSAGE_CREATE", message));
    }
    if !thread_first {
        fake.gw(Gw::Dispatch("THREAD_CREATE", create));
    }
    if first == thread {
        // Redelivery after the first response must not repeat the prompt.
        answered(&fake, &room, first);
        fake.gw(Gw::Dispatch("MESSAGE_CREATE", original));
    }
    dispatch_barrier(&fake);
    let barrier = fresh(9999);
    fake.say(FakeDiscord::message(&room, barrier, OWNER, "barrier"));
    answered(&fake, &room, barrier);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    assert_eq!(
        wait_for_delivery(&hub, &db, &room, barrier),
        [first, barrier],
        "kind={kind} linked={linked} thread_first={thread_first}"
    );
    if linked {
        assert_eq!(wait_for_delivery(&hub, &db, NEW, thread), [thread]);
    }
    assert!(hub.stop().success());
    // Count the actual inputs: one response can cover joined requests.
    let prompts = std::fs::read_to_string(hub.root.join("bin/omp-data/prompts")).unwrap();
    assert_eq!(prompts.matches("first in thread").count(), 1);
}

/// A creation event on its own is not durable evidence of an unhandled post.
#[test]
fn a_forum_creation_does_not_reopen_a_saved_position_after_restart() {
    forum_starter_excluded(true);
}

#[test]
fn rediscovering_an_existing_forum_post_does_not_run_its_starter() {
    forum_starter_excluded(false);
}

fn forum_starter_excluded(restart: bool) {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH, NEW], "");
    fake.channel(NEW, 15, None);
    hub.start();
    intake_ready(&hub);
    let id = fresh(23);
    let room = id.to_string();
    fake.thread(&room, NEW);
    let mut create = json!({"id": room, "parent_id": NEW, "type": 11});
    let first = FakeDiscord::message(&room, id, OWNER, "late starter");
    if restart {
        create["newly_created"] = json!(true);
    } else {
        // An existing post becoming visible has no newly_created flag.
        fake.put(first.clone());
    }
    fake.gw(Gw::Dispatch("THREAD_CREATE", create));
    dispatch_barrier(&fake);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let saved = db
        .query_row(
            "SELECT position FROM positions WHERE relay = 'discord' AND room = ?1",
            [&room],
            snowflake,
        )
        .unwrap();
    assert_eq!(saved, id);
    if restart {
        assert!(hub.stop().success());
        hub.start();
        intake_ready(&hub);
        fake.put(first.clone());
    }
    fake.gw(Gw::Dispatch("MESSAGE_CREATE", first));
    let next = fresh(24);
    fake.say(FakeDiscord::message(&room, next, OWNER, "next post"));
    answered(&fake, &room, next);
    wait_for_delivery(&hub, &db, &room, next);
    assert!(hub.stop().success());
    assert_eq!(deliveries_in(&db, &room), [next]);
}

/// A forum post created during a reload has the same ID as its thread. The
/// older post also has a matching ID, but predates this watch.
#[test]
fn a_new_watch_keeps_the_live_forum_starter_only() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    fake.channel(NEW, 15, None);
    fake.thread(THIRD, NEW);
    let old = FakeDiscord::message(THIRD, THIRD.parse().unwrap(), OWNER, "before watch");
    fake.put(old.clone());
    hub.start();
    intake_ready(&hub);

    let probe = format!("/channels/{NEW}");
    let held = fake.hold("GET", &probe);
    let (room, id, original) = std::thread::scope(|scope| {
        scope.spawn(|| reload_without_jobs(&hub, &[CH, NEW]));
        fake.wait(WAIT, |f| f.calls("GET", &probe).pop());
        let id = fresh(23);
        let room = id.to_string();
        fake.thread(&room, NEW);
        let original = FakeDiscord::message(&room, id, OWNER, "during reload");
        fake.put(original.clone());
        held.send(()).unwrap();
        (room, id, original)
    });
    let path = format!("/channels/{room}/messages");
    fake.wait(WAIT, |f| f.calls("GET", &path).pop());
    intake_ready(&hub);
    assert_eq!(fake.bot_messages(&room), Vec::<Value>::new());
    fake.gw(Gw::Dispatch("MESSAGE_CREATE", old));
    fake.gw(Gw::Dispatch("MESSAGE_CREATE", original.clone()));
    fake.gw(Gw::Dispatch("MESSAGE_CREATE", original));
    dispatch_barrier(&fake);
    let barrier = fresh(24);
    fake.say(FakeDiscord::message(&room, barrier, OWNER, "barrier"));
    answered(&fake, &room, barrier);
    assert_eq!(replies_to(&fake, &room, id).len(), 1);
    assert_eq!(fake.bot_messages(THIRD), Vec::<Value>::new());
    assert!(hub.stop().success());
}

/// The REST snapshot can already include an owner message whose live dispatch is
/// still on the way. Only the dispatch is evidence that it belongs to this session.
#[test]
fn a_first_thread_snapshot_cannot_swallow_a_live_owner_message() {
    first_snapshot(false);
}

#[test]
fn a_first_thread_snapshot_cannot_swallow_a_pending_lookup() {
    first_snapshot(true);
}

fn first_snapshot(during_listing: bool) {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    fake.thread(THIRD, CH);
    let sibling = during_listing.then(|| {
        fake.thread(NEW, CH);
        fake.hold_history(NEW)
    });
    let old = fresh(1);
    fake.put(FakeDiscord::message(THIRD, old, OWNER, "before startup"));
    let listing = format!("/guilds/{GUILD}/threads/active");
    let release = fake.hold("GET", &listing);
    hub.start();
    fake.wait(WAIT, |f| {
        (!f.calls("GET", &listing).is_empty()).then_some(())
    });
    let live = fresh(2);
    let original = FakeDiscord::message(THIRD, live, OWNER, "during discovery");
    fake.put(original.clone());
    release.send(()).unwrap();
    if during_listing {
        let path = format!("/channels/{NEW}/messages");
        fake.wait(WAIT, |f| (!f.calls("GET", &path).is_empty()).then_some(()));
    } else {
        intake_ready(&hub);
    }
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    assert_eq!(thread_deliveries(&db), Vec::<u64>::new());
    fake.gw(Gw::Dispatch("MESSAGE_CREATE", original.clone()));
    fake.gw(Gw::Dispatch("MESSAGE_CREATE", original.clone()));
    if let Some(held) = sibling {
        dispatch_barrier(&fake);
        held.send(()).unwrap();
        intake_ready(&hub);
    }
    let barrier = fresh(3);
    fake.say(FakeDiscord::message(THIRD, barrier, OWNER, "barrier"));
    answered(&fake, THIRD, barrier);
    let delivered = wait_for_delivery(&hub, &db, THIRD, barrier);
    assert_eq!(delivered, [live, barrier]);
    assert!(hub.stop().success());
    hub.start();
    intake_ready(&hub);
    // A saved cursor is not a fresh snapshot. Even a stale dispatch cannot reopen it.
    fake.gw(Gw::Dispatch(
        "MESSAGE_CREATE",
        FakeDiscord::message(THIRD, old, OWNER, "before startup"),
    ));
    fake.gw(Gw::Dispatch("MESSAGE_CREATE", original));
    let next = fresh(4);
    fake.say(FakeDiscord::message(THIRD, next, OWNER, "after restart"));
    answered(&fake, THIRD, next);
    let delivered = wait_for_delivery(&hub, &db, THIRD, next);
    assert_eq!(delivered, [live, barrier, next]);
    assert!(hub.stop().success());
}

/// A guild listing outage must not block a known room, release a thread ahead of
/// its own history, or lose a new thread visible only to the eventual listing.
#[test]
fn a_failed_active_thread_listing_recovers_known_rooms_independently() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.tool_answers();
    fake.thread(THIRD, CH);
    hub.start();
    intake_ready(&hub);

    let listing = format!("/guilds/{GUILD}/threads/active");
    let history = format!("/channels/{CH}/messages");
    let blocked = format!("/channels/{THIRD}/messages");
    let listings = fake.calls("GET", &listing).len();
    let reads = fake.calls("GET", &history).len();
    fake.fail_reads(&listing, 503);
    fake.fail_reads(&blocked, 503);
    let release = fake.hold("GET", &listing);
    let missed = fresh(1);
    let live = missed + 1;
    let older = missed + 2;
    let held = missed + 3;
    let unseen = missed + 4;
    fake.put(FakeDiscord::message(CH, missed, OWNER, "missed in channel"));
    fake.put(FakeDiscord::message(
        THIRD,
        older,
        OWNER,
        "missed in thread",
    ));
    fake.thread(NEW, CH);
    fake.put(FakeDiscord::message(NEW, unseen, OWNER, "discovery only"));

    fake.gw(Gw::Op7);
    fake.wait(WAIT, |f| {
        (f.calls("GET", &listing).len() > listings).then_some(())
    });
    // Queue the originals before either history read; REST has no copy of them.
    for (room, id) in [(CH, live), (THIRD, held)] {
        fake.gw(Gw::Dispatch(
            "MESSAGE_CREATE",
            FakeDiscord::message(room, id, OWNER, "live on resume"),
        ));
    }
    dispatch_barrier(&fake);
    release.send(()).unwrap();

    let prompts = hub.root.join("bin/omp-data/prompts");
    let through = |id| {
        let marker = format!("/{id}]");
        hub.until(WAIT, || {
            let text = std::fs::read_to_string(&prompts).ok()?;
            text.contains(&marker).then_some(text)
        })
    };
    let first = through(live);
    assert!(!first.contains(&format!("/{held}]")), "{first}");
    fake.allow_reads(&blocked);
    // The thread needs another pass. The completed channel does not.
    let second = through(held);
    assert!(!second.contains(&format!("/{unseen}]")), "{second}");
    assert_eq!(fake.calls("GET", &history).len(), reads + 1);
    let status = hub.json(&["status", "discord", "--json"]);
    assert_eq!(status["health"]["caught_up"], false, "{status}");
    assert_eq!(status["healthy"], false, "{status}");

    fake.allow_reads(&listing);
    intake_ready(&hub);
    let all = through(unseen);
    let mut requests = all.split("[discord ").skip(1);
    for (room, id) in [
        (CH, missed),
        (CH, live),
        (THIRD, older),
        (THIRD, held),
        (NEW, unseen),
    ] {
        let prefix = format!("{room}/{id}]");
        let request = requests.next();
        assert!(request.is_some_and(|s| s.starts_with(&prefix)), "{all}");
    }
    assert!(requests.next().is_none(), "{all}");
    assert_eq!(fake.connections().len(), 2);
    assert!(hub.stop().success());
}

/// Config is already live, but the new parent's initial probe is still running.
/// Neither active discovery nor history can rescue the Gateway-only message.
#[test]
fn a_thread_lookup_waits_for_its_new_parent_to_finish_reloading() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.start();
    intake_ready(&hub);
    fake.channel(THIRD, 11, Some(NEW));
    fake.channel(CATEGORY, 0, None);
    let release = fake.hold_history(NEW);
    let id = std::thread::scope(|scope| {
        scope.spawn(|| reload_without_jobs(&hub, &[CH, NEW]));
        fake.wait(WAIT, |f| {
            f.calls("GET", &format!("/channels/{NEW}/messages")).pop()
        });
        let id = fresh(1);
        fake.gw(Gw::Dispatch(
            "MESSAGE_CREATE",
            FakeDiscord::message(THIRD, id, OWNER, "during parent probe"),
        ));
        // The resolver handles one lookup at a time. A second one proves the first
        // has made its eligibility decision before the parent can enter the watch.
        fake.wait(WAIT, |f| {
            f.calls("GET", &format!("/channels/{THIRD}")).pop()
        });
        fake.say(FakeDiscord::message(CATEGORY, id + 1, OWNER, "outside"));
        fake.wait(WAIT, |f| {
            f.calls("GET", &format!("/channels/{CATEGORY}")).pop()
        });
        release.send(()).unwrap();
        id
    });
    answered(&fake, THIRD, id);
    assert_eq!(fake.connections().len(), 1);
    assert!(replies_to(&fake, CATEGORY, id + 1).is_empty());
    assert!(hub.stop().success());
}

/// The first lookup exhausts the REST client's three tries. A later pass and RESUMED
/// must not move the cursor beyond the owner message that prompted the lookup.
#[test]
fn a_failed_thread_lookup_survives_a_live_pass_and_resume() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.start();
    intake_ready(&hub);
    let lookup = format!("/channels/{THIRD}");
    fake.fail_reads_times(&lookup, 503, 3);
    let first = fresh(1);
    fake.say(FakeDiscord::message(
        THIRD,
        first,
        OWNER,
        "before discovery",
    ));
    fake.wait(WAIT, |f| (f.calls("GET", &lookup).len() >= 3).then_some(()));
    fake.start_thread(CH, THIRD, OWNER);
    fake.say(FakeDiscord::message(THIRD, first + 1, OTHER, "later pass"));
    fake.gw(Gw::Op7);
    fake.wait_connections(2, WAIT);
    fake.wait(WAIT, |f| {
        f.calls("GET", &format!("{lookup}/messages")).pop()
    });
    answered(&fake, THIRD, first);
    intake_ready(&hub);
    assert_eq!(replies_to(&fake, THIRD, first).len(), 1);
    assert!(replies_to(&fake, THIRD, first + 1).is_empty());
    assert!(hub.stop().success());
}

/// The first response never arrives; the next says the thread is not visible yet.
/// No history, active listing, later message or reconnect can rescue this request.
#[test]
fn a_timed_out_thread_lookup_retries_without_discovery() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.start();
    intake_ready(&hub);
    fake.channel(THIRD, 11, Some(CH));
    let lookup = format!("/channels/{THIRD}");
    let held = fake.hold("GET", &lookup);
    let first = fresh(1);
    let text = "private pending request";
    fake.fail_reads(&format!("{lookup}/messages"), 404);
    fake.fail_reads(&format!("{lookup}/messages/{first}"), 404);
    fake.say(FakeDiscord::message(THIRD, first, OWNER, text));
    fake.wait(WAIT, |f| f.calls("GET", &lookup).pop());
    fake.fail_reads_times(&lookup, 404, 1);

    // Discord invalidates an interaction if its initial callback takes three seconds.
    let sent = std::time::Instant::now();
    dispatch_barrier(&fake);
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert!(callback.received_at.duration_since(sent) < Duration::from_secs(3));
    let status = hub.until(WAIT, || {
        let s = hub.json(&["status", "discord", "--json"]);
        s["health"]["last_error"]
            .as_str()?
            .contains(&first.to_string())
            .then_some(s)
    });
    assert!(!status.to_string().contains(text));
    answered(&fake, THIRD, first);
    drop(held);
    assert_eq!(fake.bot_messages(THIRD).len(), 1);
    assert_eq!(replies_to(&fake, THIRD, first).len(), 1);
    assert_eq!(fake.connections().len(), 1);
    assert!(hub.stop().success());
}

/// No thread event or active listing rescues this message. A stalled lookup must
/// not stall other Gateway traffic; after a crash only the watched parent qualifies.
#[test]
fn a_pending_thread_lookup_survives_a_crash_without_blocking_other_rooms() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.start();
    intake_ready(&hub);
    fake.channel(THIRD, 11, Some(CH));
    fake.channel(CATEGORY, 11, Some(NEW));
    let lookup = format!("/channels/{THIRD}");
    let held = fake.hold("GET", &lookup);
    let first = fresh(1);
    fake.say(FakeDiscord::message(THIRD, first, OWNER, "while hidden"));
    fake.wait(WAIT, |f| f.calls("GET", &lookup).pop());
    fake.say(FakeDiscord::message(CATEGORY, first + 1, OWNER, "outside"));
    let other = fresh(3);
    fake.say(FakeDiscord::message(CH, other, OWNER, "unrelated"));
    answered(&fake, CH, other);
    assert!(replies_to(&fake, THIRD, first).is_empty());
    hub.crash();
    drop(held);
    hub.start();
    answered(&fake, THIRD, first);
    fake.wait(WAIT, |f| {
        f.calls("GET", &format!("/channels/{CATEGORY}")).pop()
    });
    intake_ready(&hub);
    assert!(
        fake.calls("GET", &format!("/channels/{CATEGORY}/messages"))
            .is_empty()
    );
    assert!(replies_to(&fake, CATEGORY, first + 1).is_empty());
    assert_eq!(replies_to(&fake, THIRD, first).len(), 1);
    assert!(hub.stop().success());
}

/// Leave a real cursor, then take the thread out of the active listing. The older
/// owner is visible only to history; the next one starts an asynchronous lookup.
fn missed_thread_owner(
    fake: &FakeDiscord,
    hub: &mut TestHub,
    base: u64,
) -> tokio::sync::oneshot::Sender<()> {
    fake.thread(THIRD, CH);
    fake.put(FakeDiscord::message(THIRD, base, OTHER, "already read"));
    hub.start();
    intake_ready(hub);
    fake.hide_thread(THIRD);
    fake.gw(Gw::Dispatch("THREAD_DELETE", json!({"id": THIRD})));
    let lookup = format!("/channels/{THIRD}");
    let calls = || {
        fake.calls("GET", &lookup)
            .iter()
            .filter(|s| s.path == lookup)
            .count()
    };
    let before = calls();
    let held = fake.hold("GET", &lookup);
    fake.put(FakeDiscord::message(THIRD, base + 1, OWNER, "history only"));
    fake.say(FakeDiscord::message(
        THIRD,
        base + 2,
        OWNER,
        "live original",
    ));
    fake.wait(WAIT, |_| (calls() > before).then_some(()));
    fake.thread(THIRD, CH);
    held
}

fn snowflake(row: &rusqlite::Row<'_>) -> rusqlite::Result<u64> {
    Ok(u64::try_from(row.get::<_, i64>(0)?).unwrap())
}

fn thread_deliveries(db: &rusqlite::Connection) -> Vec<u64> {
    deliveries_in(db, THIRD)
}

// Discord can see the reply before the hub commits the handoff. Wait only for
// the marker, then let the caller check the complete sequence in that read.
fn wait_for_delivery(
    hub: &TestHub,
    db: &rusqlite::Connection,
    room: &str,
    marker: u64,
) -> Vec<u64> {
    hub.until(WAIT, || {
        let ids = deliveries_in(db, room);
        ids.contains(&marker).then_some(ids)
    })
}

fn deliveries_in(db: &rusqlite::Connection, room: &str) -> Vec<u64> {
    db.prepare(
        "SELECT seq FROM handoffs WHERE relay = 'discord' AND room = ?1 \
         AND state = 'delivered' ORDER BY rowid",
    )
    .unwrap()
    .query_map([room], snowflake)
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

#[test]
fn a_resumed_lookup_cannot_finish_ahead_of_failed_history() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    let base = fresh(100);
    let held = missed_thread_owner(&fake, &mut hub, base);
    let history = format!("/channels/{THIRD}/messages");
    fake.fail_reads(&history, 503);
    let reads = fake.calls("GET", &history).len();
    fake.gw(Gw::Op7);
    fake.wait_connections(2, WAIT);
    hub.until(WAIT, || {
        let status = hub.json(&["status", "discord", "--json"]);
        (status["health"]["last_error"] == "catch-up read: catch-up remains owed").then_some(())
    });
    held.send(()).unwrap();
    fake.wait(WAIT, |f| {
        (f.calls("GET", &history).len() >= reads + 3).then_some(())
    });
    fake.say(FakeDiscord::message(THIRD, base + 3, OTHER, "later pass"));
    fake.say(FakeDiscord::message(CH, base + 4, OWNER, "independent"));
    answered(&fake, CH, base + 4);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let cursor: u64 = db
        .query_row(
            "SELECT position FROM positions WHERE relay = 'discord' AND room = ?1",
            [THIRD],
            snowflake,
        )
        .unwrap();
    assert_eq!(cursor, base);
    assert_eq!(thread_deliveries(&db), Vec::<u64>::new());
    fake.allow_reads(&history);
    intake_ready(&hub);
    let delivered = hub.until(WAIT, || {
        let delivered = thread_deliveries(&db);
        delivered.contains(&(base + 2)).then_some(delivered)
    });
    assert_eq!(delivered, [base + 1, base + 2]);
    assert!(hub.stop().success());
}

/// Leave A in history only and B in the durable queue above a saved thread cursor.
fn crash_with_queued_thread_owner(fake: &FakeDiscord, hub: &mut TestHub) -> (u64, u64) {
    hub.tool_answers();
    hub.env
        .push(("CATALY_FAULT".into(), "relay_after_arrival".into()));
    let base = fresh(100);
    fake.thread(THIRD, CH);
    fake.put(FakeDiscord::message(THIRD, base, OTHER, "already read"));
    hub.start();
    intake_ready(hub);
    let (a, b) = (base + 1, base + 2);
    fake.put(FakeDiscord::message(THIRD, a, OWNER, "history only"));
    fake.say(FakeDiscord::message(THIRD, b, OWNER, "queued before crash"));
    assert!(!hub.wait_exit(WAIT).success());
    hub.env.clear();
    (a, b)
}

/// Restoring a parent must recover its queued thread's history even if the
/// thread is absent from every active listing after the crash.
#[test]
fn a_restored_parent_recovers_missed_history_before_its_queued_thread_owner() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    let (a, b) = crash_with_queued_thread_owner(&fake, &mut hub);
    fake.hide_thread(THIRD);
    fake.deny(CH, 50001);
    hub.start();
    no_readable_watch(&hub);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    assert_eq!(thread_deliveries(&db), Vec::<u64>::new());

    fake.deny(CH, 0);
    assert!(hub.cli(&["config", "reload"]).status.success());
    intake_ready(&hub);
    hub.until(WAIT, || thread_deliveries(&db).contains(&b).then_some(()));
    assert_eq!(thread_deliveries(&db), [a, b]);
    assert!(hub.stop().success());
}

/// Before discovery can restore B's thread, C arrives live and its lookup must
/// merge the older, history-only A first.
#[test]
fn a_startup_lookup_cannot_drain_a_queued_owner_ahead_of_missed_history() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    let (a, b) = crash_with_queued_thread_owner(&fake, &mut hub);
    let c = b + 1;

    let discovery = fake.hold("GET", &format!("/guilds/{GUILD}/threads/active"));
    let prefix = fake.hold_history(THIRD);
    hub.start();
    fake.wait_connections(2, WAIT);
    fake.say(FakeDiscord::message(THIRD, c, OWNER, "live on restart"));
    let history = format!("/channels/{THIRD}/messages");
    let before = format!("before={c}");
    fake.wait(WAIT, |f| {
        f.calls("GET", &history)
            .into_iter()
            .find(|s| s.query.contains(&before))
    });
    discovery.send(()).unwrap();
    // Let the startup round try to drain while C's history prefix is still blocked.
    hub.until(WAIT, || {
        let s = hub.json(&["status", "discord", "--json"]);
        (s["health"]["last_error"] == "catch-up read: catch-up remains owed"
            && s["health"]["last_round_ms"].is_i64())
        .then_some(())
    });
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    assert_eq!(thread_deliveries(&db), Vec::<u64>::new());
    prefix.send(()).unwrap();
    intake_ready(&hub);
    hub.until(WAIT, || thread_deliveries(&db).contains(&c).then_some(()));
    assert_eq!(thread_deliveries(&db), [a, b, c]);
    let prompts = std::fs::read_to_string(hub.root.join("bin/omp-data/prompts")).unwrap();
    // One RPC may batch several owners while the lead resumes. Check the
    // individual Discord envelopes, not the number of transport frames.
    let mut requests = prompts.split("[discord ").skip(1);
    for (id, text) in [
        (a, "history only"),
        (b, "queued before crash"),
        (c, "live on restart"),
    ] {
        assert!(
            requests.next().is_some_and(|request| {
                request.starts_with(&format!("{THIRD}/{id}]")) && request.contains(text)
            }),
            "{prompts}"
        );
    }
    assert!(requests.next().is_none(), "{prompts}");
    assert!(hub.stop().success());
}

#[test]
fn a_crash_after_admission_needs_no_message_recovery() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.tool_answers();
    hub.env
        .push(("CATALY_FAULT".into(), "relay_after_arrival".into()));
    hub.start();
    intake_ready(&hub);
    fake.channel(THIRD, 11, Some(CH));
    let first = fresh(1);
    fake.say(FakeDiscord::message(THIRD, first, OWNER, "committed"));
    assert!(!hub.wait_exit(WAIT).success());
    hub.env.clear();
    let exact = format!("/channels/{THIRD}/messages/{first}");
    fake.fail_reads(&exact, 503);
    fake.thread(THIRD, CH);
    fake.put(FakeDiscord::message(THIRD, first + 1, OWNER, "following"));
    hub.start();
    intake_ready(&hub);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    hub.until(WAIT, || {
        thread_deliveries(&db).contains(&(first + 1)).then_some(())
    });
    assert_eq!(thread_deliveries(&db), [first, first + 1]);
    assert!(fake.calls("GET", &exact).is_empty());
    assert!(hub.stop().success());
}

#[test]
fn a_rejected_edit_is_not_admitted_again_from_history() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    let base = fresh(100);
    let held = missed_thread_owner(&fake, &mut hub, base);
    hub.crash();
    drop(held);
    let edited = base + 2;
    fake.remove(THIRD, &edited.to_string());
    let mut copy = FakeDiscord::message(THIRD, edited, OWNER, "edited while down");
    copy["edited_timestamp"] = json!("2026-01-01T00:00:00Z");
    fake.put(copy);
    fake.put(FakeDiscord::message(THIRD, base + 3, OWNER, "after edit"));
    hub.start();
    intake_ready(&hub);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    hub.until(WAIT, || {
        thread_deliveries(&db).contains(&(base + 3)).then_some(())
    });
    assert!(
        !fake
            .calls("GET", &format!("/channels/{THIRD}/messages/{edited}"))
            .is_empty()
    );
    assert_eq!(thread_deliveries(&db), [base + 1, base + 3]);
    assert!(replies_to(&fake, THIRD, edited).is_empty());
    assert!(hub.stop().success());
}

#[test]
fn a_lookup_retries_persistence_before_reading_the_thread() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.start();
    intake_ready(&hub);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_lookup BEFORE INSERT ON relay_state
         WHEN NEW.relay = 'discord'
         BEGIN SELECT RAISE(ABORT, 'cannot save lookup'); END;",
    )
    .unwrap();
    fake.channel(THIRD, 11, Some(CH));
    let id = fresh(1);
    fake.say(FakeDiscord::message(THIRD, id, OWNER, "must persist"));
    hub.until(WAIT, || {
        let s = hub.json(&["status", "discord", "--json"]);
        s["health"]["last_error"]
            .as_str()?
            .contains("cannot save lookup")
            .then_some(())
    });
    let other = fresh(2);
    fake.say(FakeDiscord::message(CH, other, OWNER, "independent"));
    answered(&fake, CH, other);
    assert!(fake.calls("GET", &format!("/channels/{THIRD}")).is_empty());
    db.execute_batch("DROP TRIGGER refuse_lookup;").unwrap();
    answered(&fake, THIRD, id);
    hub.until(WAIT, || (thread_deliveries(&db) == [id]).then_some(()));
    assert!(hub.stop().success());
}

#[test]
fn a_lookup_commit_failure_does_not_abort_an_unrelated_post() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.start();
    intake_ready(&hub);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_retirement BEFORE UPDATE ON relay_state
         WHEN NEW.relay = 'discord' AND NEW.doc = '[]'
         BEGIN SELECT RAISE(ABORT, 'cannot retire lookup'); END;",
    )
    .unwrap();
    let held = fake.hold_create(CH);
    let first = fresh(1);
    fake.say(FakeDiscord::message(CH, first, OWNER, "posting now"));
    answered(&fake, CH, first);
    fake.channel(THIRD, 11, Some(CH));
    fake.say(FakeDiscord::message(THIRD, first + 1, OWNER, "new thread"));
    hub.until(WAIT, || {
        let s = hub.json(&["status", "discord", "--json"]);
        s["health"]["last_error"]
            .as_str()?
            .contains("cannot retire lookup")
            .then_some(())
    });
    held.send(()).unwrap();
    db.execute_batch("DROP TRIGGER refuse_retirement;").unwrap();
    answered(&fake, THIRD, first + 1);
    assert_eq!(fake.connections().len(), 1);
    assert_eq!(replies_to(&fake, CH, first).len(), 1);
    assert!(hub.stop().success());
}

/// Losing history on one resume does not end a continuous watch or reset its position.
#[test]
fn the_next_resume_recovers_a_watch_after_a_history_404() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    let baseline = 800_000_000_000_000_601;
    fake.put(FakeDiscord::message(CH, baseline, OWNER, "before startup"));
    hub.start();
    intake_ready(&hub);
    let history = format!("/channels/{CH}/messages");
    fake.fail_reads(&history, 404);
    fake.gw(Gw::Op7);
    fake.wait_connections(2, WAIT);
    no_readable_watch(&hub);

    let missed = baseline + 1;
    fake.put(FakeDiscord::message(CH, missed, OWNER, "while unavailable"));
    fake.allow_reads(&history);
    fake.gw(Gw::Op7);
    fake.wait_connections(3, WAIT);
    answered(&fake, CH, missed);
    intake_ready(&hub);
    assert!(replies_to(&fake, CH, baseline).is_empty());
    assert_eq!(replies_to(&fake, CH, missed).len(), 1);
    let notices = hub
        .events()
        .into_iter()
        .filter(|e| e["kind"] == "relay.held" && e.to_string().contains(CH))
        .count();
    assert_eq!(notices, 1);
    assert!(hub.stop().success());
}

#[test]
fn a_category_is_not_a_readable_message_channel() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CATEGORY, CH], "");
    fake.channel(CATEGORY, 4, None);
    hub.start();
    intake_ready(&hub);
    let status = hub.json(&["status", "discord", "--json"]);
    assert_eq!(status["health"]["watched_channels"], 1);
    let id = fresh(1);
    fake.say(FakeDiscord::message(CH, id, OWNER, "still watched"));
    answered(&fake, CH, id);

    reload_without_jobs(&hub, &[CATEGORY]);
    no_readable_watch(&hub);
    let history = format!("/channels/{CATEGORY}/messages");
    assert!(fake.calls("GET", &history).is_empty());
    assert!(hub.stop().success());
}

/// With 30 watched channels the picker shows the first 25 and says so; channels it could not show
/// stay watched after a pick.
#[test]
fn channels_past_the_picker_are_kept() {
    let fake = FakeDiscord::start();
    let many: Vec<String> = (0..30)
        .map(|i| (600_000_000_000_000_100u64 + i).to_string())
        .collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    let mut hub = hub(&fake, &refs, "");
    hub.start();
    let panel = ready(&hub, &fake);
    let picker = press(&fake, OWNER, &panel);
    let select = &picker["data"]["components"][0]["components"][0];
    assert_eq!(select["default_values"].as_array().unwrap().len(), 25);
    assert_eq!(select["default_values"][24]["id"], many[24]);
    assert!(
        picker["data"]["content"]
            .as_str()
            .unwrap()
            .contains("The other 5 watched channels do not fit in the list and stay watched."),
        "{picker}"
    );
    let done = pick(&fake, GUILD, OWNER, &panel, &refs[..3]);
    let content = done["data"]["content"].as_str().unwrap();
    assert!(
        content.contains("(5 channels the list could not show are kept)"),
        "{content}"
    );
    let kept: Vec<&str> = refs[..3].iter().chain(&refs[25..]).copied().collect();
    let list: Vec<String> = kept.iter().map(|c| format!("\"{c}\"")).collect();
    let text = config_text(&hub);
    assert!(
        text.contains(&format!("channels = [{}]", list.join(", "))),
        "{text}"
    );
    assert!(text.contains(&format!("home = \"{}\"", refs[0])), "{text}");
    fake.say(FakeDiscord::message(
        refs[29],
        800_000_000_000_000_301,
        OWNER,
        "a kept room",
    ));
    answered(&fake, refs[29], 800_000_000_000_000_301);
    assert!(hub.stop().success());
}

/// A pick while the lead sleeps applies on the running intake without waking it: the panel
/// interaction is not a message for the lead. The owner's first message in the channel picked then
/// wakes it on the same session and is answered there.
#[test]
fn a_pick_while_the_lead_sleeps_leaves_it_asleep_until_a_message_in_the_new_channel() {
    let fake = FakeDiscord::start();
    let mut hub = hub(&fake, &[CH], "");
    hub.env
        .push(("CATALY_IDLE_SLEEP".into(), std::path::PathBuf::from("5s")));
    hub.start();
    let panel = ready(&hub, &fake);
    let lead = |hub: &TestHub| hub.json(&["chat", "status", "--json"]);
    let slept = hub.until(WAIT, || {
        let v = lead(&hub);
        (v["phase"] == "asleep").then_some(v)
    });
    let session = slept["asleep"]["session_id"].clone();
    assert!(session.is_string(), "{slept}");
    let pids = hub.root.join("bin/omp-data/pids");
    let starts = std::fs::read_to_string(&pids).unwrap().lines().count();

    let done = pick(&fake, GUILD, OWNER, &panel, &[CH, NEW]);
    assert_eq!(
        done["data"]["content"],
        format!("📡 Watching: <#{CH}> <#{NEW}>"),
        "{done}"
    );
    assert!(
        config_text(&hub).contains(&format!("channels = [\"{CH}\", \"{NEW}\"]")),
        "{}",
        config_text(&hub)
    );
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        lead(&hub)["phase"],
        "asleep",
        "the pick does not wake the lead"
    );
    assert_eq!(
        std::fs::read_to_string(&pids).unwrap().lines().count(),
        starts
    );

    let id = fresh(5);
    fake.say(FakeDiscord::message(
        NEW,
        id,
        OWNER,
        "wake up in the new room",
    ));
    answered(&fake, NEW, id);
    let woke = lead(&hub);
    assert_eq!(woke["session"]["session_id"], session, "{woke}");
    assert_eq!(fake.connections().len(), 1, "one Gateway connection");
    assert!(hub.stop().success());
}

/// Idle resident memory of the hub with 1 and then 5 watched channels, Discord connected and the
/// lead attached on the fake OMP: `VmRSS` 10 s after intake and the lead are ready, as in
/// `docs/measurements.md`. `cargo test --release --test watch -- --ignored --nocapture idle_rss`.
#[test]
#[ignore = "measurement; run with --release --ignored --nocapture"]
fn idle_rss_by_watched_channels() {
    for n in [1u64, 5] {
        let fake = FakeDiscord::start();
        let channels: Vec<String> = (0..n)
            .map(|i| (600_000_000_000_000_100u64 + i).to_string())
            .collect();
        let refs: Vec<&str> = channels.iter().map(String::as_str).collect();
        let mut hub = hub(&fake, &refs, "");
        hub.start();
        intake_ready(&hub);
        std::thread::sleep(Duration::from_secs(10));
        let pid = hub.json(&["status", "--json"])["pid"].as_u64().unwrap();
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        let rss = status
            .lines()
            .find(|l| l.starts_with("VmRSS:"))
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_string();
        eprintln!("MEASURE idle_rss channels={n} vmrss_kb={rss}");
        assert!(hub.stop().success());
    }
}
