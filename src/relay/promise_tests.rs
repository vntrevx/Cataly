use super::*;
use crate::store::coord::CoordWrite;
use crate::store::relay::RelayWrite;
use crate::sys::fs::tests::{Scratch, make_executable};

const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;

/// 2026-12-10 20:00 at +09:00.
fn now() -> i64 {
    at("2026-12-10T20:00:00+09:00")
}

fn zone() -> TimeZone {
    TimeZone::fixed(jiff::tz::offset(9))
}

fn at(text: &str) -> i64 {
    text.parse::<Timestamp>().unwrap().as_millisecond()
}

fn kinds(text: &str) -> Vec<Kind> {
    read(text, now(), &zone())
        .into_iter()
        .map(|p| p.kind)
        .collect()
}

#[test]
fn the_patterns_compile() {
    assert!(PATTERNS.is_ok(), "{:?}", PATTERNS.as_ref().err());
}

/// The answer that left the owner waiting: a check at a time and a word when work ends, both kept.
#[test]
fn a_time_and_an_end_in_one_answer_are_both_promises() {
    assert_eq!(
        kinds("22:25에 직접 확인하고, 그 전에 끝나면 바로 알려 줄게."),
        [Kind::By(at("2026-12-10T22:25:00+09:00")), Kind::When]
    );
    assert_eq!(
        kinds("I'll check it myself at 22:25, and if it finishes before then I'll let you know."),
        [Kind::By(at("2026-12-10T22:25:00+09:00")), Kind::When]
    );
}

#[test]
fn times_of_day_are_read_in_both_languages() {
    let cases = [
        ("오후 3시에 다시 볼게요.", "2026-12-11T15:00:00+09:00"),
        ("10시 반에 결과 올려 드릴게요.", "2026-12-10T22:30:00+09:00"),
        ("내일 9시에 보고하겠습니다.", "2026-12-11T09:00:00+09:00"),
        (
            "밤 11시 20분에 확인해서 알려 줄게",
            "2026-12-10T23:20:00+09:00",
        ),
        ("23:40까지 정리해서 올릴게요", "2026-12-10T23:40:00+09:00"),
        ("I'll check again at 22:25.", "2026-12-10T22:25:00+09:00"),
        ("I will report back by 10pm.", "2026-12-10T22:00:00+09:00"),
        (
            "I'll post an update around 9:30 tonight.",
            "2026-12-10T21:30:00+09:00",
        ),
        (
            "I'll get back to you at 9 tomorrow.",
            "2026-12-11T09:00:00+09:00",
        ),
        (
            "Will check at 7 a.m. and report.",
            "2026-12-11T07:00:00+09:00",
        ),
    ];
    for (text, due) in cases {
        assert_eq!(kinds(text), [Kind::By(at(due))], "{text}");
    }
}

#[test]
fn delays_count_from_the_answer() {
    let cases = [
        ("30분 후에 다시 확인할게.", 30 * MIN),
        ("약 1시간 뒤에 알려 드릴게요.", HOUR),
        ("한 시간 반 뒤에 보고할게요.", 90 * MIN),
        ("20분 안에 올릴게", 20 * MIN),
        ("2시간 정도 후에 결과 공유하겠습니다.", 2 * HOUR),
        ("I'll get back to you in 30 minutes.", 30 * MIN),
        ("I will check again in about an hour.", HOUR),
        ("I'll post the numbers within 15 mins.", 15 * MIN),
        ("I'll report in half an hour.", 30 * MIN),
    ];
    for (text, delay) in cases {
        assert_eq!(kinds(text), [Kind::By(now() + delay)], "{text}");
    }
}

#[test]
fn repeats_are_read_in_both_languages() {
    let cases = [
        ("30분마다 한 줄씩 보고할게요.", 30 * MIN),
        ("1시간마다 진행 상황 올릴게", HOUR),
        ("매시간 확인하겠습니다.", HOUR),
        ("2시간 간격으로 알려 드릴게요.", 2 * HOUR),
        ("I'll post an update every hour.", HOUR),
        ("I will report every 30 minutes until it is done.", 30 * MIN),
        ("I'll send an hourly update.", HOUR),
    ];
    for (text, period) in cases {
        assert_eq!(kinds(text), [Kind::Every(period)], "{text}");
    }
}

#[test]
fn a_word_when_work_ends_is_read_in_both_languages() {
    for text in [
        "끝나면 바로 알려 줄게.",
        "결과 나오는 대로 올릴게요.",
        "완료되자마자 보고하겠습니다.",
        "CI 통과하면 말씀드릴게요.",
        "I'll let you know when it finishes.",
        "Once the run is done, I'll post the numbers.",
        "I will report as soon as CI passes.",
        "If it ends early I'll tell you.",
    ] {
        assert_eq!(kinds(text), [Kind::When], "{text}");
    }
}

/// A time told in the past, an estimate with no word of the speaker's own, or a time a promise
/// does not go with is no promise.
#[test]
fn past_times_and_estimates_promise_nothing() {
    for text in [
        "22:25에 확인했어요.",
        "21:15에 끝났습니다.",
        "학습은 23:00 종료 예정입니다.",
        "ETA 23:00",
        "어제 3시에 보고했습니다.",
        "1시간 동안 돌렸어요.",
        "The job finished at 21:15.",
        "Training ETA is 23:00.",
        "I checked at 9:30 and it was fine.",
        "The run is expected to end in 40 minutes.",
        "알게 되면 좋겠네요.",
        "It runs every hour on its own.",
        "version 2.10 is out",
    ] {
        assert_eq!(kinds(text), [], "{text}: {:?}", kinds(text));
    }
}

#[test]
fn a_past_clause_beside_a_promise_leaves_the_promise() {
    assert_eq!(
        kinds("21:15에 끝났고 22:00에 로그를 다시 볼게요."),
        [Kind::By(at("2026-12-10T22:00:00+09:00"))]
    );
    assert_eq!(
        kinds("The run ended at 21:15; I'll check the logs again at 22:00."),
        [Kind::By(at("2026-12-10T22:00:00+09:00"))]
    );
}

#[test]
fn every_time_is_kept_and_the_shortest_repeat_wins() {
    assert_eq!(
        kinds("23시에 볼게요. 그 전에 30분 뒤에 한 번 확인할게요."),
        [
            Kind::By(now() + 30 * MIN),
            Kind::By(at("2026-12-10T23:00:00+09:00"))
        ]
    );
    assert_eq!(
        kinds("학습 끝나는 00:20쯤과 결과판 나오는 02:10쯤에 각각 알려 줄게."),
        [
            Kind::By(at("2026-12-11T00:20:00+09:00")),
            Kind::By(at("2026-12-11T02:10:00+09:00")),
        ]
    );
    assert_eq!(
        kinds("I'll update every hour.\nIf it is busy I'll update every 30 minutes."),
        [Kind::Every(30 * MIN)]
    );
}

/// What is checked may be told in the past (`끝났는지`, `whether it finished`); the check is still
/// promised for its time.
#[test]
fn an_indirect_question_keeps_the_time() {
    let cases = [
        (
            "22:25에 끝났는지 확인하고 알려 줄게.",
            "2026-12-10T22:25:00+09:00",
        ),
        (
            "30분 뒤에 결과가 나왔는지 확인할게요.",
            "2026-12-10T20:30:00+09:00",
        ),
        ("23시에 다 됐는지 볼게요.", "2026-12-10T23:00:00+09:00"),
        (
            "21:30에 학습이 돌기 시작했는지 직접 볼게",
            "2026-12-10T21:30:00+09:00",
        ),
        (
            "I'll check at 22:25 whether the run finished and let you know.",
            "2026-12-10T22:25:00+09:00",
        ),
    ];
    for (text, due) in cases {
        assert_eq!(kinds(text)[0], Kind::By(at(due)), "{text}");
    }
}

#[test]
fn night_hours_are_read_after_midnight() {
    let late = at("2026-12-10T23:00:00+09:00");
    let read_at = |text: &str| {
        read(text, late, &zone())
            .into_iter()
            .map(|p| p.kind)
            .collect::<Vec<_>>()
    };
    for (text, due) in [
        ("밤 1시에 확인하고 알려 줄게.", "2026-12-11T01:00:00+09:00"),
        ("밤 12시 반에 볼게요.", "2026-12-11T00:30:00+09:00"),
        ("I'll check tonight at 12:30.", "2026-12-11T00:30:00+09:00"),
        ("밤 11시 반에 볼게요.", "2026-12-10T23:30:00+09:00"),
    ] {
        assert_eq!(read_at(text), [Kind::By(at(due))], "{text}");
    }
}

/// A repeat that describes something else, a negation, a start time or a duration promises
/// nothing.
#[test]
fn look_alikes_promise_nothing() {
    for text in [
        "10분마다 갱신되는 현황 파일로 바로 답할게.",
        "The dashboard refreshes every 5 minutes, I'll keep it open.",
        "10시까지는 기다리지 않을게요.",
        "빌드는 오래 걸릴 거야.",
        "결과는 내일 나올 예정입니다.",
        "40분 안팎이면 될 거예요.",
        "17:26부터 다듬는 중이고 계속 할게.",
        "I won't check again at 22:00.",
        "I'll fix 2, 3 and 4 by 2, then rest.",
    ] {
        assert_eq!(kinds(text), [], "{text}");
    }
}

#[test]
fn the_end_of_a_repeat_is_read_and_starts_nothing() {
    for text in [
        "보고는 여기서 그만할게요.",
        "이제 1시간마다 하던 보고는 그만할게요.",
        "이번이 마지막 보고입니다.",
        "더 이상 보고하지 않을게요.",
        "This is the final update.",
        "OK, no more hourly updates.",
        "I'll stop the hourly updates now.",
    ] {
        assert!(stops(text), "{text}");
        assert_eq!(kinds(text), [], "{text}");
    }
    for text in [
        "30분마다 보고할게요.",
        "마지막 보고 시각: 21:10",
        "Since my last update nothing changed.",
        "보고서 작성을 마칠게요.",
    ] {
        assert!(!stops(text), "{text}");
    }
}

#[test]
fn candidates_are_wider_than_promises() {
    let found =
        candidates("학습은 23:00 종료 예정입니다.\n아무 시각 없는 줄.\n결과는 끝나면 공유.");
    assert_eq!(
        found,
        ["학습은 23:00 종료 예정입니다.", "결과는 끝나면 공유."]
    );
}

#[test]
fn the_model_adds_and_never_takes_away() {
    let by = |t| Promise {
        kind: Kind::By(t),
        said: String::new(),
    };
    let every = |t| Promise {
        kind: Kind::Every(t),
        said: String::new(),
    };
    let when = Promise {
        kind: Kind::When,
        said: String::new(),
    };
    // A time, a repeat or an end the rules lack is added; what the rules have is never replaced.
    assert_eq!(added(&[by(5)], vec![]), []);
    assert_eq!(added(&[], vec![by(5)]), [by(5)]);
    assert_eq!(
        added(&[by(5)], vec![by(3), when.clone()]),
        [by(3), when.clone()]
    );
    assert_eq!(added(&[by(5), when.clone()], vec![by(5), when]), []);
    assert_eq!(added(&[every(30)], vec![every(10)]), [every(10)]);
    assert_eq!(added(&[every(10)], vec![every(30)]), []);
}

#[test]
fn the_model_reply_is_checked() {
    let sentences = vec!["a".to_string(), "b".to_string()];
    let reply = r#"Sure. {"promises": [
        {"sentence": 1, "kind": "by", "at": "2026-12-10T22:00:00+09:00"},
        {"sentence": 2, "kind": "every", "every_minutes": 30},
        {"sentence": 3, "kind": "when"},
        {"sentence": 1, "kind": "by", "at": "2026-12-10T19:00:00+09:00"},
        {"sentence": 2, "kind": "every", "every_minutes": 1},
        {"sentence": 2, "kind": "soon"}
    ]}"#;
    let read = judged(reply, &sentences, now()).unwrap();
    assert_eq!(
        read.iter().map(|p| p.kind).collect::<Vec<_>>(),
        [
            Kind::By(at("2026-12-10T22:00:00+09:00")),
            Kind::Every(30 * MIN)
        ]
    );
    assert!(judged("no json here", &sentences, now()).is_err());
}

#[test]
fn a_work_session_is_named_only_as_a_word() {
    assert!(names("i'll report when ci finishes", "ci"));
    assert!(names("w2 is done. next", "w2"));
    assert!(!names("i'll send the decision when it finishes", "ci"));
    assert!(!names("see w2-extra", "w2"));
}

// The watch, end to end against the store and the job engine.

type Held = (Store, Jobs, Scratch, tokio::sync::watch::Sender<bool>);

fn held(tag: &str) -> Held {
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

/// The promises kept, ended repeats left out.
async fn kept(store: &Store) -> Vec<Kept> {
    store
        .read(|r| r.coord_all(PROMISE))
        .await
        .unwrap()
        .into_iter()
        .filter_map(|d| serde_json::from_str::<Kept>(&d.body).ok())
        .filter(|k| !k.ended)
        .collect()
}

/// Moves every kept promise `by` earlier, as if it was made that long ago.
async fn age(store: &Store, by: i64) {
    for doc in store.read(|r| r.coord_all(PROMISE)).await.unwrap() {
        let mut k: Kept = serde_json::from_str(&doc.body).unwrap();
        k.set_ms -= by;
        k.due_ms -= by;
        store
            .coord(CoordWrite::Put {
                kind: PROMISE.into(),
                id: doc.id,
                doc: serde_json::to_string(&k).unwrap(),
                expect: None,
            })
            .await
            .unwrap();
    }
}

/// One part of Cataly's answer stored for posting, under `source`, going to `to`.
async fn post(store: &Store, room: &str, source: &str, to: Option<&str>) {
    store
        .relay(RelayWrite::Outbox {
            relay: "discord".into(),
            room: room.into(),
            source: source.into(),
            parts: vec![("n".into(), "said".into())],
            to: to.map(str::to_string),
            files: None,
        })
        .await
        .unwrap();
}

/// Cataly's answer `text` to `message` in room `c`, stored (into `to`, else the room) and read.
async fn answer(store: &Store, message: &str, text: &str, to: Option<&str>) {
    post(store, "c", message, Some(to.unwrap_or("c"))).await;
    assert!(
        note(store, "discord", "c", message, text, None)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_time_kept_is_quiet_and_a_time_missed_wakes_cataly() {
    let (store, jobs, _dir, _stop) = held("promise-by");
    answer(&store, "13", "I'll check again in 30 minutes.", None).await;
    let promise = kept(&store).await.remove(0);
    assert_eq!(promise.kind, "by");
    let due = promise.due_ms;
    check(&store, &jobs, due + GRACE_MS - 1).await;
    assert_eq!(due_events(&store).await.len(), 0);
    check(&store, &jobs, due + GRACE_MS).await;
    let told = due_events(&store).await;
    assert_eq!(told.len(), 1);
    assert!(told[0].urgent);
    assert!(told[0].text.contains("discord:c/13"), "{}", told[0].text);
    assert_eq!(kept(&store).await.len(), 0);
}

/// A follow-up counts near the time promised and where the owner reads the answer: in the thread
/// the promising answer went to, or its room; never one posted long before, or elsewhere.
#[tokio::test]
async fn a_time_is_kept_only_near_it_and_where_the_owner_reads() {
    // (what is posted after the promise, how long before the time it is posted, told)
    let cases = [
        (("13~early", Some("thread")), 25 * MIN, true),
        (("13~elsewhere", Some("elsewhere")), 5 * MIN, true),
        (("13~near", Some("thread")), 5 * MIN, false),
        (("99", Some("thread")), 5 * MIN, false),
        (("98", Some("c")), 5 * MIN, false),
    ];
    for (n, ((source, to), before, told)) in cases.into_iter().enumerate() {
        let (store, jobs, _dir, _stop) = held(&format!("promise-by-where-{n}"));
        answer(&store, "13", "30분 뒤에 다시 볼게요.", Some("thread")).await;
        // The promise was made so long ago that its time is `before` from now.
        age(&store, 30 * MIN - before).await;
        post(&store, "c", source, to).await;
        let due = kept(&store).await[0].due_ms;
        check(&store, &jobs, due + GRACE_MS).await;
        assert_eq!(
            due_events(&store).await.len(),
            usize::from(told),
            "{source}"
        );
    }
}

#[tokio::test]
async fn a_repeat_is_watched_each_period_until_it_ends() {
    let (store, jobs, _dir, _stop) = held("promise-every");
    answer(&store, "13", "30분마다 한 줄씩 보고할게요.", None).await;
    let first = kept(&store).await.remove(0);
    assert_eq!(first.kind, "every");
    // Posted in time: moved on to a period after that post, no event.
    post(&store, "c", "13~a", Some("c")).await;
    check(&store, &jobs, first.due_ms + GRACE_MS).await;
    assert_eq!(due_events(&store).await.len(), 0);
    let moved = kept(&store).await.remove(0);
    assert!(moved.mark > first.mark, "{moved:?}");
    // Nothing posted in the next period: Cataly is told, and the watch goes on.
    let late = moved.due_ms + GRACE_MS;
    check(&store, &jobs, late).await;
    assert_eq!(due_events(&store).await.len(), 1);
    assert_eq!(kept(&store).await[0].due_ms, late + 30 * MIN);
    // A second missed period in a row ends the watch, saying so.
    check(&store, &jobs, late + 30 * MIN + GRACE_MS).await;
    let told = due_events(&store).await;
    assert_eq!(told.len(), 2);
    assert!(
        told[1].text.contains("no longer watched"),
        "{}",
        told[1].text
    );
    assert_eq!(kept(&store).await.len(), 0);
}

#[tokio::test]
async fn a_repeat_ends_by_word_by_op_or_after_a_day() {
    let (store, jobs, _dir, _stop) = held("promise-every-end");
    answer(&store, "13", "30분마다 한 줄씩 보고할게요.", None).await;
    answer(&store, "14", "이번이 마지막 보고입니다.", None).await;
    assert_eq!(kept(&store).await.len(), 0);
    answer(&store, "15", "I'll post an update every hour.", None).await;
    assert_eq!(kept(&store).await.len(), 1);
    let said = end(&store, "discord:c/15").await.unwrap();
    assert!(said.contains("1 watched"), "{said}");
    assert_eq!(kept(&store).await.len(), 0);
    answer(&store, "16", "I'll post an update every hour.", None).await;
    let set = kept(&store).await[0].set_ms;
    check(&store, &jobs, set + WATCH_MS).await;
    assert_eq!(kept(&store).await.len(), 0);
    assert_eq!(due_events(&store).await.len(), 0);
    // The marks of ended repeats go after a while.
    check(&store, &jobs, now_ms() + ENDED_KEEP_MS).await;
    assert_eq!(store.read(|r| r.coord_all(PROMISE)).await.unwrap().len(), 0);
}

fn add_lane(dir: &Scratch, key: &str, thread: &str) {
    let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
    db.execute(
        "INSERT INTO lanes (key, state, thread, opened_ms, revision, record) \
         VALUES (?1, 'running', ?2, 1, 0, '{}')",
        rusqlite::params![key, thread],
    )
    .unwrap();
}

/// Records the work session's `kind` event, and returns when it was.
async fn work_event(jobs: &Jobs, dir: &Scratch, kind: EventKind, key: &str) -> i64 {
    jobs.hub_event(Emit::new(kind, Severity::Info, true, key))
        .await
        .unwrap();
    let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
    db.query_row(
        "SELECT MAX(at_ms) FROM events WHERE subject = ?1",
        [key],
        |r| r.get(0),
    )
    .unwrap()
}

#[tokio::test]
async fn work_ending_with_nothing_said_wakes_cataly() {
    let (store, jobs, dir, _stop) = held("promise-when");
    add_lane(&dir, "w1", "discord:c");
    answer(&store, "13", "끝나면 바로 알려 줄게.", None).await;
    let set = kept(&store).await[0].set_ms;
    // Nothing ended yet: it waits, and finds the room's work session.
    check(&store, &jobs, set + 2 * HOUR).await;
    assert_eq!(due_events(&store).await.len(), 0);
    assert_eq!(kept(&store).await[0].key.as_deref(), Some("w1"));
    let ended = work_event(&jobs, &dir, EventKind::WorkEnded, "w1").await;
    check(&store, &jobs, ended + GRACE_MS - 1).await;
    assert_eq!(due_events(&store).await.len(), 0);
    check(&store, &jobs, ended + GRACE_MS).await;
    let told = due_events(&store).await;
    assert_eq!(told.len(), 1);
    assert!(told[0].text.contains("w1 ended"), "{}", told[0].text);
    assert_eq!(kept(&store).await.len(), 0);
}

#[tokio::test]
async fn work_ending_with_a_word_in_the_room_is_quiet() {
    let (store, jobs, dir, _stop) = held("promise-when-kept");
    add_lane(&dir, "w2", "discord:other");
    // The answer names the work session; it runs in another thread.
    answer(&store, "13", "I'll let you know when w2 finishes.", None).await;
    assert_eq!(kept(&store).await[0].key.as_deref(), Some("w2"));
    // The result is posted, then the work session is submitted a moment later.
    post(&store, "c", "13~done", Some("c")).await;
    let ended = work_event(&jobs, &dir, EventKind::WorkSubmitted, "w2").await;
    check(&store, &jobs, ended + GRACE_MS).await;
    assert_eq!(due_events(&store).await.len(), 0);
    assert_eq!(kept(&store).await.len(), 0);
}

/// With no work session to follow, Cataly is asked once after an hour, and the promise is watched
/// on: a work session found later still ends it.
#[tokio::test]
async fn a_word_when_work_ends_with_no_work_session_is_watched_on() {
    let (store, jobs, dir, _stop) = held("promise-when-none");
    answer(&store, "13", "결과 나오는 대로 올릴게요.", None).await;
    let set = kept(&store).await[0].set_ms;
    check(&store, &jobs, set + UNKNOWN_WAIT_MS - 1).await;
    assert_eq!(due_events(&store).await.len(), 0);
    check(&store, &jobs, set + UNKNOWN_WAIT_MS).await;
    assert_eq!(due_events(&store).await.len(), 1);
    check(&store, &jobs, set + UNKNOWN_WAIT_MS + MIN).await;
    assert_eq!(due_events(&store).await.len(), 1);
    add_lane(&dir, "w3", "discord:c");
    let ended = work_event(&jobs, &dir, EventKind::WorkEnded, "w3").await;
    check(&store, &jobs, ended + GRACE_MS).await;
    let told = due_events(&store).await;
    assert_eq!(told.len(), 2);
    assert!(told[1].text.contains("w3 ended"), "{}", told[1].text);
}

#[tokio::test]
async fn a_newer_repeat_in_the_room_replaces_the_older_and_damage_is_dropped() {
    let (store, jobs, _dir, _stop) = held("promise-replace");
    answer(&store, "13", "1시간마다 보고할게요.", None).await;
    answer(&store, "14", "30분마다 보고할게요.", None).await;
    let all = kept(&store).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].period_ms, Some(30 * MIN));
    assert_eq!(all[0].message, "14");
    store
        .coord(CoordWrite::Put {
            kind: PROMISE.into(),
            id: "x".into(),
            doc: "{}".into(),
            expect: None,
        })
        .await
        .unwrap();
    check(&store, &jobs, now_ms()).await;
    assert_eq!(store.read(|r| r.coord_all(PROMISE)).await.unwrap().len(), 1);
    assert_eq!(due_events(&store).await.len(), 0);
}

#[tokio::test]
async fn a_secret_in_an_answer_is_masked_before_it_is_kept() {
    let (store, _jobs, _dir, _stop) = held("promise-secret");
    let token = "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789ABCD";
    answer(
        &store,
        "13",
        &format!("I'll rotate {token} and check again in 30 minutes."),
        None,
    )
    .await;
    let said = &kept(&store).await[0].said;
    assert!(!said.contains(token), "{said}");
}

/// A fake OMP for the model: writes its arguments and the attached prompt file, then prints
/// `reply` and exits with `code`.
fn fake_omp(dir: &Scratch, reply: &str, code: i32) -> std::path::PathBuf {
    let exe = dir.join("omp-fake");
    std::fs::write(
        &exe,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{args}'\nfor a in \"$@\"; do case \"$a\" in @*) cat \"${{a#@}}\" > '{prompt}';; esac; done\ncat <<'EOF'\n{reply}\nEOF\nexit {code}\n",
            args = dir.join("args").display(),
            prompt = dir.join("prompt").display(),
        ),
    )
    .unwrap();
    make_executable(&exe);
    exe
}

fn judge(dir: &Scratch, exe: std::path::PathBuf) -> Judge {
    Judge {
        exe,
        model: "provider/judge".into(),
        env: Vec::new(),
        dir: dir.join("judge"),
        timeout: std::time::Duration::from_secs(20),
    }
}

#[tokio::test]
async fn the_model_adds_a_promise_the_rules_missed() {
    let (store, _jobs, dir, _stop) = held("promise-judge");
    let soon = Timestamp::from_millisecond(now_ms() + 2 * HOUR).unwrap();
    let reply = format!(r#"{{"promises": [{{"sentence": 1, "kind": "by", "at": "{soon}"}}]}}"#);
    let exe = fake_omp(&dir, &reply, 0);
    // No first-person word: the rules let it pass, the model reads a promise.
    let text = "결과 공유는 23:50 전후로.";
    post(&store, "c", "13", Some("c")).await;
    let task = note(&store, "discord", "c", "13", text, Some(judge(&dir, exe)))
        .await
        .unwrap()
        .unwrap();
    task.await.unwrap();
    let all = kept(&store).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].due_ms, soon.as_millisecond());
    let args = std::fs::read_to_string(dir.join("args")).unwrap();
    for flag in ["-p", "--no-session", "--no-tools", "--model=provider/judge"] {
        assert!(args.lines().any(|l| l == flag), "{flag}: {args}");
    }
    // The overlay that pins no saved-reset redemption, and the sentences only in the file.
    assert!(args.lines().any(|l| l.starts_with("--config=")), "{args}");
    assert!(!args.contains("23:50"), "{args}");
    let prompt = std::fs::read_to_string(dir.join("prompt")).unwrap();
    assert!(
        prompt.contains(r#"1. "결과 공유는 23:50 전후로.""#),
        "{prompt}"
    );
    // The prompt file is gone once the model answered.
    assert_eq!(
        std::fs::read_dir(dir.join("judge"))
            .unwrap()
            .filter(|e| e
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("promise-"))
            .count(),
        0
    );
}

#[tokio::test]
async fn a_failed_model_leaves_the_rules_reading() {
    for (tag, reply, code) in [
        ("promise-judge-exit", "{}", 3),
        ("promise-judge-text", "I could not read it", 0),
        ("promise-judge-none", r#"{"promises": []}"#, 0),
    ] {
        let (store, _jobs, dir, _stop) = held(tag);
        let exe = fake_omp(&dir, reply, code);
        post(&store, "c", "13", Some("c")).await;
        let task = note(
            &store,
            "discord",
            "c",
            "13",
            "30분 후에 다시 확인할게.",
            Some(judge(&dir, exe)),
        )
        .await
        .unwrap()
        .unwrap();
        task.await.unwrap();
        assert!(dir.join("args").exists(), "{tag}");
        let all = kept(&store).await;
        assert_eq!(all.len(), 1, "{tag}");
        assert_eq!(all[0].kind, "by", "{tag}");
    }
}

/// A newer answer's promise in the room is never replaced by an older answer's late model reading.
#[tokio::test]
async fn a_late_model_reading_leaves_a_newer_promise() {
    let (store, _jobs, dir, _stop) = held("promise-judge-late");
    let reply = r#"{"promises": [{"sentence": 1, "kind": "every", "every_minutes": 15}]}"#;
    let exe = fake_omp(&dir, reply, 0);
    // The newer answer's repeat is kept first; the older answer's reading comes after it.
    answer(&store, "14", "1시간마다 보고할게요.", None).await;
    let newer = kept(&store).await.remove(0);
    let older = Kept {
        message: "13".into(),
        set_ms: newer.set_ms - MIN,
        ..newer.clone()
    };
    refine(
        store.clone(),
        older.clone(),
        Vec::new(),
        vec!["상황 보면서 15분마다 정도.".into()],
        judge(&dir, exe.clone()),
        zone(),
    )
    .await;
    assert!(dir.join("args").exists());
    let all = kept(&store).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].message, "14");
    // Nor does it bring back a repeat ended after it.
    answer(&store, "15", "이번이 마지막 보고입니다.", None).await;
    refine(
        store.clone(),
        older,
        Vec::new(),
        vec!["상황 보면서 15분마다 정도.".into()],
        judge(&dir, exe),
        zone(),
    )
    .await;
    assert_eq!(kept(&store).await.len(), 0);
}

#[tokio::test]
async fn a_model_that_does_not_answer_in_time_is_given_up() {
    let (_store, _jobs, dir, _stop) = held("promise-judge-slow");
    let exe = dir.join("omp-slow");
    std::fs::write(&exe, "#!/bin/sh\nexec sleep 30\n").unwrap();
    make_executable(&exe);
    let mut slow = judge(&dir, exe);
    slow.timeout = std::time::Duration::from_millis(300);
    let err = slow
        .read(&["x".to_string()], now(), &zone())
        .await
        .unwrap_err();
    assert!(err.contains("no reply"), "{err}");
}
