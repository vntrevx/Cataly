//! Work promises cross three durable boundaries: receipt, report, answerable due event.

use std::collections::HashSet;

use rusqlite::{Connection, params};

use super::*;
use crate::jobs::event::field;

async fn bind(store: &Store, key: &str) {
    set(store, REQUEST, None, None, Some(key), Language::English)
        .await
        .unwrap();
}

fn lanes(dir: &std::path::Path, keys: &[&str]) -> Connection {
    let db = Connection::open(dir.join("cataly.db")).unwrap();
    for key in keys {
        db.execute(
            "INSERT INTO lanes (key,state,opened_ms,revision,record)
             VALUES (?1,'running',1,0,'{}')",
            [key],
        )
        .unwrap();
    }
    db
}

fn report(db: &Connection, key: &str, at: i64) {
    db.execute(
        "INSERT INTO reports (key,number,run_id,at_ms,kind,text,evidence,new_items,relay)
         VALUES (?1,1,'r',?2,'progress','ready','{}',0,'not posted')",
        params![key, at],
    )
    .unwrap();
}

#[tokio::test]
async fn four_promised_lanes_each_wake_once_with_their_own_answer_id() {
    let (store, jobs, dir, _stop) = held("promise-four");
    let db = lanes(&dir, &["ci", "ci-long", "pack_1", "ship", "other"]);
    for (source, key) in [
        ("13", "ci"),
        ("13~more", "ci-long"),
        ("13~third", "pack_1"),
        ("13~last", "ship"),
    ] {
        post(&store, source, "thread", "Started.", true).await;
        bind(&store, key).await;
    }
    let at = now_ms();
    db.execute(
        "UPDATE lanes SET state='closed', closed_ms=?1 WHERE key='ship'",
        [at],
    )
    .unwrap();
    assert_eq!(notices(&store).await.len(), 4);
    report(&db, "other", at);
    check(&store, &jobs, at).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1, "only ship has finished");
    report(&db, "ci", at);
    for (kind, key) in [
        (EventKind::WorkSubmitted, "ci-long"),
        (EventKind::WorkEnded, "pack_1"),
    ] {
        jobs.hub_event(Emit::new(kind, Severity::Info, true, key).with("lane", key))
            .await
            .unwrap();
    }
    check(&store, &jobs, now_ms()).await.unwrap();
    assert_eq!(
        due_events(&store).await.len(),
        4,
        "all triggers wake on the first check"
    );
    check(&store, &jobs, now_ms() + GRACE_MS).await.unwrap();
    let events = due_events(&store).await;
    assert_eq!(events.len(), 4, "{events:?}");
    let mut ids = HashSet::new();
    for event in events {
        assert!(event.urgent);
        let id = field(event.fields.as_deref(), "id").unwrap();
        assert!(
            ids.insert(id.clone()),
            "two lanes would share an outbox: {id}"
        );
        let since = id
            .strip_prefix("promise:")
            .unwrap()
            .split_once(':')
            .unwrap()
            .0
            .parse::<i64>()
            .unwrap();
        let named = store
            .read(move |r| {
                r.answer_occurrence(
                    EventKind::PromiseDue,
                    since,
                    None,
                    &id,
                    "discord:channel/13",
                )
            })
            .await
            .unwrap();
        assert_eq!(named.as_deref(), Some("thread"));
    }
    check(&store, &jobs, at + WATCH_MS).await.unwrap();
    assert!(kept(&store).await.is_empty());
    assert_eq!(due_events(&store).await.len(), 4);
}

#[tokio::test]
async fn only_an_ordinary_confirmed_reply_to_the_same_request_after_the_report_counts() {
    for (i, (source, room, posted, wakes)) in [
        ("13~more", "thread", true, false),
        ("14", "thread", true, true),
        ("13~more", "elsewhere", true, true),
        ("13~more", "thread", false, true),
        ("13~p0123456789ab", "thread", true, true),
        ("13~progress~000", "thread", true, true),
    ]
    .into_iter()
    .enumerate()
    {
        let (store, jobs, dir, _stop) = held(&format!("promise-result-{i}"));
        let db = lanes(&dir, &["ci", "other"]);
        post(&store, "13", "thread", "Waiting for other.", true).await;
        bind(&store, "ci").await;
        let at = kept(&store).await[0].anchor.at_ms;
        report(&db, "other", at);
        check(&store, &jobs, at).await.unwrap();
        assert_eq!(due_events(&store).await.len(), 0);
        report(&db, "ci", at);
        post(&store, source, room, "Done.", posted).await;
        check(&store, &jobs, at + GRACE_MS).await.unwrap();
        assert_eq!(due_events(&store).await.len(), usize::from(wakes));
    }
}

#[tokio::test]
async fn a_legacy_bound_watch_is_renewed_without_replacing_another_lane() {
    let (store, jobs, dir, _stop) = held("promise-upgrade");
    let db = lanes(&dir, &["ci", "lint"]);
    post(&store, "13", "thread", "Starting.", true).await;
    bind(&store, "ci").await;
    db.execute(
        "UPDATE coord SET id='when:discord:thread/channel/13', \
        doc=json_remove(doc,'$.watch.run') WHERE kind='promise'",
        [],
    )
    .unwrap();
    for (source, key) in [("13~another", "lint"), ("13~renew", "ci")] {
        post(&store, source, "thread", "Still running.", true).await;
        bind(&store, key).await;
    }
    assert_eq!(kept(&store).await.len(), 2);
    let at = now_ms();
    report(&db, "ci", at);
    check(&store, &jobs, at).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
    assert_eq!(kept(&store).await[0].work_key(), Some("lint"));
    end(&store, REQUEST).await.unwrap();
    report(&db, "lint", at);
    check(&store, &jobs, at).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
}

#[tokio::test]
async fn an_unbound_legacy_watch_still_reminds_once_without_guessing_a_lane() {
    let (store, jobs, dir, _stop) = held("promise-unbound");
    let db = lanes(&dir, &["ci"]);
    post(&store, "13", "thread", "Checking.", true).await;
    let anchor = store
        .read(|r| r.promise_anchor("discord", "channel", "13"))
        .await
        .unwrap()
        .unwrap();
    let at = anchor.at_ms;
    let mut legacy = serde_json::to_value(anchor).unwrap();
    legacy["said"] = serde_json::json!("Waiting on ci.");
    legacy["watch"] = serde_json::json!({
        "kind": "when", "key": null, "told": false,
        "find": {"words": ["ci"], "explicit": false, "seen": []}
    });
    store
        .coord(CoordWrite::Put {
            kind: PROMISE.into(),
            id: "when:discord:thread/channel/13@1".into(),
            doc: legacy.to_string(),
            expect: None,
        })
        .await
        .unwrap();
    report(&db, "ci", at);
    check(&store, &jobs, at).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 0);
    check(&store, &jobs, at + HOUR).await.unwrap();
    check(&store, &jobs, at + 2 * HOUR).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
    assert!(kept(&store).await.is_empty());
}

#[tokio::test]
async fn a_reopened_run_cannot_trigger_the_previous_runs_promise() {
    let (store, jobs, dir, _stop) = held("promise-generation");
    let db = lanes(&dir, &["ci"]);
    db.execute("UPDATE lanes SET record=json_object('run_id','first')", [])
        .unwrap();
    post(
        &store,
        "13",
        "thread",
        "I'll update you when ci reports.",
        true,
    )
    .await;
    bind(&store, "ci").await;
    let at = kept(&store).await[0].anchor.at_ms;
    report(&db, "ci", at);
    check(&store, &jobs, at).await.unwrap();
    assert!(
        due_events(&store).await.is_empty(),
        "report from another run"
    );
    db.execute(
        "UPDATE lanes SET record=json_object('run_id','next'), opened_ms=?1, \
         state='closed', closed_ms=?1+1",
        [at + 1],
    )
    .unwrap();
    db.execute("UPDATE reports SET run_id='next', at_ms=?1", [at + 1])
        .unwrap();
    check(&store, &jobs, at + 2).await.unwrap();
    assert!(due_events(&store).await.is_empty(), "replacement run");
    db.execute("UPDATE lanes SET state='running', closed_ms=NULL", [])
        .unwrap();
    post(
        &store,
        "13~renew",
        "thread",
        "I'll update you when ci reports.",
        true,
    )
    .await;
    bind(&store, "ci").await;
    let renewed = now_ms().max(at + 2);
    db.execute("UPDATE reports SET at_ms=?1", [renewed])
        .unwrap();
    check(&store, &jobs, renewed).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
}

#[tokio::test]
async fn a_same_room_post_on_another_request_does_not_keep_a_timed_promise() {
    let (store, jobs, _dir, _stop) = held("promise-time-origin");
    post(&store, "13", "thread", "I'll report in 30 minutes.", true).await;
    timed(&store).await.unwrap();
    post(&store, "14", "thread", "Done.", true).await;
    check(&store, &jobs, due(&kept(&store).await[0]))
        .await
        .unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
}
