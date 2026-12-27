//! Registration and admission before a native workflow can reach a work session.

use super::*;

#[test]
fn discord_workflow_commands_are_registered_with_one_required_task() {
    let fake = FakeDiscord::start();
    let (mut hub, _) = workflow_hub(&fake, false);
    let named = |name: &str| {
        fake.wait(WAIT, |f| {
            f.calls("POST", "/commands")
                .into_iter()
                .find(|call| call.body["name"] == name)
        })
        .body
    };
    for name in NAMES {
        let command = named(name);
        assert_eq!(command["type"], 1, "{name}");
        let options = command["options"].as_array().unwrap();
        assert_eq!(options.len(), 1, "{name}: {options:?}");
        assert_eq!(options[0]["name"], "task", "{name}");
        assert_eq!(options[0]["type"], 3, "{name}");
        assert_eq!(options[0]["required"], true, "{name}");
        assert_eq!(options[0]["max_length"], 2000, "{name}");
    }
    // The earlier commands stay beside them; the workflows only the lead selects are not offered.
    for name in ["superkit", "work-resume", "usage-reset"] {
        named(name);
    }
    let registered = fake.calls("POST", "/commands");
    for name in ["superstack", "orchestrate", "workflowz", "jevify"] {
        assert!(
            registered.iter().all(|call| call.body["name"] != name),
            "{name}"
        );
    }
    assert!(hub.stop().success());
}

#[test]
fn discord_workflow_takes_only_the_owners_fresh_valid_task_in_a_watched_room() {
    let fake = FakeDiscord::start();
    let (mut hub, _) = workflow_hub(&fake, false);
    let valid = task(MARK);

    let mut stranger = slash(id_now(1), "stranger", "super", CH, &valid);
    stranger["member"]["user"]["id"] = json!(OTHER);
    let mut bot = slash(id_now(2), "bot", "super", CH, &valid);
    bot["member"]["user"]["bot"] = json!(true);
    let unwatched = slash(id_now(3), "unwatched", "super", UNWATCHED, &valid);
    for command in [&stranger, &bot, &unwatched] {
        send(&fake, command);
        let token = command["token"].as_str().unwrap();
        let said = answer(&fake, token);
        assert!(said.contains("not available here"), "{token}: {said}");
        assert_eq!(carried_out(&fake, token), 0, "{token}");
    }

    let two_minutes_ago = id_now(4) - (120_000 << 22);
    send(
        &fake,
        &slash(two_minutes_ago, "stale", "super-run", CH, &valid),
    );
    let said = answer(&fake, "stale");
    assert!(said.contains("no longer fresh"), "{said}");
    assert_eq!(carried_out(&fake, "stale"), 0);

    let mut twice = valid.as_array().unwrap().clone();
    twice.extend(twice.clone());
    let malformed = [
        ("missing", json!([])),
        ("blank", task(" \n ")),
        ("long", task(&"a".repeat(2001))),
        ("number", json!([{"name": "task", "type": 4, "value": 1}])),
        (
            "other",
            json!([{"name": "setting", "type": 3, "value": MARK}]),
        ),
        ("twice", json!(twice)),
    ];
    for (n, (token, options)) in (5..).zip(malformed) {
        send(&fake, &slash(id_now(n), token, "super-graph", CH, &options));
        let said = answer(&fake, token);
        assert!(said.contains("Usage: /super-graph"), "{token}: {said}");
        assert_eq!(carried_out(&fake, token), 0, "{token}");
    }

    // Another application's command is not answered at all.
    let mut foreign = slash(id_now(20), "foreign-app", "super", CH, &valid);
    foreign["application_id"] = json!("500000000000000009");
    send(&fake, &foreign);

    // The same room, owner and shape pass once nothing is wrong; the limit counts characters.
    let longest = format!("{MARK}{}", "가".repeat(2000 - MARK.len()));
    let accepted = slash(id_now(21), "accepted", "super", CH, &task(&longest));
    send(&fake, &accepted);
    let said = answer(&fake, "accepted");
    assert!(said.contains("Superkit"), "{said}");
    assert_eq!(carried_out(&fake, "accepted"), 1);

    assert!(fake.calls("POST", "/foreign-app/callback").is_empty());
    assert_eq!(work_keys(&hub), Vec::<String>::new());
    assert!(threads_started(&fake).is_empty());
    assert_task_stayed_private(&hub, &fake);
    assert!(hub.stop().success());
}
