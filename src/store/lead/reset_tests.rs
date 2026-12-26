use super::*;
use crate::store::coord::{CoordDone, CoordWrite, USAGE_RESET};
use crate::store::{Store, relay::RelayWrite, tests::open_temp};

const TARGET: &str = "openai-codex/1";
const PENDING: &str = r#"{"phase":"pending"}"#;
const RUNNING: &str = r#"{"phase":"running"}"#;

async fn bind(store: &Store) -> ResetBinding {
    store
        .relay(RelayWrite::Bind {
            relay: "telegram".into(),
            account: "bot".into(),
            owner: "owner".into(),
        })
        .await
        .unwrap();
    store
        .read(|r| r.reset_binding("telegram"))
        .await
        .unwrap()
        .unwrap()
}

fn owner(message: &str) -> OwnerAdmission {
    OwnerAdmission {
        identity: format!("omp.reset:telegram:7/{message}"),
        admitted_ms: crate::sys::now_ms(),
    }
}

fn reserve(binding: &ResetBinding, message: &str, id: &str) -> LeadWrite {
    LeadWrite::ScheduleReset {
        source: ResetSource::Order {
            owner: owner(message),
            target: TARGET.into(),
        },
        binding: binding.clone(),
        id: id.into(),
        doc: PENDING.into(),
    }
}

fn begin(binding: &ResetBinding) -> LeadWrite {
    LeadWrite::ScheduleReset {
        binding: binding.clone(),
        id: "a".into(),
        source: ResetSource::Pending(PENDING.into()),
        doc: RUNNING.into(),
    }
}

async fn refused(store: &Store, write: LeadWrite) {
    assert!(matches!(
        store.lead(write).await.unwrap(),
        LeadDone::Refused(_)
    ));
}

#[tokio::test]
async fn scheduling_shares_immediate_and_rollback_claims() {
    let (store, _writer, _dir) = open_temp("reset-claims-shared");
    let binding = bind(&store).await;
    let direct = |message, target: &str| LeadWrite::ResetOnce {
        owner: owner(message),
        target: target.into(),
    };
    let legacy = |message| LeadWrite::OwnerOnce(owner(message));
    let schedule = |message, id| store.lead(reserve(&binding, message, id));
    assert_eq!(schedule("1", "a").await.unwrap(), LeadDone::Done);
    refused(&store, direct("1", TARGET)).await;
    refused(&store, legacy("1")).await;
    refused(&store, reserve(&binding, "1", "b")).await;
    assert_eq!(
        store.lead(direct("1", "openai-codex/2")).await.unwrap(),
        LeadDone::Done
    );

    assert_eq!(
        store.lead(direct("2", TARGET)).await.unwrap(),
        LeadDone::Done
    );
    refused(&store, reserve(&binding, "2", "b")).await;
    assert_eq!(store.lead(legacy("3")).await.unwrap(), LeadDone::Done);
    refused(&store, reserve(&binding, "3", "b")).await;
    // An ID collision must not consume a new owner's request or replace an existing job.
    refused(&store, reserve(&binding, "4", "a")).await;
    assert_eq!(schedule("4", "b").await.unwrap(), LeadDone::Done);
}

#[tokio::test]
async fn reservation_and_claim_require_the_original_binding() {
    let (store, _writer, _dir) = open_temp("reset-stale-binding");
    let binding = bind(&store).await;
    let submit = |message, id| store.lead(reserve(&binding, message, id));
    assert_eq!(submit("1", "a").await.unwrap(), LeadDone::Done);
    for stale in [
        ResetBinding {
            created_ms: binding.created_ms - 1,
            ..binding.clone()
        },
        ResetBinding {
            owner: "other".into(),
            ..binding.clone()
        },
        ResetBinding {
            account: "other".into(),
            ..binding.clone()
        },
        ResetBinding {
            relay: "missing".into(),
            ..binding.clone()
        },
    ] {
        refused(&store, reserve(&stale, "2", "b")).await;
        refused(&store, begin(&stale)).await;
    }
    assert_eq!(submit("2", "b").await.unwrap(), LeadDone::Done);
    assert_eq!(store.lead(begin(&binding)).await.unwrap(), LeadDone::Done);
}

#[tokio::test]
async fn cancellation_and_concurrent_claims_have_one_winner() {
    let (store, _writer, _dir) = open_temp("reset-claim-cancel");
    let binding = bind(&store).await;
    store.lead(reserve(&binding, "1", "a")).await.unwrap();
    let cancel = CoordWrite::Swap {
        kind: USAGE_RESET.into(),
        id: "a".into(),
        old: PENDING.into(),
        doc: None,
    };
    let (first, second, cancelled) = tokio::join!(
        store.lead(begin(&binding)),
        store.lead(begin(&binding)),
        store.coord(cancel),
    );
    let saved = store.read(|r| r.coord(USAGE_RESET, "a")).await.unwrap();
    match (first.unwrap(), second.unwrap(), cancelled.unwrap()) {
        (LeadDone::Done, LeadDone::Refused(_), CoordDone::Moved)
        | (LeadDone::Refused(_), LeadDone::Done, CoordDone::Moved) => {
            assert_eq!(saved.unwrap().body, RUNNING);
        }
        (LeadDone::Refused(_), LeadDone::Refused(_), CoordDone::Done) => assert!(saved.is_none()),
        other => panic!("expected one winner, got {other:?}"),
    }
    refused(&store, begin(&binding)).await;
    refused(&store, reserve(&binding, "1", "b")).await;
}

#[tokio::test]
async fn a_failed_schedule_insert_rolls_back_the_claim() {
    let (store, _writer, dir) = open_temp("reset-insert-failure");
    let binding = bind(&store).await;
    let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_reset BEFORE INSERT ON coord
         BEGIN SELECT RAISE(ABORT, 'forced schedule failure'); END;",
    )
    .unwrap();
    let submit = || store.lead(reserve(&binding, "1", "a"));
    let error = submit().await.unwrap_err();
    assert!(error.to_string().contains("forced schedule failure"));
    db.execute_batch("DROP TRIGGER fail_reset").unwrap();
    assert_eq!(submit().await.unwrap(), LeadDone::Done);
}
