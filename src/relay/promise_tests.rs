use super::*;
use crate::sys::fs::tests::Scratch;

#[path = "promise/upgrade_tests.rs"]
mod upgrade;
#[path = "promise/work_tests.rs"]
mod work;

const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;

const REQUEST: &str = "discord:channel/13";

async fn timed(store: &Store) -> Result<String, String> {
    set(store, REQUEST, Some("30m"), None, None, Language::Korean).await
}

// Register against real outbox confirmation receipts.

fn held(tag: &str) -> (Store, Jobs, Scratch, watch::Sender<bool>) {
    let (ctx, stop, dir) = crate::jobs::tests::ctx_with("", tag);
    (
        ctx.store.clone(),
        crate::jobs::tests::jobs_of(&ctx),
        dir,
        stop,
    )
}

async fn due_events(store: &Store) -> Vec<crate::store::EventRecord> {
    store
        .read(|r| r.events_after(0, 100))
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == EventKind::PromiseDue.name())
        .collect()
}

async fn kept(store: &Store) -> Vec<Kept> {
    store
        .read(|r| r.coord_all(PROMISE))
        .await
        .unwrap()
        .into_iter()
        .map(|d| serde_json::from_str(&d.body).unwrap())
        .collect()
}

async fn post(store: &Store, source: &str, to: &str, text: &str, confirm: bool) {
    let message = source.split('~').next().unwrap();
    store
        .relay(RelayWrite::Handed {
            relay: "discord".into(),
            room: "channel".into(),
            message: message.into(),
            seq: message.parse().unwrap(),
            target: crate::host::inbox::LEAD.into(),
            request_id: format!("discord:channel:{message}"),
            digest: "d".into(),
            words: None,
        })
        .await
        .unwrap();
    store
        .relay(RelayWrite::Outbox {
            recall: None,
            relay: "discord".into(),
            room: "channel".into(),
            source: source.into(),
            parts: vec![(format!("n{source}"), text.into(), false)],
            to: Some(to.into()),
            files: None,
        })
        .await
        .unwrap();
    if !confirm {
        return;
    }
    store
        .relay(RelayWrite::PartDone {
            relay: "discord".into(),
            room: "channel".into(),
            source: source.into(),
            idx: 0,
            remote: "m0".into(),
            linked: true,
        })
        .await
        .unwrap();
}

async fn notices(store: &Store) -> Vec<crate::store::promise::PromiseNotice> {
    store
        .read(|r| r.promise_notices("discord", 100))
        .await
        .unwrap()
}

fn due(p: &Kept) -> i64 {
    match p.watch {
        Schedule::By { at } | Schedule::Every { due: at, .. } => at + GRACE_MS,
        Schedule::When { .. } => panic!("not a time promise"),
    }
}

#[tokio::test]
async fn only_a_confirmed_post_in_the_promising_answers_destination_keeps_a_watch() {
    for (i, (to, confirmed, wakes)) in [
        ("thread-b", true, false),
        ("thread-b", false, true),
        ("thread-a", true, true),
        ("channel", true, true),
    ]
    .into_iter()
    .enumerate()
    {
        let (store, jobs, _dir, _stop) = held(&format!("promise-dest-{i}"));
        post(&store, "13", "thread-a", "Starting.", true).await;
        post(
            &store,
            "13~draft",
            "thread-b",
            "30분 뒤에 다시 볼게요.",
            true,
        )
        .await;
        timed(&store).await.unwrap();
        post(&store, "13~done", to, "Done.", confirmed).await;
        let all = kept(&store).await;
        assert_eq!(all.len(), 1);
        check(&store, &jobs, due(&all[0]) - 1).await.unwrap();
        assert_eq!(due_events(&store).await.len(), 0);
        check(&store, &jobs, due(&all[0])).await.unwrap();
        let events = due_events(&store).await;
        assert_eq!(
            events.len(),
            usize::from(wakes),
            "{to} confirmed={confirmed}"
        );
        if wakes {
            assert!(events[0].urgent);
            assert_eq!(
                crate::jobs::event::field(events[0].fields.as_deref(), "room").as_deref(),
                Some("thread-b")
            );
        }
        assert_eq!(kept(&store).await.len(), 0);
    }
}

#[tokio::test]
async fn only_explicit_registration_after_confirmation_watches_an_answer_once() {
    let (store, jobs, _dir, _stop) = held("promise-pending");
    let text = "I'll report in 30 minutes. Password: private.";
    post(&store, "13", "thread", text, false).await;
    assert!(timed(&store).await.is_err());
    post(&store, "13", "thread", text, true).await;
    check(&store, &jobs, now_ms()).await.unwrap();
    assert!(kept(&store).await.is_empty());
    assert_eq!(notices(&store).await.len(), 0);
    timed(&store).await.unwrap();
    timed(&store).await.unwrap();
    let all = kept(&store).await;
    assert_eq!(all.len(), 1);
    assert_eq!(due(&all[0]), all[0].anchor.at_ms + 30 * MIN + GRACE_MS);
    assert!(!all[0].said.contains("private"));
    assert_eq!(notices(&store).await.len(), 1);
    assert!(
        set(&store, REQUEST, None, Some("1h"), None, Language::English)
            .await
            .is_err()
    );
    check(&store, &jobs, due(&all[0])).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
    assert!(timed(&store).await.is_err());
    assert!(kept(&store).await.is_empty());
}

#[tokio::test]
async fn occurrence_progress_neither_registers_another_watch_nor_completes_a_one_off() {
    use crate::relay::pipeline::{occurrence_suffix, promise_outbox};

    for (id, pinned) in [("timer-1#1", false), ("promise:1:2:by:3", true)] {
        let (store, jobs, _dir, _stop) = held(&format!("promise-progress-{pinned}"));
        post(&store, "13", "thread", "I'll report.", true).await;
        timed(&store).await.unwrap();
        let deadline = due(&kept(&store).await[0]);
        let progress = occurrence_suffix(id, true);
        assert_eq!(promise_outbox(&progress), pinned);
        post(
            &store,
            &format!("13{progress}"),
            "thread",
            "Checking.",
            true,
        )
        .await;
        assert!(
            set(&store, REQUEST, None, Some("1h"), None, Language::English)
                .await
                .is_err()
        );
        check(&store, &jobs, deadline).await.unwrap();
        assert_eq!(due_events(&store).await.len(), 1);
        assert_eq!(notices(&store).await.len(), 1);

        let reply = occurrence_suffix(id, false);
        post(&store, &format!("13{reply}"), "thread", "Checked.", true).await;
        timed(&store).await.unwrap();
        assert_eq!(notices(&store).await.len(), 2);
    }
}

#[tokio::test]
async fn one_valid_schedule_is_required_and_an_absolute_time_is_not_shifted() {
    let (store, _, _dir, _stop) = held("promise-schedule");
    post(&store, "13", "thread", "Checking.", true).await;
    for (at, every, key) in [
        (None, None, None),
        (Some("1h"), Some("5m"), None),
        (Some("1h"), None, Some("ci")),
        (None, Some("1h"), Some("ci")),
        (Some("37h"), None, None),
        (Some("0s"), None, None),
        (None, Some("4m"), None),
        (None, Some("13h"), None),
        (None, None, Some("missing")),
    ] {
        assert!(
            set(&store, REQUEST, at, every, key, Language::English)
                .await
                .is_err()
        );
    }
    assert_eq!(notices(&store).await.len(), 0);
    let at = now_ms() + HOUR;
    let instant = Timestamp::from_millisecond(at).unwrap().to_string();
    set(
        &store,
        REQUEST,
        Some(&instant),
        None,
        None,
        Language::English,
    )
    .await
    .unwrap();
    assert_eq!(due(&kept(&store).await[0]), at + GRACE_MS);
}

#[tokio::test]
async fn an_expired_promise_is_not_the_timers_follow_up() {
    let (store, jobs, _dir, _stop) = held("promise-expired-timer");
    post(&store, "13", "origin-thread", "The work has started.", true).await;
    let mark = store.read(Reads::last_post_id).await.unwrap();
    post(
        &store,
        "13~promise",
        "other-thread",
        "I'll report in 30 minutes.",
        true,
    )
    .await;
    timed(&store).await.unwrap();
    check(&store, &jobs, due(&kept(&store).await[0]))
        .await
        .unwrap();
    assert_eq!(kept(&store).await.len(), 0);

    post(
        &store,
        "14",
        "origin-thread",
        "A different room's update.",
        true,
    )
    .await;
    let followed = || {
        timer_followed(
            &store,
            "discord".into(),
            "channel".into(),
            "13".into(),
            mark,
        )
    };
    assert!(!followed().await.unwrap());
    post(&store, "15", "other-thread", "The results are in.", true).await;
    assert!(followed().await.unwrap());
}

#[tokio::test]
async fn a_due_promise_keeps_an_old_request_answerable_after_the_watch_ends() {
    let (store, jobs, dir, _stop) = held("promise-retention");
    post(&store, "13", "thread", "The work has started.", true).await;
    post(&store, "14", "other", "The work has started.", true).await;
    for message in ["13", "14"] {
        store
            .relay(RelayWrite::Finish {
                relay: "discord".into(),
                room: "channel".into(),
                message: message.into(),
                state: Some("delivered".into()),
            })
            .await
            .unwrap();
    }
    store
        .relay(RelayWrite::Baseline {
            relay: "discord".into(),
            room: "channel".into(),
            position: 14,
            parent: None,
        })
        .await
        .unwrap();
    post(
        &store,
        "13~promise",
        "thread",
        "I'll report in 30 minutes.",
        true,
    )
    .await;
    timed(&store).await.unwrap();
    let watch = kept(&store).await.remove(0);

    // A recent follow-up made a promise on a request already just past its retention cutoff.
    let now = now_ms();
    let old = now - 7 * 24 * HOUR - 1;
    let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
    db.execute("UPDATE handoffs SET updated_ms = ?1", [old])
        .unwrap();
    db.execute(
        "UPDATE outbox_parts SET updated_ms = ?1 WHERE source IN ('13', '14')",
        [old],
    )
    .unwrap();
    store.maintain(now).await.unwrap();
    assert!(
        store
            .read(|r| r.handoff("discord", "channel", "14"))
            .await
            .unwrap()
            .is_none()
    );

    check(&store, &jobs, due(&watch)).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
    assert!(kept(&store).await.is_empty());
    store.maintain(now).await.unwrap();
    let (handoff, parts) = store
        .read(|r| {
            Ok((
                r.handoff("discord", "channel", "13")?,
                r.parts("discord", "channel", "13")?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(handoff.unwrap().answer, "posted");
    assert_eq!(parts[0].destination.as_deref(), Some("thread"));
}

#[tokio::test]
async fn a_promise_does_not_wake_for_a_deleted_request() {
    let (store, jobs, _dir, _stop) = held("promise-deleted");
    post(&store, "13", "thread", "I'll report in 30 minutes.", true).await;
    timed(&store).await.unwrap();
    let deadline = due(&kept(&store).await[0]);
    store
        .relay(RelayWrite::Answer {
            relay: "discord".into(),
            room: "channel".into(),
            message: "13".into(),
            answer: "dropped".into(),
        })
        .await
        .unwrap();
    check(&store, &jobs, deadline).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 0);
    assert_eq!(kept(&store).await.len(), 0);
}

#[tokio::test]
async fn damaged_repeats_do_not_block_replacement_stop_or_other_deadlines() {
    let (store, jobs, _dir, _stop) = held("promise-damaged");
    let damage = || {
        store.coord(CoordWrite::Put {
            kind: PROMISE.into(),
            id: repeat_id("discord", "channel"),
            doc: "{".into(),
            expect: None,
        })
    };
    post(&store, "13", "channel", "I'll report.", true).await;
    damage().await.unwrap();
    set(&store, REQUEST, None, Some("1h"), None, Language::English)
        .await
        .unwrap();
    assert_eq!(kept(&store).await.len(), 1);
    damage().await.unwrap();
    end(&store, REQUEST).await.unwrap();
    assert!(kept(&store).await.is_empty());
    assert_eq!(notices(&store).await.len(), 1);

    post(&store, "13~another", "channel", "A new deadline.", true).await;
    timed(&store).await.unwrap();
    let deadline = due(&kept(&store).await[0]);
    damage().await.unwrap();
    check(&store, &jobs, deadline).await.unwrap();
    assert!(kept(&store).await.is_empty());
    assert_eq!(due_events(&store).await.len(), 1);
    assert_eq!(notices(&store).await.len(), 2);
}

#[tokio::test]
async fn repeats_end_on_a_real_stop_or_two_missed_periods() {
    let (store, jobs, _dir, _stop) = held("promise-repeat");
    post(&store, "13", "channel", "1시간마다 보고 드릴게요.", true).await;
    set(&store, REQUEST, None, Some("1h"), None, Language::Korean)
        .await
        .unwrap();
    // Final wording alone does not stop the repeat. A reply to this request renews it.
    post(
        &store,
        "13~update",
        "channel",
        "This is the final update.",
        true,
    )
    .await;
    let first = due(&kept(&store).await[0]);
    check(&store, &jobs, first).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 0);
    // Another request in the same room must not postpone the next wake.
    let second = due(&kept(&store).await[0]);
    post(&store, "14", "channel", "Done.", true).await;
    check(&store, &jobs, second - 1).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 0);
    check(&store, &jobs, second).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
    let third = second + HOUR;
    check(&store, &jobs, third - 1).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
    assert_eq!(kept(&store).await.len(), 1);
    check(&store, &jobs, third).await.unwrap();
    let events = due_events(&store).await;
    let ids: Vec<_> = events
        .iter()
        .filter_map(|event| crate::jobs::event::field(event.fields.as_deref(), "id"))
        .collect();
    assert!(matches!(ids.as_slice(), [first, second] if first != second));
    assert_eq!(kept(&store).await.len(), 0);
    post(&store, "15", "channel", "I'll report every hour.", true).await;
    set(
        &store,
        "discord:channel/15",
        None,
        Some("1h"),
        None,
        Language::Korean,
    )
    .await
    .unwrap();
    assert!(end(&store, REQUEST).await.unwrap().starts_with('1'));
    assert!(kept(&store).await.is_empty());
    assert!(
        set(
            &store,
            "discord:channel/15",
            None,
            Some("1h"),
            None,
            Language::Korean
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn end_records_a_barrier_even_before_any_watch_exists() {
    let (store, _, _dir, _stop) = held("promise-end-pending");
    post(&store, "13", "thread", "I'll report in 30 minutes.", true).await;
    assert!(
        end(&store, "discord:channel/13")
            .await
            .unwrap()
            .starts_with('0')
    );
    assert!(
        set(
            &store,
            "[discord channel/13]",
            Some("30m"),
            None,
            None,
            Language::English
        )
        .await
        .is_err()
    );
    assert_eq!(kept(&store).await.len(), 0);
    assert_eq!(notices(&store).await.len(), 0);
    post(
        &store,
        "13~second",
        "thread",
        "I'll report in an hour.",
        true,
    )
    .await;
    timed(&store).await.unwrap();
    assert_eq!(kept(&store).await.len(), 1);
    end(&store, REQUEST).await.unwrap();
    assert!(timed(&store).await.is_err());
}
