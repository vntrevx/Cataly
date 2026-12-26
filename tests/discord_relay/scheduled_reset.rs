//! Both entry points use the sandbox's fake OMP. Count attempts, not success messages: even
//! a child that exits with a lost result may already have consumed the owner's single reset.

use super::*;

const ACCOUNT: &str = "openai-codex/2";
const CONTINUE: &str = "[scheduled reset confirmed]";

fn attempts(hub: &TestHub) -> Vec<String> {
    std::fs::read_to_string(hub.root.join("bin/omp-data/resets"))
        .unwrap_or_default()
        .lines()
        .filter(|line| *line != "usage reset --json")
        .map(str::to_string)
        .collect()
}

fn schedule_id(reply: &str) -> &str {
    assert!(reply.contains(ACCOUNT), "{reply}");
    reply
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .find(|word| {
            word.strip_prefix("reset-").is_some_and(|id| {
                id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
        })
        .unwrap_or_else(|| panic!("no schedule id: {reply}"))
}

fn direct(fake: &FakeDiscord, id: u64, text: &str) -> String {
    fake.say(FakeDiscord::message(CH, id, OWNER, text));
    let reply = bot_reply(fake, id);
    assert_reset_notice(&reply);
    reply
}

/// Move just the deadline while the only writer is stopped, as if it passed during downtime.
fn restart_due(hub: &mut TestHub) -> i64 {
    assert!(hub.stop().success());
    assert_eq!(attempts(hub), Vec::<String>::new());
    assert_eq!(prompts_with(hub, &[CONTINUE]), 0);
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let due = db
        .query_row(
            "SELECT json_extract(doc, '$.due_ms') FROM coord WHERE kind = 'usage_reset'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let changed = db
        .execute(
            "UPDATE coord SET doc = json_set(doc, '$.due_ms', ?1) \
             WHERE kind = 'usage_reset' AND json_extract(doc, '$.phase') = 'pending'",
            [jiff::Timestamp::now().as_millisecond()],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(db);
    hub.start();
    due
}

fn finished(hub: &TestHub) {
    let db = rusqlite::Connection::open_with_flags(
        hub.state().join("cataly.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    hub.until(WAIT, || {
        let active: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM coord WHERE kind = 'usage_reset')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        (!active).then_some(())
    });
}

fn block_chat(hub: &TestHub) {
    lead_idle(hub);
    hub.fixture("omp", "limit", Some("CHAT_QUOTA"));
    assert!(hub.cli(&["chat", "send", "CHAT_QUOTA"]).status.success());
    // The event follows persistence of the block, unlike a live session snapshot.
    hub.until(WAIT, || {
        hub.events()
            .into_iter()
            .find(|event| event["kind"] == "session.quota_blocked")
    });
    hub.fixture("omp", "limit", None);
    assert!(hub.json(&["chat", "status", "--json"])["session"]["quota_blocked"].is_string());
}

#[test]
fn owner_words_schedule_one_reset_and_resume_the_blocked_chat_after_restart() {
    let fake = FakeDiscord::start();
    let mut hub = relay_hub(&fake, &[], "");
    hub.start();
    ready(&hub);
    let file = session_file(&hub);
    let message = ask_tool_lead(
        &hub,
        &fake,
        id_now(1),
        "내일 한국 시간 새벽 5시에 GPT 2번 계정 쿠폰 하나 쓰고 이 대화에서 하던 일 계속해 줘.",
    );
    let reference = format!("discord:{CH}/{message}");
    // Tomorrow in Korea, irrespective of the test host's time zone.
    let tomorrow = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(33 * 3600);
    let at = tomorrow.strftime("%Y-%m-%dT05:00:00+09:00").to_string();
    let (mut lead, _) = LeadBridge::connect(&hub);
    let (reply, error) = lead.tool(&json!({
        "op":"omp.reset", "message":reference, "reset":ACCOUNT, "count":1,
        "at":at, "resume":"chat"
    }));
    assert!(!error, "{reply}");
    let id = schedule_id(&reply);
    let (list, error) = lead.tool(&json!({"op":"omp.reset.schedules", "message":reference}));
    assert!(
        !error && list.contains(id) && list.contains(ACCOUNT),
        "{list}"
    );
    // A separate tool call, even with a different spelling, cannot spend the reservation now.
    let (reply, error) = lead.tool(&json!({
        "op":"omp.reset", "message":reference, "reset":"codex/02", "count":1, "at":"now"
    }));
    assert!(error, "{reply}");
    drop(lead);
    block_chat(&hub);
    let due = restart_due(&mut hub);
    assert_eq!(due, at.parse::<jiff::Timestamp>().unwrap().as_millisecond());
    ready(&hub);
    in_file(&hub, file.to_str().unwrap(), CONTINUE);
    hub.until(WAIT, || {
        let chat = hub.json(&["chat", "status", "--json"]);
        (chat["session"]["quota_blocked"].is_null() && chat["session"]["status"] == "idle")
            .then_some(())
    });
    finished(&hub);
    assert_eq!(prompts_with(&hub, &[CONTINUE, &reference]), 1);
    let (mut lead, _) = LeadBridge::connect(&hub);
    let (result, error) = lead.tool(&json!({
        "op":"answer", "message":reference, "text":"The interrupted job is complete."
    }));
    assert!(!error, "{result}");
    assert!(fake.bot_messages(CH).iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|s| s.contains("The interrupted job is complete."))
    }));
    drop(lead);
    assert_eq!(session_file(&hub), file);
    assert!(hub.stop().success());
    hub.start();
    ready(&hub);
    assert!(hub.stop().success());
    assert_eq!(attempts(&hub), ["usage reset openai-codex/2"]);
    assert_eq!(prompts_with(&hub, &[CONTINUE]), 1);
    assert_eq!(prompts_with(&hub, &["CHAT_QUOTA"]), 1);
}

#[test]
fn scheduling_requires_original_owner_words_a_single_count_and_an_explicit_time() {
    let fake = FakeDiscord::start();
    let mut hub = relay_hub(&fake, &[], "");
    hub.start();
    ready(&hub);
    let base = id_now(0);
    let words = "Use one Team reset in an hour";
    fake.say(FakeDiscord::message(CH, base, OTHER, words));
    let source = ask_tool_lead(&hub, &fake, base + 1, words);
    let message = format!("discord:{CH}/{source}");
    let (mut lead, _) = LeadBridge::connect(&hub);
    let request = json!({
        "op":"omp.reset", "message":message, "reset":ACCOUNT, "count":1, "at":"1h"
    });
    for (field, value) in [
        ("message", json!(format!("discord:{CH}/{base}"))),
        ("message", Value::Null),
        ("count", Value::Null),
        ("count", json!(2)),
        ("at", json!("05:00")),
        ("at", json!(3600)),
        ("resume", json!("work:missing")),
    ] {
        let mut bad = request.clone();
        if value.is_null() {
            bad.as_object_mut().unwrap().remove(field);
        } else {
            bad[field] = value;
        }
        let (reply, error) = lead.tool(&bad);
        assert!(error, "accepted {bad}: {reply}");
    }
    let (reply, error) = lead.tool(&request);
    assert!(!error, "{reply}");
    let id = schedule_id(&reply);
    let cancel = ask_tool_lead(&hub, &fake, id_now(2), &format!("Cancel {id}"));
    let (reply, error) = lead.tool(&json!({
        "op":"omp.reset.cancel", "message":format!("discord:{CH}/{cancel}"), "id":id
    }));
    assert!(!error, "{reply}");
    finished(&hub);
    assert!(hub.stop().success());
    assert_eq!(attempts(&hub), Vec::<String>::new());
}

#[test]
fn direct_schedule_list_and_cancel_need_no_model_and_only_accept_the_owner() {
    let fake = FakeDiscord::start();
    let mut hub = usage_reset_hub(&fake);
    let base = id_now(0);
    let command = "/usage-reset openai-codex/2 1 at 30m";
    let list = "/usage-reset schedules";
    fake.say(FakeDiscord::message(CH, base, OTHER, command));
    direct(&fake, base + 1, "/usage-reset openai-codex/2 2 at 30m");
    direct(&fake, base + 2, "/usage-reset openai-codex/2 1 at 05:00");
    assert!(direct(&fake, base + 3, list).contains("no scheduled resets"));
    let reply = direct(&fake, base + 4, command);
    let id = schedule_id(&reply);
    let cancel = format!("/usage-reset cancel {id}");
    fake.say(FakeDiscord::message(CH, base + 5, OTHER, &cancel));
    let listing = direct(&fake, base + 6, list);
    assert!(
        listing.contains(id) && listing.contains(ACCOUNT),
        "{listing}"
    );
    direct(&fake, base + 7, &cancel);
    assert!(direct(&fake, base + 8, list).contains("no scheduled resets"));
    // A second request, unlike the cancelled one, runs at its deadline without a lead.
    let next = direct(&fake, base + 9, command);
    assert_ne!(schedule_id(&next), id);
    restart_due(&mut hub);
    finished(&hub);
    assert!(hub.stop().success());
    assert_eq!(attempts(&hub), ["usage reset openai-codex/2"]);
    assert_eq!(prompts_with(&hub, &[]), 0);
}

#[test]
fn a_named_schedule_never_substitutes_another_reset() {
    for replaced in [false, true] {
        let fake = FakeDiscord::start();
        let mut hub = usage_reset_hub(&fake);
        hub.fixture("omp", "version", Some("19.8.13"));
        let inventory = |id: &str| {
            let accounts = json!({"accounts":[{
                "provider":"openai-codex", "credentialId":2, "accountId":"team-id",
                "email":"team@example.invalid", "orgId":"team-id",
                "availableCount":2, "redeemableCount":2,
                "credits":[
                    {"id":"weekly", "status":"available", "usable":true, "remainingCount":1,
                     "clears":["7d"]},
                    {"id":id, "status":"available", "usable":true, "remainingCount":1,
                     "clears":["5h","7d"]}
                ]
            }]});
            hub.fixture("omp", "reset-accounts.json", Some(&accounts.to_string()));
        };
        inventory("Full_2");
        let reply = direct(&fake, id_now(1), "/usage-reset codex/2:Full_2 1 at 1h");
        assert!(reply.contains("openai-codex/2:Full_2"), "{reply}");
        if replaced {
            // Same login, balance and limits, but not the owner's chosen ID.
            inventory("replacement");
        }
        restart_due(&mut hub);
        finished(&hub);
        assert!(hub.stop().success());
        if replaced {
            assert_eq!(attempts(&hub), [] as [String; 0]);
        } else {
            assert_eq!(attempts(&hub), ["usage reset openai-codex/2:Full_2"]);
        }
    }
}

#[test]
fn a_reused_credential_number_does_not_authorize_the_replacement_account() {
    let fake = FakeDiscord::start();
    let mut hub = usage_reset_hub(&fake);
    let reply = direct(&fake, id_now(1), "/usage-reset openai-codex/2 1 at 30m");
    schedule_id(&reply);
    let changed = json!({"accounts":[{
        "provider":"openai-codex", "credentialId":2, "accountId":"replacement",
        "email":"team@example.invalid","orgId":"replacement",
        "availableCount":1, "redeemableCount":1
    }]});
    hub.fixture("omp", "reset-accounts.json", Some(&changed.to_string()));
    restart_due(&mut hub);
    finished(&hub);
    assert!(hub.stop().success());
    assert_eq!(attempts(&hub), Vec::<String>::new());
}

#[test]
fn discovered_organization_is_not_proof_of_a_scoped_claude_login() {
    let fake = FakeDiscord::start();
    let mut hub = usage_reset_hub(&fake);
    let accounts = json!({"accounts":[{"provider":"anthropic","credentialId":3,
        "email":"user@example.invalid","orgId":"one","availableCount":1,"redeemableCount":1}]});
    hub.fixture("omp", "reset-accounts.json", Some(&accounts.to_string()));
    let login = |key| {
        let logins = json!({"accounts":[{"provider":"anthropic","identityKey":key}]});
        hub.fixture("omp", "reset-logins.json", Some(&logins.to_string()));
    };
    let order = "/usage-reset anthropic/3 1 at 1h";
    login("email:user@example.invalid");
    assert!(!direct(&fake, id_now(1), order).contains("reset-"));
    login("email:user@example.invalid|org:one");
    assert!(direct(&fake, id_now(2), order).contains("reset-"));
    login("email:user@example.invalid|org:two");
    restart_due(&mut hub);
    finished(&hub);
    assert!(hub.stop().success());
    assert_eq!(attempts(&hub), Vec::<String>::new());
}

#[test]
fn a_confirmed_reset_continues_only_the_selected_work_session() {
    let fake = FakeDiscord::start();
    let (mut hub, file, id) = lane_thread_to_lead(&fake, "800000000000000198", "", "", None);
    desk_idle(&hub);
    let reply = direct(
        &fake,
        id,
        "/usage-reset openai-codex/2 1 at 3s resume work:w-3",
    );
    schedule_id(&reply);
    hub.fixture("omp", "limit", Some("WORK_QUOTA"));
    hub.call(
        "lane",
        json!({"op":"send", "key":"w-3", "text":"WORK_QUOTA"}),
    )
    .unwrap();
    in_file(&hub, &file, "WORK_QUOTA");
    desk_idle(&hub);
    hub.fixture("omp", "limit", None);
    in_file(&hub, &file, CONTINUE);
    desk_idle(&hub);
    finished(&hub);
    assert!(hub.stop().success());
    assert_eq!(attempts(&hub), ["usage reset openai-codex/2"]);
    assert_eq!(prompts_with(&hub, &[CONTINUE]), 1);
}

#[test]
fn a_closed_run_cannot_authorize_a_reset_even_if_the_same_work_is_reopened() {
    for reopen in [false, true] {
        let fake = FakeDiscord::start();
        let (mut hub, _, id) = lane_thread_to_lead(&fake, "800000000000000198", "", "", None);
        desk_idle(&hub);
        let reply = direct(
            &fake,
            id,
            "/usage-reset openai-codex/2 1 at 1h resume work:w-3",
        );
        schedule_id(&reply);
        hub.call("lane", json!({"op":"stop", "key":"w-3"})).unwrap();
        if reopen {
            hub.call(
                "lane",
                json!({"op":"reopen", "key":"w-3", "note":"start a different run"}),
            )
            .unwrap();
            desk_idle(&hub);
        }
        restart_due(&mut hub);
        finished(&hub);
        assert!(hub.stop().success());
        assert_eq!(attempts(&hub), Vec::<String>::new());
        assert_eq!(prompts_with(&hub, &[CONTINUE]), 0);
    }
}

#[test]
fn overlapping_resets_run_one_at_a_time_in_due_order() {
    let fake = FakeDiscord::start();
    let mut hub = usage_reset_hub(&fake);
    let accounts = json!({"accounts":[
        {"provider":"openai-codex","credentialId":1,"accountId":"one","orgId":"one",
         "email":"one@example.invalid","availableCount":1,"redeemableCount":1},
        {"provider":"openai-codex","credentialId":2,"accountId":"two","orgId":"two",
         "email":"two@example.invalid","availableCount":1,"redeemableCount":1}
    ]});
    hub.fixture("omp", "reset-accounts.json", Some(&accounts.to_string()));
    hub.fixture("omp", "reset-hold", Some(""));
    let base = id_now(0);
    let later = direct(&fake, base, "/usage-reset codex/1 1 at 1810s");
    assert!(later.contains("openai-codex/1"), "{later}");
    let earlier = direct(&fake, base + 1, "/usage-reset codex/2 1 at 1800s");
    let first = schedule_id(&earlier);
    assert!(
        earlier.contains("one at a time") && earlier.contains("60s"),
        "{earlier}"
    );

    // Restart ten seconds into the first window, just as the second opens.
    assert!(hub.stop().success());
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let changed = db
        .execute(
            "UPDATE coord SET doc = json_set(doc, '$.due_ms', ?1 - CASE WHEN id = ?2 THEN 10000 ELSE 0 END) \
             WHERE kind = 'usage_reset'",
            rusqlite::params![jiff::Timestamp::now().as_millisecond(), first],
        )
        .unwrap();
    assert_eq!(changed, 2);
    hub.start();
    hub.until(WAIT, || (!attempts(&hub).is_empty()).then_some(()));
    let phase = |target| {
        db.query_row(
            "SELECT json_extract(doc, '$.phase') FROM coord \
             WHERE kind = 'usage_reset' AND json_extract(doc, '$.target') = ?1",
            [target],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(phase(ACCOUNT), "running");
    assert_eq!(phase("openai-codex/1"), "pending");
    assert_eq!(attempts(&hub), ["usage reset openai-codex/2"]);

    hub.fixture("omp", "reset-hold", None);
    finished(&hub);
    assert!(hub.stop().success());
    assert_eq!(
        attempts(&hub),
        ["usage reset openai-codex/2", "usage reset openai-codex/1"]
    );
}

#[test]
fn a_crash_during_redemption_never_starts_a_second_child() {
    let fake = FakeDiscord::start();
    let mut hub = usage_reset_hub(&fake);
    hub.fixture("omp", "reset-hold", Some(""));
    let reply = direct(&fake, id_now(1), "/usage-reset codex/2 1 at 1h");
    let id = schedule_id(&reply);
    restart_due(&mut hub);
    hub.until(WAIT, || (!attempts(&hub).is_empty()).then_some(()));
    hub.crash();
    hub.fixture("omp", "reset-hold", None);
    hub.start();
    finished(&hub);
    let events = hub.events();
    let outcome = events
        .iter()
        .find_map(|e| e["text"].as_str().filter(|s| s.contains(id)))
        .unwrap();
    assert!(outcome.contains("unconfirmed"), "{outcome}");
    assert_reset_notice(outcome);
    assert!(hub.stop().success());
    assert_eq!(attempts(&hub), ["usage reset openai-codex/2"]);
}

#[test]
fn recovering_a_confirmed_reset_only_replays_the_same_continuation() {
    let fake = FakeDiscord::start();
    let mut hub = relay_hub(&fake, &[], "");
    hub.start();
    ready(&hub);
    block_chat(&hub);
    let reply = direct(&fake, id_now(1), "/usage-reset codex/2 1 at 1h resume chat");
    let id = schedule_id(&reply);
    assert!(hub.stop().success());
    // Restore the two possible crash points around delivery: just after the
    // confirmation was recorded, then with the same inbox receipt already present.
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let confirmed: String = db.query_row(
        "SELECT json_set(doc, '$.phase', 'confirmed', '$.due_ms', ?1) FROM coord WHERE kind = 'usage_reset' AND id = ?2",
        rusqlite::params![jiff::Timestamp::now().as_millisecond(), id],
        |row| row.get(0),
    ).unwrap();
    for _ in 0..2 {
        db.execute(
            "INSERT OR REPLACE INTO coord (kind, id, version, at_ms, doc) VALUES ('usage_reset', ?1, 3, ?2, ?3)",
            rusqlite::params![id, jiff::Timestamp::now().as_millisecond(), confirmed],
        ).unwrap();
        hub.start();
        ready(&hub);
        finished(&hub);
        hub.until(WAIT, || (prompts_with(&hub, &[CONTINUE]) > 0).then_some(()));
        lead_idle(&hub);
        assert!(hub.stop().success());
    }
    assert_eq!(attempts(&hub), Vec::<String>::new());
    assert_eq!(prompts_with(&hub, &[CONTINUE]), 1);
}

#[test]
fn late_boot_and_an_unusable_coupon_both_leave_the_balance_alone() {
    let fake = FakeDiscord::start();
    let mut hub = usage_reset_hub(&fake);
    let first = direct(&fake, id_now(1), "/usage-reset codex/2 1 at 2h");
    let late = schedule_id(&first);
    let second = direct(&fake, id_now(2), "/usage-reset codex/1 1 at 2h");
    assert!(
        second.contains("reset-") && second.contains("openai-codex/1"),
        "{second}"
    );
    assert!(hub.stop().success());
    let db = rusqlite::Connection::open(hub.state().join("cataly.db")).unwrap();
    let changed = db.execute(
        "UPDATE coord SET doc = json_set(doc, '$.due_ms', ?1 - CASE WHEN id = ?2 THEN 120000 ELSE 0 END) WHERE kind = 'usage_reset'",
        rusqlite::params![jiff::Timestamp::now().as_millisecond(), late],
    ).unwrap();
    assert_eq!(changed, 2);
    drop(db);
    hub.start();
    finished(&hub);
    let events = hub.events();
    for reason in ["missed scheduled minute", "no verified usable reset"] {
        assert!(
            events
                .iter()
                .any(|e| e["text"].as_str().is_some_and(|s| s.contains(reason))),
            "{reason}"
        );
    }
    assert!(hub.stop().success());
    assert_eq!(attempts(&hub), Vec::<String>::new());
}

#[test]
fn a_lost_result_neither_resumes_nor_retries_after_restart() {
    let fake = FakeDiscord::start();
    let mut hub = relay_hub(&fake, &["reset-hold"], "");
    hub.start();
    ready(&hub);
    block_chat(&hub);
    let reply = direct(
        &fake,
        id_now(1),
        "/usage-reset openai-codex/2 1 at 2s resume chat",
    );
    schedule_id(&reply);
    hub.until(WAIT, || (!attempts(&hub).is_empty()).then_some(()));
    hub.fixture("omp", "reset-hold", None);
    finished(&hub);
    assert!(hub.stop().success());
    hub.start();
    ready(&hub);
    finished(&hub);
    assert!(hub.json(&["chat", "status", "--json"])["session"]["quota_blocked"].is_string());
    assert!(hub.stop().success());
    assert_eq!(attempts(&hub), ["usage reset openai-codex/2"]);
    assert_eq!(prompts_with(&hub, &[CONTINUE]), 0);
}
