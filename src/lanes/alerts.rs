//! Lane alerts (COORD req. 8-10; WS req. 18-27): where an alert for the owner goes and its words.
//! An alert the owner should see posts in the lane's own thread, else in the Discord room the lane
//! started from, where he follows the lane; his home room gets it only when the lane has neither
//! or that post fails, so the owner still hears of a held lane while no lead runs. Detailed facts
//! stay in the event log; the owner sees plain words in the configured language, plus the
//! terminal result when an acknowledged reopen owes one.

use std::fmt::Write as _;
use std::sync::Arc;

use super::record::Record;
use super::replies::Reply;
use super::{Lanes, Posted};
use crate::config::Language;
use crate::host::Runtime;
use crate::jobs::event::{Emit, EventKind, Severity, TEXT_MAX, one_line};
use crate::log;
use crate::sys::now_ms;

const MODEL_CHECK_WORDS: (&str, &str) = (
    "OMP가 지정한 모델과 다른 모델로 시작했거나 모델을 확인하지 못했습니다. 작업은 계속합니다.",
    "OMP runs it on another model than the one set, or the model could not be checked; it keeps working.",
);
const MODEL_CONFIRMED: &str = "model change confirmed";
const MODEL_CONFIRMED_WORDS: (&str, &str) = (
    "작업 세션에서 다음 모델을 사용 중인 것을 확인했습니다.",
    "The work session is now using this model:",
);
const MODEL_UNCONFIRMED: &str = "model change unconfirmed";
const MODEL_UNCONFIRMED_WORDS: (&str, &str) = (
    "모델 변경이 완료됐는지 확인하지 못했습니다. 작업 세션 상태를 확인하세요. 요청한 모델:",
    "I couldn't confirm the model change. Check the work session status. Requested model:",
);
const WORKFLOW_FAILED_WORDS: (&str, &str) = (
    "요청한 워크플로를 실행하지 못했습니다. 일반 작업으로 대신 보내지 않았습니다.",
    "The requested workflow could not run. It was not sent as ordinary work.",
);
const COST_WARNING: &str = "cost warning";
const COST_WARNING_WORDS: (&str, &str) = (
    "OMP 비용 경고 기준에 도달했습니다. 작업은 계속합니다.",
    "OMP reached its cost warning threshold. Work continues.",
);
/// A run ended on a model error; the alert carries OMP's error.
const TURN_FAILED: &str = "turn failed";
const TURN_FAILED_WORDS: (&str, &str) = (
    "모델 오류로 턴이 답 없이 끝났습니다. 그 턴에 받은 메시지에는 답하지 못했습니다. 같은 오류가 이어지면 다시 보내도 같은 결과일 수 있습니다.",
    "Its turn ended on a model error without an answer; the messages it took in were not answered. If the error repeats, sending them again may end the same way.",
);
/// Submitted work failed its checks and its session then sat idle. Told once, so a post that may
/// have arrived is not repeated in the home room.
pub(super) const REJECTED_IDLE: &str = "rejected idle";
const REJECTED_IDLE_WORDS: (&str, &str) = (
    "제출한 작업이 검사를 통과하지 못한 뒤 15분 이상 멈춰 있습니다. 작업을 계속할지 종료할지 Cataly에 알려 주세요.",
    "The work session has been idle for at least 15 minutes after a failed check. Tell Cataly whether to continue or close it.",
);

/// What the owner reads for one alert, in each language.
#[derive(Debug)]
struct Said {
    korean: String,
    english: String,
}

impl Said {
    fn of(key: &str, korean: &str, english: &str) -> Self {
        Self {
            korean: format!("{key}: {korean}"),
            english: format!("{key}: {english}"),
        }
    }

    fn into_words(self, language: Language) -> String {
        match language {
            Language::Korean => self.korean,
            Language::English => self.english,
        }
    }
}

/// A fixed route never looks up the key again, even when the original run had no room.
enum AlertRoom {
    Current,
    Fixed(Option<String>),
}

fn alert_room(rec: &Record) -> Option<String> {
    // Startup notices belong in the home room until a fresh workspace has a session.
    if rec.empty_kickoff_pending || rec.unbound_empty_open() {
        return None;
    }
    rec.room().map(str::to_string)
}

/// One lane alert before routing.
struct Alert<'a> {
    /// The alert's name, English, for the event log.
    what: &'a str,
    /// The facts behind the notice, English, for the event log.
    detail: &'a str,
    /// A hold, a dialog waiting, a delivery in doubt: wake the lead when routed there.
    urgent: bool,
    room: AlertRoom,
    /// Only an owner-facing hold notice can carry the promised terminal reply.
    reopen: Option<&'a mut Reply>,
}

impl<'a> Alert<'a> {
    fn new(what: &'a str, detail: &'a str, urgent: bool) -> Self {
        Self {
            what,
            detail,
            urgent,
            room: AlertRoom::Current,
            reopen: None,
        }
    }
}

/// The owner's words for an alert of kind `what` on lane `key`.
fn said(key: &str, what: &str) -> Said {
    let (korean, english) = match what {
        "start held" => ("시작이 보류되었습니다.", "Its start is on hold."),
        "start held: model" => (
            "지정한 모델과 다른 모델이 잡혀 시작을 보류했습니다.",
            "Its start is on hold: OMP is on another model than the one set.",
        ),
        "failed start record not saved" => (
            "시작이 실패했는데 그 기록을 저장하지 못했습니다.",
            "Its start failed, and the record of it could not be saved.",
        ),
        "start unconfirmed" => (
            "시작됐는지 확인하지 못했습니다.",
            "Its start could not be confirmed.",
        ),
        "session starting" => (
            "세션을 아직 여는 중입니다. 대화와 작업은 그대로 있습니다.",
            "Its session is still starting; its conversation and work are kept.",
        ),
        "model hold" => (
            "지정한 모델과 다른 모델이 잡혀 이번 턴을 멈췄습니다.",
            "This turn is on hold: OMP is on another model than the one set.",
        ),
        "model check" => MODEL_CHECK_WORDS,
        "goal not set" => (
            "OMP가 목표를 받지 않아 목표 없이 진행합니다.",
            "OMP did not take its goal; it goes on without one.",
        ),
        "goal resumed" => (
            "멈춰 두었던 목표를 새 메시지에 맞춰 다시 이어 갑니다.",
            "It took up its paused goal again for a new message.",
        ),
        "held lane active" => (
            "보류 중에 턴을 시작했습니다. 계속하라고 하실 때까지 보류 상태입니다.",
            "It started a turn while on hold; it stays on hold until you continue it.",
        ),
        MODEL_CONFIRMED => MODEL_CONFIRMED_WORDS,
        MODEL_UNCONFIRMED => MODEL_UNCONFIRMED_WORDS,
        COST_WARNING => COST_WARNING_WORDS,
        TURN_FAILED => TURN_FAILED_WORDS,
        REJECTED_IDLE => REJECTED_IDLE_WORDS,
        // Short first line; the ways to go on follow on lines of their own, so a post that cuts
        // each line at 400 characters keeps them whatever the key.
        "cost cap reached" => (
            "OMP 비용 한도에 닿았습니다. 한도를 올리기 전까지 OMP가 모델 요청을 보내지 않아, 모델이 답해야 하는 이후 메시지도 모두 같은 오류로 끝납니다.\n\
             - 한도가 OMP 설정 session.maxCost라면 거기서 올리세요. 다음 요청부터 적용되며 다시 시작할 필요가 없습니다.\n\
             - [sessions] extra_flags의 --max-cost라면 고친 뒤 `cataly config reload`를 하고 Cataly에게 이 작업 세션을 다시 시작해 달라고 하세요.",
            "It reached OMP's cost cap: until the cap is raised, OMP sends no model requests for it, and every later message that needs one ends with the same error.\n\
             - If the cap is OMP's session.maxCost setting, raise it there: the next request uses it, no restart needed.\n\
             - If it is --max-cost in [sessions] extra_flags, change it, run `cataly config reload` and ask Cataly to restart this work session.",
        ),
        "connection lost" => (
            "세션 연결에서 응답이 없습니다. 작업 프로세스는 아직 실행 중일 수 있습니다.",
            "Its connection is not responding. Its process may still be running.",
        ),
        "lane restored" => (
            "끊겼던 연결이 같은 세션으로 돌아왔습니다.",
            "Its connection is back, on the same session.",
        ),
        "held by a dialog" => (
            "확인 창의 답을 기다리고 있습니다.",
            "It waits for an answer to a dialog.",
        ),
        "messages undelivered" => (
            "소유자나 Cataly가 보낸 메시지를 아직 받지 못하고 있습니다.",
            "Messages from you or Cataly wait undelivered.",
        ),
        "goal idle" => (
            "목표는 진행 중인데 턴 없이 멈춰 있습니다. 확인이 필요합니다.",
            "Its goal is active, but it has stopped taking turns; it needs a look.",
        ),
        "workflow failed" => WORKFLOW_FAILED_WORDS,
        "delivery in doubt" => (
            "보낸 메시지가 닿았는지 확실하지 않아 다시 보내지 않았습니다.",
            "A message to it may not have arrived; it is not sent again.",
        ),
        "kickoff not posted" => (
            "시작 안내를 스레드에 올리지 못했습니다.",
            "Its kickoff could not be posted in its thread.",
        ),
        "report not posted" => (
            "보고를 스레드에 올리지 못했습니다.",
            "A report could not be posted in its thread.",
        ),
        "last words not posted" => (
            "마지막 답변이 게시됐는지 확인하지 못했습니다. 작업 세션과 스레드를 확인한 뒤 답변이 없으면 다시 요청하세요.",
            "The final reply could not be confirmed. Check the work session and thread before asking again.",
        ),
        "worker note not posted" => (
            "작업 PC 소식을 스레드에 올리지 못했습니다.",
            "A note about its work PC could not be posted in its thread.",
        ),
        "recovery result thread unavailable" => (
            "복구 결과를 올릴 스레드를 찾지 못했습니다.",
            "No thread was found for its recovery result.",
        ),
        "recovery result not posted" => (
            "복구 결과를 스레드에 올리지 못했습니다.",
            "Its recovery result could not be posted in its thread.",
        ),
        other => return Said::of(key, &format!("알림: {other}"), &format!("Alert: {other}.")),
    };
    Said::of(key, korean, english)
}

impl<R: Runtime> Lanes<R> {
    /// A notice for the owner or the lead, as `[work] owner_alerts` directs.
    pub(super) async fn alert(&self, key: &str, what: &str, detail: &str, urgent: bool) {
        self.raise(key, Alert::new(what, detail, urgent)).await;
    }

    /// The watch has reserved this notice and released the turn. Keep Discord off the watch
    /// and use the reserving run's room even if the key is reused before the task runs.
    pub(super) fn post_idle_alert(
        self: &Arc<Self>,
        rec: &Record,
        what: &'static str,
        detail: String,
    ) {
        let lanes = Arc::clone(self);
        let key = rec.key.clone();
        let room = AlertRoom::Fixed(alert_room(rec));
        crate::sys::spawn_detached(async move {
            let alert = Alert {
                room,
                ..Alert::new(what, &detail, true)
            };
            lanes.raise(&key, alert).await;
        });
    }

    /// A failed change may already be live but not saved. Don't quote provider errors or
    /// claim the old model is still running; identify the request instead.
    pub(super) async fn model_result(&self, key: &str, selector: &str, result: Result<&str, &str>) {
        let (what, model) = match result {
            Ok(verified) => (MODEL_CONFIRMED, verified),
            Err(_) => (MODEL_UNCONFIRMED, selector),
        };
        let detail = super::evidence::thread_text(model);
        self.alert(key, what, &detail, result.is_err()).await;
    }

    pub(super) async fn cost_warning(&self, key: &str, detail: &str) {
        self.alert(key, COST_WARNING, detail, false).await;
    }

    /// The session tells it once until a model answer comes after it or the session starts again.
    pub(super) async fn cost_capped(&self, key: &str, detail: &str) {
        self.alert(key, "cost cap reached", detail, true).await;
    }

    /// Claim only the current run's still-waiting thread messages before touching reactions.
    pub(super) async fn turn_failed(
        &self,
        key: &str,
        detail: &str,
        handle: String,
        inputs: Vec<String>,
    ) {
        use crate::store::relay::{RelayDone, RelayWrite};

        self.alert(key, TURN_FAILED, detail, true).await;
        if inputs.is_empty() {
            return;
        }
        let Ok((rec, _)) = self.load(key).await else {
            return;
        };
        let Some(room) = rec.discord_thread().map(str::to_string) else {
            return;
        };
        let claim = RelayWrite::FailedTurn {
            relay: crate::relay::discord::intake::NAME.into(),
            room,
            target: key.into(),
            handle,
            inputs,
        };
        match self.env.store.relay(claim).await {
            Ok(RelayDone::FailedMessages(messages)) if !messages.is_empty() => {
                // One consumer for both live and recovered claims. A lost wake is safe:
                // the next Discord round reads the same durable markers.
                self.answered.notify_one();
            }
            Err(e) => log::warn(
                "failed requests not settled",
                &[("lane", &key), ("error", &e)],
            ),
            Ok(_) => {}
        }
    }

    /// The warning and receipt removal are idempotent. As with a done mark, record
    /// the attempt only after both steps return, never changing the hand-off here.
    pub(crate) async fn mark_failed(&self, room: String, message: String) {
        use crate::relay::discord::intake::NAME;
        use crate::store::relay::RelayWrite;

        let current = self
            .env
            .store
            .read({
                let (room, message) = (room.clone(), message.clone());
                move |r| r.failure_current(NAME, &room, &message)
            })
            .await;
        match current {
            Ok(true) => {
                #[cfg(debug_assertions)]
                crate::sys::fault::point("lane_before_failed_mark");
                if let Err(e) = self.env.threads.failed(&room, &message).await {
                    log::warn("failed mark not set", &[("room", &room), ("error", &e)]);
                }
            }
            Ok(false) => {}
            Err(e) => {
                log::warn("failed mark not read", &[("error", &e)]);
                return;
            }
        }
        let tried = RelayWrite::FailedMarkTried {
            relay: NAME.into(),
            room,
            message,
        };
        if let Err(e) = self.env.store.relay(tried).await {
            log::warn("failed mark not recorded", &[("error", &e)]);
        }
    }

    pub(super) async fn alert_reopen_held(&self, key: &str, detail: &str, reply: &mut Reply) {
        let alert = Alert {
            reopen: Some(reply),
            ..Alert::new("start held", detail, true)
        };
        self.raise(key, alert).await;
    }

    /// Like [`Lanes::alert`], but any owner notice goes home, never to the failed thread.
    pub(super) async fn alert_home(&self, key: &str, what: &str, detail: &str, urgent: bool) {
        let alert = Alert {
            room: AlertRoom::Fixed(None),
            ..Alert::new(what, detail, urgent)
        };
        self.raise(key, alert).await;
    }

    /// Words and routes one alert. The home room gets it when the lane's room is unknown or its
    /// post failed or, except for [`REJECTED_IDLE`], may have failed. With owner alerts off, even
    /// urgent alerts go to the lead's inbox unless no lead is configured. A sleeping lead still
    /// has an inbox.
    async fn raise(&self, key: &str, alert: Alert<'_>) {
        let config = self.cfg();
        let tell_owner = config.lanes.owner_alerts || (alert.urgent && config.lead.is_none());
        let mut words = said(key, alert.what).into_words(config.hub.language);
        if tell_owner && alert.reopen.is_some_and(Reply::take_recovery_result) {
            let _ = write!(
                words,
                "\nheld: {}; the work and worktree are kept",
                alert.detail
            );
        }
        if matches!(
            alert.what,
            COST_WARNING | TURN_FAILED | MODEL_CONFIRMED | MODEL_UNCONFIRMED | "workflow failed"
        ) {
            words.push('\n');
            words.push_str(alert.detail);
        }
        let severity = if alert.what == MODEL_CONFIRMED {
            Severity::Info
        } else {
            Severity::Warning
        };
        let emit = Emit::new(EventKind::LaneAlert, severity, alert.urgent, key)
            .with("lane", key)
            .with("what", alert.what)
            .with("detail", alert.detail)
            .with("notice", &words)
            .with("to", if tell_owner { "owner" } else { "lead" });
        let posted = tell_owner && self.post_alert(key, alert.room, alert.what, &words).await;
        self.emit(if tell_owner && !posted {
            emit.for_owner()
        } else {
            emit
        });
    }

    /// Posts an alert's words in the lane's room; false when the home room should get them instead.
    /// True once Discord confirmed the post, or when a [`REJECTED_IDLE`] post may have arrived.
    async fn post_alert(&self, key: &str, room: AlertRoom, what: &str, words: &str) -> bool {
        let room = match room {
            AlertRoom::Current => {
                let Ok((rec, _)) = self.load(key).await else {
                    return false;
                };
                alert_room(&rec)
            }
            AlertRoom::Fixed(room) => room,
        };
        let Some(room) = room.as_deref() else {
            return false;
        };
        let text = words
            .lines()
            .map(|line| one_line(line, TEXT_MAX))
            .collect::<Vec<_>>()
            .join("\n");
        let seed = format!("alert:{key}:{what}:{}", now_ms());
        match self.env.threads.post(room, &text, &seed, &[]).await {
            Posted::Confirmed => true,
            Posted::Uncertain(why) if what == REJECTED_IDLE => {
                log::warn(
                    "lane alert may not have reached the lane's room; it is not posted again",
                    &[("lane", &key), ("room", &room), ("error", &why)],
                );
                true
            }
            Posted::Rejected(why) | Posted::Uncertain(why) => {
                log::warn(
                    "lane alert not posted in the lane's room; it goes to the home room",
                    &[("lane", &key), ("room", &room), ("error", &why)],
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use tokio::sync::{Mutex as AsyncMutex, Notify, watch};

    use super::super::record::{self, OpenInput, State};
    use super::super::{BoxFut, Env, ThreadStatus, Threads, attach};
    use super::*;
    use crate::config::{Config, HOME_DESTINATION};
    use crate::jobs::event::hub_post;
    use crate::omp::Omp;
    use crate::store::Store;

    const THREAD: &str = "100000000000000020";
    const ROOM: &str = "100000000000000010";
    const EN: &str = "[hub]\nlanguage = \"en\"\n";
    const NOWHERE: Vec<String> = Vec::new();
    const NO_POSTS: Vec<(String, String)> = Vec::new();

    /// A thread client that records each post and answers with `answer`.
    struct Fake {
        answer: AsyncMutex<Posted>,
        posting: Notify,
        posts: Mutex<Vec<(String, String)>>,
    }

    impl Threads for Fake {
        fn post<'a>(
            &'a self,
            thread: &'a str,
            text: &'a str,
            _seed: &'a str,
            _files: &'a [attach::File],
        ) -> BoxFut<'a, Posted> {
            self.posts
                .lock()
                .unwrap()
                .push((thread.to_string(), text.to_string()));
            self.posting.notify_one();
            Box::pin(async { self.answer.lock().await.clone() })
        }

        fn status<'a>(&'a self, _: &'a str, _: ThreadStatus) -> BoxFut<'a, Result<(), String>> {
            Box::pin(std::future::ready(Ok(())))
        }

        fn create<'a>(
            &'a self,
            _: &'a str,
            _: Option<&'a str>,
            _: &'a str,
            _: bool,
        ) -> BoxFut<'a, Result<crate::lanes::NewThread, (bool, String)>> {
            Box::pin(std::future::ready(Err((false, "not here".into()))))
        }

        fn category<'a>(&'a self, _: &'a str) -> BoxFut<'a, crate::lanes::Category> {
            Box::pin(std::future::ready(crate::lanes::Category::Known(None)))
        }

        fn failed<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, Result<(), String>> {
            Box::pin(std::future::ready(Ok(())))
        }
    }

    struct Rig {
        lanes: Arc<Lanes<crate::host::headless::Headless>>,
        fake: Arc<Fake>,
        emitted: Arc<Mutex<Vec<Emit>>>,
        config: Config,
    }

    /// A lane `a-1` with `thread` and `origin` under the config `toml` (the owner's language and the
    /// like), posts answered with `answer`.
    async fn lane(
        tag: &str,
        toml: &str,
        thread: Option<&str>,
        origin: Option<&str>,
        answer: Posted,
    ) -> (Rig, impl Sized) {
        let (store, writer, dir): (Store, _, _) = crate::store::tests::open_temp(tag);
        let config = crate::config::parse(&format!(
            "{toml}[discord]\nowner = \"100000000000000001\"\nchannels = [\"{ROOM}\"]\n"
        ))
        .unwrap();
        let input = OpenInput {
            key: "a-1".into(),
            title: "Alerts".into(),
            brief: Some("Watch it".into()),
            model: Some("fake/primary".into()),
            cwd: Some(dir.display().to_string()),
            thread: thread.map(|t| format!("discord:{t}")),
            origin: origin.map(str::to_string),
            checks: json!([{ "kind": "command", "argv": ["true"] }]),
            ..OpenInput::default()
        };
        let valid = record::validate(&input, &config.lanes).unwrap();
        let mut rec =
            Lanes::<crate::host::headless::Headless>::build(&valid, &config, "run".into());
        rec.state = State::Running;
        let fake = Arc::new(Fake {
            answer: AsyncMutex::new(answer),
            posting: Notify::new(),
            posts: Mutex::new(Vec::new()),
        });
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&emitted);
        let (_, watched) = watch::channel(Arc::new(config.clone()));
        let lanes = Lanes::new(Env {
            config: watched,
            omp: Omp::new(),
            event_stream: crate::jobs::Stream::new(
                store.clone(),
                Arc::new(tokio::sync::Notify::new()),
            ),
            store,
            state_dir: dir.to_path_buf(),
            events: Arc::new(move |e| sink.lock().unwrap().push(e)),
            make: Box::new(|_, _, _| panic!("alerts start no sessions")),
            bridge_link: Arc::new(|| panic!("alerts start no bridge")),
            lead_live: Arc::new(|| false),
            lead_nudge: Arc::new(|| panic!("alerts do not nudge the lead")),
            threads: Arc::clone(&fake) as Arc<dyn Threads>,
        });
        lanes.save(&rec, None, Some("opened".into())).await.unwrap();
        (
            Rig {
                lanes,
                fake,
                emitted,
                config,
            },
            (writer, dir),
        )
    }

    impl Rig {
        fn posts(&self) -> Vec<(String, String)> {
            self.fake.posts.lock().unwrap().clone()
        }

        /// The one event emitted, as the hub stores and routes it.
        fn event(&self) -> crate::store::NewEvent {
            let emitted = self.emitted.lock().unwrap();
            assert_eq!(emitted.len(), 1, "one event per alert");
            hub_post(emitted[0].clone(), &self.config, 5)
        }
    }

    #[tokio::test]
    async fn recovering_reopen_failure_posts_one_terminal_notice() {
        use super::super::startup::Ownership;
        use crate::host::StartError;
        use crate::host::startup::{Begin, Cleanup, Recovery, StartupOutcome, StartupStage};

        // The same terminal dispatch is used for failed startup and later failed reopen
        // completion. Begin at the acknowledged retry without waiting for OMP to time out.
        let quiet = format!(
            "{EN}[work]\nowner_alerts = false\n[cataly]\nmodel = \"fake/chat\"\nautostart = false\n"
        );
        for (startup, config, recipient) in [
            (true, EN, "owner"),
            (false, EN, "owner"),
            (true, quiet.as_str(), "lead"),
            (false, quiet.as_str(), "lead"),
        ] {
            let (rig, _keep) = lane(
                "alert-reopen-failure",
                config,
                Some(THREAD),
                None,
                Posted::Confirmed,
            )
            .await;
            let (mut rec, rev) = rig.lanes.load("a-1").await.unwrap();
            rec.startup_cleanup = Some(Cleanup::LocalReaped);
            let rev = rig.lanes.save(&rec, Some(rev), None).await.unwrap();
            let recovery = Recovery {
                store: &rig.lanes.env.store,
                target: "lane:a-1",
            };
            recovery.begin("session-id", Begin::Reset).await.unwrap();
            let delay = recovery
                .retry(&StartError::Startup {
                    stage: StartupStage::Ready,
                    outcome: StartupOutcome::Timeout,
                    cleanup: Cleanup::LocalReaped,
                    detail: "first resume timed out".into(),
                })
                .await
                .unwrap()
                .unwrap();
            let answer = Reply::Deferred(delay)
                .finish(&rig.lanes, "a-1", Ok("recovering".into()))
                .await;
            assert!(answer.starts_with("recovering:"));
            assert_eq!(rig.posts(), Vec::<(String, String)>::new());

            let mut reply = Reply::Continuing;
            let reason = "resume refused";
            let result = if startup {
                let ownership =
                    Ownership::ResumeExisting(("session-id".into(), "session-file".into()));
                Ok(rig
                    .lanes
                    .start_failed(
                        rec,
                        rev,
                        &ownership,
                        StartError::Refused(reason.into()),
                        &mut reply,
                    )
                    .await)
            } else {
                Err(reason.to_string())
            };
            reply.finish(&rig.lanes, "a-1", result).await;
            let posts = rig.posts();
            assert_eq!(posts.len(), 1, "{posts:?}");
            assert_eq!(posts[0].0, THREAD);
            let event = rig.event();
            let to = crate::jobs::event::field(event.fields.as_deref(), "to");
            assert_eq!(to.as_deref(), Some(recipient));
            if recipient == "lead" {
                assert_eq!(event.text, "a-1: Its start is on hold.");
                assert!(posts[0].1.starts_with("held: "), "{posts:?}");
            } else {
                assert!(posts[0].1.contains("Its start is on hold."), "{posts:?}");
            }
            assert!(posts[0].1.contains(reason), "{posts:?}");
            assert!(
                posts[0].1.contains("the work and worktree are kept"),
                "{posts:?}"
            );
            assert_eq!(event.destinations, NOWHERE);
            assert_eq!(rig.lanes.load("a-1").await.unwrap().0.state, State::Held);
        }
    }

    #[tokio::test]
    async fn discord_workflow_waits_for_one_recipient_and_reports_refusal_in_its_thread() {
        use crate::host::Workflow;
        use crate::host::inbox::{self, Message};
        use crate::host::testing::{Fake, spec};

        let (rig, _keep) = lane("workflow-route", EN, Some(THREAD), None, Posted::Confirmed).await;
        let lanes = &rig.lanes;
        let mailbox = lanes.mailbox("a-1");
        let command = Message {
            sender: inbox::workflow_sender(Workflow::SuperPlan),
            owner: true,
            urgent: true,
            identity: None,
            request_id: Some("discord-command-1".into()),
            text: "private task".into(),
        };
        let (mut rec, rev) = lanes.load("a-1").await.unwrap();
        rec.state = State::Starting;
        let rev = lanes.save(&rec, Some(rev), None).await.unwrap();
        assert!(mailbox.admit(&command).await.is_err());
        rec.state = State::Running;
        lanes.save(&rec, Some(rev), None).await.unwrap();
        rec.key = "a-2".into();
        let second = lanes.save(&rec, None, None).await.unwrap();
        assert!(mailbox.admit(&command).await.is_err());
        rec.state = State::Closed;
        lanes.save(&rec, Some(second), None).await.unwrap();

        mailbox.admit(&command).await.unwrap();
        assert!(lanes.room_waits("a-1", ROOM).await.unwrap());
        assert!(!lanes.room_waits("a-1", THREAD).await.unwrap());
        let fake = Fake::start();
        let (session, _) = fake.bind(spec("handle", None)).await.unwrap();
        lanes.flush_inbox("a-1", &session, false).await;
        lanes.flush_inbox("a-1", &session, false).await;
        assert!(!lanes.room_waits("a-1", ROOM).await.unwrap());
        let posts = rig.posts();
        let [(room, text)] = posts.as_slice() else {
            panic!("expected one failure notice, got {posts:?}");
        };
        assert_eq!(room, THREAD);
        assert!(text.contains("super-plan") && !text.contains("private task"));
        assert_eq!(rig.event().destinations, NOWHERE);
    }

    #[tokio::test]
    async fn an_urgent_alert_goes_to_the_lanes_thread_not_the_home_room() {
        let (rig, _keep) = lane("alert-thread", EN, Some(THREAD), None, Posted::Confirmed).await;
        rig.lanes.alert("a-1", "start held", "pinned x", true).await;
        assert_eq!(
            rig.posts(),
            [(THREAD.to_string(), "a-1: Its start is on hold.".to_string())]
        );
        let event = rig.event();
        assert_eq!(event.destinations, NOWHERE);
        assert_eq!(event.text, "a-1: Its start is on hold.");
        let detail = crate::jobs::event::field(event.fields.as_deref(), "detail");
        assert_eq!(detail.as_deref(), Some("pinned x"));
    }

    #[tokio::test]
    async fn spend_offer_from_a_work_session_goes_home_once_without_the_dialog() {
        use crate::host::headless::Settings;
        use crate::host::testing::{Fake as OmpPeer, spec};
        use crate::host::{Control, Role};

        let (rig, _keep) = lane("alert-cancel", EN, Some(THREAD), None, Posted::Confirmed).await;
        let omp = OmpPeer::start();
        let mut start = spec("child", None);
        start.role = Role::Lane;
        let mut settings = Settings::default();
        settings.spend_phrases.push("private phrase".into());
        let (session, _) = omp.bind_with_settings(start, settings).await.unwrap();
        let events = session.subscribe();
        omp.push(json!({
            "type": "extension_ui_request", "method": "confirm", "id": "private-id",
            "title": "Private phrase: private-token"
        }));
        let reply = omp.wait_seen("extension_ui_response", 1).await;
        assert_eq!(reply["cancelled"], true);
        // Drain the watch through the peer's exit without registering a live lane to recover.
        omp.exit();
        Arc::clone(&rig.lanes)
            .watch("a-1".into(), session, events, rig.lanes.inboxes.gate("a-1"))
            .await;
        assert_eq!(rig.posts(), NO_POSTS);
        let notice = rig.event();
        assert_eq!(notice.destinations, [HOME_DESTINATION]);
        assert_eq!(notice.kind, "session.spend_offer");
        assert_eq!(notice.subject, "a-1");
        assert!(!notice.urgent);
        assert!(!notice.text.to_lowercase().contains("private"));
        assert!(notice.body.is_none() && notice.body_path.is_none());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(notice.fields.as_deref().unwrap()).unwrap(),
            json!({"role": "work", "dialog": "matched a configured spend phrase", "count": "1"})
        );
    }

    #[tokio::test]
    async fn a_headless_model_warning_does_not_hold_the_turn_while_discord_is_blocked() {
        use crate::host::testing::{Fake as OmpPeer, spec};

        let (rig, _keep) = lane("alert-pin", EN, Some(THREAD), None, Posted::Confirmed).await;
        let omp = OmpPeer::start();
        let (session, _) = omp.bind(spec("child", None)).await.unwrap();
        rig.lanes
            .keep("a-1", |rec| rec.handle = Some("child".into()))
            .await;
        rig.lanes.live_map().insert("a-1".into(), session);

        let blocked = rig.fake.answer.lock().await;
        let facts = json!({"session": omp.session_id(), "model": "fake/other"});
        tokio::select! {
            result = rig.lanes.model_check("child", &facts, None) => assert_eq!(result, Ok(false)),
            () = rig.fake.posting.notified() => panic!("the verdict waited for Discord"),
        }
        let finding = rig.lanes.model_finding("a-1").unwrap();
        assert!(finding.contains("fake/other"));
        rig.fake.posting.notified().await;
        assert_eq!(
            rig.lanes.model_check("child", &facts, None).await,
            Ok(false)
        );
        drop(blocked);
        // Drain the queued post before inspecting its event.
        drop(rig.fake.answer.lock().await);
        let posts = rig.posts();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].0, THREAD);
        assert!(posts[0].1.contains("it keeps working"));
        let event = rig.event();
        assert!(!event.urgent);
        assert_eq!(event.destinations, NOWHERE);
    }

    #[tokio::test]
    async fn a_partial_model_change_does_not_disclose_the_error_or_claim_success() {
        let (rig, _keep) = lane("alert-model", EN, Some(THREAD), None, Posted::Confirmed).await;
        rig.lanes
            .model_result(
                "a-1",
                "fake/next:high",
                Err("live model changed but saving failed: private diagnostic"),
            )
            .await;
        let posted = &rig.posts()[0].1;
        assert!(posted.contains("couldn't confirm"));
        assert!(posted.contains("fake/next:high"));
        assert!(!posted.contains("private diagnostic"));
        assert!(!rig.event().fields.unwrap().contains("private diagnostic"));
    }

    #[tokio::test]
    async fn a_verified_model_notice_names_the_readback_even_when_the_thread_fails() {
        let (rig, _keep) = lane(
            "alert-model-home",
            "[hub]\nlanguage = \"ko\"\n",
            Some(THREAD),
            None,
            Posted::Rejected("missing access".into()),
        )
        .await;
        rig.lanes
            .model_result("a-1", "fake/request", Ok("fake/actual:high"))
            .await;
        let event = rig.event();
        assert_eq!(event.destinations, [HOME_DESTINATION]);
        assert!(event.text.contains("사용 중"));
        assert!(event.text.contains("fake/actual:high"));
        assert!(!event.text.contains("fake/request"));
    }

    #[tokio::test]
    async fn a_lane_without_a_thread_posts_in_the_room_it_started_from() {
        let origin = format!("discord:{ROOM}/100000000000000099");
        let (rig, _keep) = lane("alert-origin", EN, None, Some(&origin), Posted::Confirmed).await;
        rig.lanes.alert("a-1", "start held", "why", true).await;
        assert_eq!(rig.posts()[0].0, ROOM);
        assert_eq!(rig.event().destinations, NOWHERE);
    }

    #[tokio::test]
    async fn the_home_room_gets_it_when_the_lane_has_no_room_or_the_post_fails() {
        let (rig, _keep) = lane("alert-none", EN, None, None, Posted::Confirmed).await;
        rig.lanes.alert("a-1", "start held", "why", true).await;
        assert_eq!(rig.posts(), NO_POSTS);
        assert_eq!(rig.event().destinations, [HOME_DESTINATION]);
        for answer in [
            Posted::Rejected("missing access".into()),
            Posted::Uncertain("timed out".into()),
        ] {
            let (rig, _keep) = lane("alert-failed", EN, Some(THREAD), None, answer).await;
            rig.lanes.alert("a-1", "start held", "why", true).await;
            assert_eq!(rig.posts().len(), 1);
            assert_eq!(rig.event().destinations, [HOME_DESTINATION]);
        }
    }

    /// Unlike other alerts, a post that may have arrived is not repeated in the home room.
    #[tokio::test]
    async fn a_rejected_idle_notice_is_told_once_in_plain_words() {
        const KO: &str = "[hub]\nlanguage = \"ko\"\n";
        const SECRET: &str = "check output: token=fake-secret";
        let origin = format!("discord:{ROOM}/100000000000000099");
        let (ko, en) = ((KO, "15분"), (EN, "15 minutes"));
        let (thread, start, origin) = (Some(THREAD), Some(ROOM), Some(origin.as_str()));
        let posted = || Posted::Confirmed;
        let failed = || Posted::Rejected("missing access".into());
        let unsure = || Posted::Uncertain("timed out".into());
        // Language, thread, origin, Discord's answer, the room posted in, told in the home room.
        let cases = [
            (ko, thread, origin, posted(), thread, false),
            (en, None, origin, posted(), start, false),
            (en, None, None, posted(), None, true),
            (ko, thread, origin, failed(), thread, true),
            (en, thread, origin, unsure(), thread, false),
            (ko, None, origin, unsure(), start, false),
        ];
        for ((toml, duration), thread, origin, answer, room, home) in cases {
            let case = format!("{thread:?} {origin:?} {answer:?}");
            let (rig, _keep) = lane("alert-rejected", toml, thread, origin, answer).await;
            rig.lanes.alert("a-1", REJECTED_IDLE, SECRET, true).await;
            let event = rig.event();
            assert!(event.text.starts_with("a-1: "), "{case}");
            assert!(event.text.contains(duration), "{case}");
            assert!(!event.text.contains("fake-secret"), "{case}");
            let expected: Vec<_> = room
                .map(|room| (room.to_string(), event.text.clone()))
                .into_iter()
                .collect();
            assert_eq!(rig.posts(), expected, "{case}");
            let destinations: &[&str] = if home { &[HOME_DESTINATION] } else { &[] };
            assert_eq!(event.destinations, destinations, "{case}");
            assert_eq!(event.body, None, "{case}");
        }
    }

    #[tokio::test]
    async fn an_alert_about_a_failed_thread_post_skips_the_thread() {
        let (rig, _keep) = lane("alert-home", EN, Some(THREAD), None, Posted::Confirmed).await;
        rig.lanes
            .alert_home("a-1", "report not posted", "report a-1#2: 403", true)
            .await;
        assert_eq!(rig.posts(), NO_POSTS);
        assert_eq!(rig.event().destinations, [HOME_DESTINATION]);
    }

    /// A lane with no thread has nowhere to post the last words of a turn that made no report:
    /// Cataly hears them with its next wake, unmarked by any thread, and the owner's room gets no
    /// post.
    #[tokio::test]
    async fn a_lane_without_a_thread_hands_its_last_words_to_cataly() {
        let origin = format!("discord:{ROOM}/100000000000000099");
        let (rig, _keep) = lane(
            "words-threadless",
            EN,
            None,
            Some(&origin),
            Posted::Confirmed,
        )
        .await;
        let turn = super::super::life::Turn {
            after: 0,
            until: crate::sys::now_ms(),
            words: "Waiting on the deploy window.".into(),
            assistant: None,
        };
        rig.lanes
            .keep("a-1", |rec| rec.handle = Some("child".into()))
            .await;
        rig.lanes.turn_words("a-1", "child", turn).await;
        assert_eq!(rig.posts(), NO_POSTS);
        let event = rig.event();
        assert_eq!(event.kind, "work.message");
        assert!(!event.urgent, "it waits for Cataly's next wake");
        let field = |name| crate::jobs::event::field(event.fields.as_deref(), name);
        assert_eq!(field("turn").as_deref(), Some("ended"));
        assert_eq!(field("thread"), None);
        assert_eq!(event.body.as_deref(), Some("Waiting on the deploy window."));
    }

    /// With no lead configured, urgent notices still reach the owner.
    #[tokio::test]
    async fn owner_alerts_off_sends_non_urgent_alerts_to_the_lead() {
        let off = "[hub]\nlanguage = \"en\"\n[lanes]\nowner_alerts = false\n";
        let (rig, _keep) = lane("alert-quiet", off, Some(THREAD), None, Posted::Confirmed).await;
        rig.lanes
            .alert("a-1", "goal not set", "refused", false)
            .await;
        assert_eq!(rig.posts(), NO_POSTS);
        let quiet = rig.event();
        assert_eq!(quiet.destinations, NOWHERE);
        let to = |e: &crate::store::NewEvent| crate::jobs::event::field(e.fields.as_deref(), "to");
        assert_eq!(to(&quiet).as_deref(), Some("lead"));
        rig.emitted.lock().unwrap().clear();
        rig.lanes.alert("a-1", "start held", "why", true).await;
        assert_eq!(rig.posts().len(), 1, "an urgent one reaches the thread");
        let urgent = rig.event();
        assert_eq!(urgent.destinations, NOWHERE);
        assert_eq!(to(&urgent).as_deref(), Some("owner"));
    }

    #[tokio::test]
    async fn owner_alerts_route_by_configuration_not_lead_liveness() {
        // owner_alerts, lead configured, recipients for [ordinary, urgent].
        let cases = [
            (true, true, ["owner", "owner"]),
            (true, false, ["owner", "owner"]),
            (false, true, ["lead", "lead"]),
            (false, false, ["lead", "owner"]),
        ];
        for (on, configured, recipients) in cases.into_iter().chain(cases.into_iter().rev()) {
            let mut config = format!("[work]\nowner_alerts = {on}\n");
            if configured {
                config.push_str("[cataly]\nmodel = \"fake/chat\"\nautostart = false\n");
            }
            let (rig, _keep) = lane(
                "alert-route",
                &config,
                Some(THREAD),
                None,
                Posted::Confirmed,
            )
            .await;
            let inputs = [(false, false), (false, true), (true, false), (true, true)];
            for (urgent, home) in inputs.into_iter().chain(inputs.into_iter().rev()) {
                rig.emitted.lock().unwrap().clear();
                rig.fake.posts.lock().unwrap().clear();
                if home {
                    rig.lanes
                        .alert_home("a-1", "post failed", "why", urgent)
                        .await;
                } else {
                    rig.lanes.alert("a-1", "start held", "why", urgent).await;
                }
                let event = rig.event();
                let to = crate::jobs::event::field(event.fields.as_deref(), "to");
                let expected = recipients[usize::from(urgent)];
                assert_eq!(to.as_deref(), Some(expected));
                assert_eq!(event.urgent, urgent);
                assert_eq!(rig.posts().len(), usize::from(expected == "owner" && !home));
                if expected == "owner" && home {
                    assert_eq!(event.destinations, [HOME_DESTINATION]);
                } else {
                    assert_eq!(event.destinations, NOWHERE);
                }
            }
        }
    }

    /// The owner reads plain words in his language; the facts stay in the event log.
    #[tokio::test]
    async fn a_korean_owner_reads_the_alert_in_plain_korean() {
        let (rig, _keep) = lane(
            "alert-ko",
            "[hub]\nlanguage = \"ko\"\n",
            Some(THREAD),
            None,
            Posted::Confirmed,
        )
        .await;
        rig.lanes
            .alert("a-1", "held by a dialog", "select 01a230cd", true)
            .await;
        let posted = &rig.posts()[0].1;
        assert_eq!(*posted, "a-1: 확인 창의 답을 기다리고 있습니다.");
        let event = rig.event();
        assert_eq!(event.text, *posted);
        let detail = crate::jobs::event::field(event.fields.as_deref(), "detail").unwrap();
        assert_eq!(detail, "select 01a230cd");
        rig.emitted.lock().unwrap().clear();
        rig.lanes
            .alert("a-1", "goal not set", "goal not set: refused", true)
            .await;
        assert_eq!(
            rig.posts()[1].1,
            "a-1: OMP가 목표를 받지 않아 목표 없이 진행합니다."
        );
    }

    /// The cost cap's words keep the ways to go on, each on its own line under the 400-character
    /// cut of a post, with the longest work session key.
    #[test]
    fn the_cost_cap_alert_keeps_its_steps_with_a_long_key() {
        let key = "k".repeat(61);
        for language in [Language::Korean, Language::English] {
            let words = said(&key, "cost cap reached").into_words(language);
            assert_eq!(words.lines().count(), 3, "{words}");
            assert!(
                words.lines().all(|l| l.chars().count() < TEXT_MAX),
                "{words}"
            );
            for step in ["session.maxCost", "--max-cost", "cataly config reload"] {
                assert!(words.contains(step), "{step}: {words}");
            }
        }
    }
}
