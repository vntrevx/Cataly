//! Exercise the v20 trigger as the previous writer would, without calling the new `PartDone`.
use super::*;
use rusqlite::{Connection, params};

fn pending(db: &Connection) -> i64 {
    db.query_row(
        "SELECT COUNT(*) FROM posted_parts WHERE pending = 1",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn legacy_confirm(db: &Connection, source: &str, at: i64) {
    db.execute("UPDATE outbox_parts SET state = 'confirmed', updated_ms = ?2, remote = 'sent' WHERE source = ?1 AND idx = 0", params![source, at]).unwrap();
    db.execute("UPDATE handoffs SET answer = 'posted' WHERE message = ?1 AND NOT EXISTS (SELECT 1 FROM outbox_parts WHERE source = ?1 AND state = 'pending')",[source]).unwrap();
}

async fn drain(store: &Store) -> bool {
    legacy::drain(store, Language::Korean).await.unwrap()
}

#[tokio::test]
async fn downgrade_cannot_rediscover_new_prose_or_a_fired_work_promise() {
    let (store, jobs, dir, _stop) = held("promise-downgrade");
    let db = Connection::open(dir.join("cataly.db")).unwrap();
    db.execute(
        "INSERT INTO lanes (key,state,opened_ms,revision,record) VALUES ('ci','running',1,0,'{}')",
        [],
    )
    .unwrap();
    post(&store, "12", "thread", "I'll report in 30 minutes.", true).await;
    post(
        &store,
        "13",
        "thread",
        "I'll report when ci finishes.",
        true,
    )
    .await;
    set(&store, REQUEST, None, None, Some("ci"), Language::English)
        .await
        .unwrap();
    let notice = notices(&store).await.pop().unwrap();
    store
        .relay(RelayWrite::TakePromiseNotice {
            relay: "discord".into(),
            id: notice.id,
        })
        .await
        .unwrap();
    let at = now_ms();
    db.execute(
        "UPDATE lanes SET state='closed', closed_ms=?1 WHERE key='ci'",
        [at],
    )
    .unwrap();
    check(&store, &jobs, at).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
    assert_eq!(
        pending(&db),
        0,
        "there must be nothing for the old reader, even after firing"
    );
    assert!(!drain(&store).await);
    assert_eq!(notices(&store).await.len(), 0);
    assert!(kept(&store).await.is_empty());
}

#[tokio::test]
async fn upgrade_preserves_an_unread_deadline_and_rolls_back_a_failed_notice() {
    let (store, jobs, dir, _stop) = held("promise-upgrade");
    let db = Connection::open(dir.join("cataly.db")).unwrap();
    let at = now_ms() - HOUR;
    post(
        &store,
        "13",
        "thread",
        "30분 후에 다시 확인할게. Private: 12345",
        false,
    )
    .await;
    legacy_confirm(&db, "13", at);
    db.execute_batch("CREATE TRIGGER no_notice BEFORE INSERT ON promise_notices BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
    assert!(legacy::drain(&store, Language::Korean).await.is_err());
    assert_eq!(pending(&db), 1);
    assert!(kept(&store).await.is_empty());
    db.execute_batch("DROP TRIGGER no_notice").unwrap();
    post(
        &store,
        "14",
        "thread",
        "I won't report in 10 minutes.",
        false,
    )
    .await;
    legacy_confirm(&db, "14", at + MIN);
    assert!(!drain(&store).await);
    let watches = kept(&store).await;
    assert_eq!(watches.len(), 1);
    assert_eq!(due(&watches[0]), at + 30 * MIN + GRACE_MS);
    let queued = notices(&store).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].destination, "thread");
    assert!(!queued[0].text.contains("Private"));
    assert!(!watches[0].said.contains("12345"));
    let deadline = due(&watches[0]);
    check(&store, &jobs, deadline - 1).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 0);
    check(&store, &jobs, deadline).await.unwrap();
    assert!(!drain(&store).await);
    check(&store, &jobs, deadline + HOUR).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
    assert_eq!(notices(&store).await, queued);
    assert_eq!(pending(&db), 0);
}

#[tokio::test]
async fn an_inherited_multipart_turn_waits_for_confirmation_and_keeps_its_original_room() {
    let (store, _, dir, _stop) = held("promise-boundary");
    let db = Connection::open(dir.join("cataly.db")).unwrap();
    post(&store, "13", "thread", "I'll report in", false).await;
    db.execute("INSERT INTO outbox_parts (relay,room,source,idx,text,nonce,state,created_ms,updated_ms,destination) VALUES ('discord','channel','13',1,'30 minutes.','part2','pending',1,1,'thread')", []).unwrap();
    legacy_confirm(&db, "13", now_ms() - MIN);
    assert!(drain(&store).await);
    assert_eq!(notices(&store).await.len(), 0);
    store
        .relay(RelayWrite::PartDone {
            relay: "discord".into(),
            room: "channel".into(),
            source: "13".into(),
            idx: 1,
            remote: "second".into(),
            linked: false,
        })
        .await
        .unwrap();
    assert!(!drain(&store).await);
    let watches = kept(&store).await;
    let a = store
        .read(|r| r.promise_anchor("discord", "channel", "13"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(watches.len(), 1);
    assert_eq!(watches[0].anchor, a);
    assert_eq!(due(&watches[0]), a.at_ms + 30 * MIN + GRACE_MS);
    assert_eq!(pending(&db), 0);
}

#[tokio::test]
async fn old_repeat_stop_and_work_binding_survive_another_upgrade() {
    let (store, jobs, dir, _stop) = held("promise-reupgrade");
    let db = Connection::open(dir.join("cataly.db")).unwrap();
    db.execute(
        "INSERT INTO lanes (key,state,opened_ms,revision,record) VALUES \
         ('unrelated','running',1,0,'{'), ('ci','running',1,0,'{}')",
        [],
    )
    .unwrap();
    let at = now_ms() - MIN;
    for (source, text) in [
        ("13", "30분마다 한 줄씩 보고할게요."),
        ("14", "I'll report when ci finishes."),
    ] {
        post(&store, source, "thread", text, false).await;
        legacy_confirm(&db, source, at);
    }
    assert!(!drain(&store).await);
    assert_eq!(kept(&store).await.len(), 2);
    post(&store, "15", "thread", "This is the final update.", false).await;
    legacy_confirm(&db, "15", at + 1);
    assert!(!drain(&store).await);
    let remaining = kept(&store).await;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].work_key(), Some("ci"));
    db.execute(
        "UPDATE lanes SET state = 'closed', closed_ms = ?1",
        [at + 2],
    )
    .unwrap();
    check(&store, &jobs, at + HOUR).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
    assert_eq!(notices(&store).await.len(), 2);
    assert_eq!(pending(&db), 0);
}
