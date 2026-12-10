use super::judge::judged;
use super::parse::{candidates, read, stops};
use super::*;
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
        ("30분마다 한 줄", 30 * MIN),
        ("30분마다 확인하고 알려드릴게요", 30 * MIN),
        ("1시간마다 보고 드릴게요", HOUR),
        ("1시간마다 진행 상황 올릴게", HOUR),
        ("매시간 확인하겠습니다.", HOUR),
        ("2시간 간격으로 알려 드릴게요.", 2 * HOUR),
        ("I'll post an update every hour.", HOUR),
        ("Every 30 minutes, I'll post an update.", 30 * MIN),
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
        ("22:25에 끝났나 확인할게요.", "2026-12-10T22:25:00+09:00"),
        (
            "I'll check at 22:25 that it finished.",
            "2026-12-10T22:25:00+09:00",
        ),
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
    let morning = at("2026-12-10T08:00:00+09:00");
    let found = read("I'll check at 10 tonight.", morning, &zone());
    assert_eq!(found[0].kind, Kind::By(at("2026-12-10T22:00:00+09:00")));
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
        "99999999999999999999분 뒤에 확인할게요.",
        "I'll report in 99999999999999999999 minutes.",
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
        "I won't stop the hourly updates.",
        "Please let me know if I should stop the updates.",
        "There are no more updates from upstream; I'll post here every hour.",
    ] {
        assert!(!stops(text), "{text}");
    }
    assert_eq!(
        kinds("There are no more updates from upstream; I'll post here every hour."),
        [Kind::Every(HOUR)]
    );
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
    assert_eq!(added(&[every(30)], vec![every(10)]), []);
    assert_eq!(added(&[every(10)], vec![every(30)]), []);
}

#[test]
fn the_model_reply_is_checked() {
    let sentences = vec!["at 22:00".to_string(), "every 30 minutes".to_string()];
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
    assert!(named("i'll report when ci finishes", "ci"));
    assert!(named("w2 is done. next", "w2"));
    assert!(!named("i'll send the decision when it finishes", "ci"));
    assert!(!named("see w2-extra", "w2"));
    assert!(!named("see ci.build", "ci"));
}

// The watch passes through the same Outbox/PartState/PartDone writes as a live relay.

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
    store
        .relay(RelayWrite::Outbox {
            relay: "discord".into(),
            room: "channel".into(),
            source: source.into(),
            parts: vec![(format!("n{source}"), text.into())],
            to: Some(to.into()),
            files: None,
        })
        .await
        .unwrap();
    if confirm {
        store
            .relay(RelayWrite::PartDone {
                relay: "discord".into(),
                room: "channel".into(),
                source: source.into(),
                idx: 0,
                remote: "m".into(),
                linked: true,
            })
            .await
            .unwrap();
    }
}

async fn pending(store: &Store) -> Vec<PostedPart> {
    store.read(|r| r.pending_posts(100)).await.unwrap()
}

async fn drain(store: &Store) {
    for p in pending(store).await {
        let id = p.id;
        note(store, p, false).await.unwrap();
        ack(store, id).await.unwrap();
    }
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
        // Record the follow-up before classification, as after a hub restart.
        post(&store, "13~done", to, "Done.", confirmed).await;
        drain(&store).await;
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
async fn unfinished_post_is_not_a_promise_and_a_retried_read_does_not_replace_it() {
    let (store, _, _dir, _stop) = held("promise-pending");
    post(&store, "13", "channel", "I'll report in 30 minutes.", false).await;
    assert_eq!(pending(&store).await.len(), 0);
    post(&store, "13", "channel", "I'll report in 30 minutes.", true).await;
    let p = pending(&store).await.remove(0);
    note(&store, p.clone(), false).await.unwrap();
    note(&store, p.clone(), false).await.unwrap();
    assert_eq!(kept(&store).await.len(), 1);
    ack(&store, p.id).await.unwrap();
    assert_eq!(pending(&store).await.len(), 0);
}

#[tokio::test]
async fn repeats_end_on_a_real_stop_or_two_missed_periods() {
    let (store, jobs, _dir, _stop) = held("promise-repeat");
    post(&store, "13", "channel", "1시간마다 보고 드릴게요.", true).await;
    post(
        &store,
        "14",
        "channel",
        "I won't stop the hourly updates.",
        true,
    )
    .await;
    drain(&store).await;
    // The negative statement is not a stop, and counts as a post in the right room.
    let first = due(&kept(&store).await[0]);
    check(&store, &jobs, first).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 0);
    let second = due(&kept(&store).await[0]);
    check(&store, &jobs, second).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 1);
    let third = due(&kept(&store).await[0]);
    check(&store, &jobs, third).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 2);
    assert_eq!(kept(&store).await.len(), 0);
    post(&store, "15", "channel", "I'll report every hour.", true).await;
    post(&store, "16", "channel", "This is the final update.", true).await;
    drain(&store).await;
    assert_eq!(kept(&store).await.len(), 0);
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
    drain(&store).await;
    assert_eq!(kept(&store).await.len(), 0);
    post(
        &store,
        "13~second",
        "thread",
        "I'll report in an hour.",
        true,
    )
    .await;
    drain(&store).await;
    assert_eq!(kept(&store).await.len(), 1);
}

#[tokio::test]
async fn a_work_report_starts_the_grace_window_for_the_actual_thread() {
    let (store, jobs, dir, _stop) = held("promise-work-report");
    let db = rusqlite::Connection::open(dir.join("cataly.db")).unwrap();
    db.execute(
        "INSERT INTO lanes (key,state,thread,opened_ms,revision,record)
        VALUES ('w1','running','discord:thread',1,0,'{}')",
        [],
    )
    .unwrap();
    post(&store, "13", "thread", "결과 나오면 바로 알려 줄게.", true).await;
    drain(&store).await;
    let report = kept(&store).await[0].anchor.at_ms + 1000;
    db.execute(
        "INSERT INTO reports (key,number,run_id,at_ms,kind,text,evidence,new_items,relay)
        VALUES ('w1',1,'r',?1,'progress','ready','{}',0,'not posted')",
        [report],
    )
    .unwrap();
    check(&store, &jobs, report + GRACE_MS - 1).await.unwrap();
    assert_eq!(due_events(&store).await.len(), 0);
    check(&store, &jobs, report + GRACE_MS).await.unwrap();
    let events = due_events(&store).await;
    assert_eq!(events.len(), 1);
    assert!(events[0].text.contains("work.report"), "{}", events[0].text);
}

#[tokio::test]
async fn password_is_masked_before_rule_or_model_reading() {
    let (store, _, _dir, _stop) = held("promise-mask");
    let secret = "sample-private-value";
    post(
        &store,
        "13",
        "channel",
        &format!("I'll check password={secret} in 30 minutes."),
        true,
    )
    .await;
    let candidate = note(&store, pending(&store).await.remove(0), true)
        .await
        .unwrap();
    assert!(candidate.sentences.iter().all(|s| !s.contains(secret)));
    assert_eq!(kept(&store).await.len(), 1);
    assert!(!kept(&store).await[0].said.contains(secret));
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
async fn the_model_adds_only_supported_candidates_and_failure_leaves_rules() {
    for (i, (text, code, expected)) in [
        ("결과 공유는 23:50 전후로.", 0, 1),
        ("I'll check in 30 minutes.", 3, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let (store, _, dir, _stop) = held(&format!("promise-judge-{i}"));
        post(&store, "13", "channel", text, true).await;
        let candidate = note(&store, pending(&store).await.remove(0), true)
            .await
            .unwrap();
        let due = Timestamp::from_millisecond(candidate.post.at_ms + HOUR).unwrap();
        let json = format!(r#"{{"promises":[{{"kind":"by","sentence":1,"at":"{due}"}}]}}"#);
        let exe = fake_omp(&dir, &json, code);
        refine(store.clone(), candidate, judge(&dir, exe))
            .await
            .unwrap();
        assert_eq!(kept(&store).await.len(), expected);
        assert_eq!(pending(&store).await.len(), 0);
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert!(args.contains("--no-tools") && args.contains("--config="));
        assert!(!args.contains(text));
        assert!(
            std::fs::read_to_string(dir.join("prompt"))
                .unwrap()
                .contains(text.to_lowercase().as_str())
        );
    }
}
