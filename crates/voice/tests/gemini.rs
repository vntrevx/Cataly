//! Gemini Live end to end against the fake Gemini server: the setup and key, a spoken exchange with
//! the speech model's own tool calls, search and token billing, the summary through
//! `generateContent`, resumption on a new connection at `goAway`, a refused setup, a cancelled call
//! and the playback proof of a reply from Cataly.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    missing_docs,
    clippy::cast_precision_loss,
    clippy::too_many_lines
)]

#[path = "../../../tests/support/gemini.rs"]
mod gemini;
#[path = "../../../tests/support/realtime.rs"]
mod realtime;
#[path = "../../../tests/support/voice_host.rs"]
mod voice_host;

use std::sync::Arc;
use std::time::Duration;

use cataly_voice::link::GEMINI_PATH;
use cataly_voice::settings::starting::gemini as s;
use cataly_voice::{CallAudio, Control, Provider, Reply, Settings, Transport};
use gemini::Script;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use voice_host::{FakeHost, frame};

const TEXT: u64 = 222;
const KEY: &str = "gemini-test-key";

fn settings(base: &str) -> Settings {
    Settings {
        guild: 1,
        owner: 10,
        voice_channel: 111,
        text_channel: TEXT,
        speech_model: s::SPEECH_MODEL.into(),
        summary_model: s::SUMMARY_MODEL.into(),
        voice: s::VOICE.into(),
        summary_prices: s::SUMMARY_PRICES,
        search_price: s::SEARCH_PRICE,
        provider: Provider::Gemini {
            live_prices: s::LIVE_PRICES,
        },
        preferences: String::new(),
        zone: "UTC".into(),
        daily_cap: Duration::from_mins(30),
        total_cap: Duration::ZERO,
        spending_cap_usd: 3.0,
        idle_close: Duration::from_secs(120),
        wake_dbfs: -45.0,
        speech_price_per_minute: None,
        transport: Transport::WebSocket,
        api_base: base.to_string(),
    }
}

struct Harness {
    host: Arc<FakeHost>,
    server: gemini::Server,
    owner: mpsc::Sender<Vec<i16>>,
    play: mpsc::Receiver<Vec<i16>>,
    presence: watch::Sender<Option<u64>>,
    control: mpsc::Sender<Control>,
    _stop: watch::Sender<bool>,
    task: JoinHandle<Result<(), String>>,
    n: usize,
    played: usize,
}

async fn harness(script: Script, host: Arc<FakeHost>) -> Harness {
    let server = gemini::start(script).await;
    let (owner, owner_rx) = mpsc::channel(1024);
    let (play_tx, play) = mpsc::channel(4096);
    let (presence, presence_rx) = watch::channel(None);
    let (control, control_rx) = mpsc::channel(8);
    let (stop, stop_rx) = watch::channel(false);
    let task = tokio::spawn(cataly_voice::run_with_audio(
        Arc::new(settings(&server.base)),
        KEY.into(),
        Arc::clone(&host),
        CallAudio {
            owner: owner_rx,
            play: play_tx,
        },
        presence_rx,
        control_rx,
        stop_rx,
    ));
    Harness {
        host,
        server,
        owner,
        play,
        presence,
        control,
        _stop: stop,
        task,
        n: 0,
        played: 0,
    }
}

impl Harness {
    /// Feeds `ms` of the recording in real time, 20 ms frames.
    async fn speak(&mut self, ms: u32, loud: bool) {
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        for _ in 0..ms / 20 {
            tick.tick().await;
            self.owner.send(frame(loud, self.n)).await.unwrap();
            self.n += 1;
            while let Ok(f) = self.play.try_recv() {
                if f.iter().any(|&x| x != 0) {
                    self.played += 1;
                }
            }
        }
    }

    /// Feeds quiet audio until `cond` holds or `limit` passes.
    async fn until(&mut self, limit: Duration, mut cond: impl FnMut(&Self) -> bool) -> bool {
        let end = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < end {
            if cond(self) {
                return true;
            }
            self.speak(100, false).await;
        }
        cond(self)
    }

    fn log(&self) -> std::sync::MutexGuard<'_, gemini::Log> {
        realtime::lock(&self.server.log)
    }

    fn messages(&self, kind: &str) -> Vec<Value> {
        self.log().messages_of(kind)
    }

    fn responses(&self) -> Vec<Value> {
        self.messages("toolResponse")
            .iter()
            .flat_map(|r| {
                r["functionResponses"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .collect()
    }

    fn posted(&self, needle: &str) -> Option<String> {
        realtime::lock(&self.host.seen)
            .posts
            .iter()
            .find(|(c, p)| *c == TEXT && p.contains(needle))
            .map(|(_, p)| p.clone())
    }

    async fn status(&self) -> cataly_voice::VoiceStatus {
        let (tx, rx) = oneshot::channel();
        self.control.send(Control::Status(tx)).await.unwrap();
        rx.await.unwrap()
    }
}

/// One turn's usage as the fake reports it, at the starting prices: 800 audio and 200 text tokens
/// in, 500 audio tokens out.
fn turn_usd() -> f64 {
    let p = s::LIVE_PRICES;
    (800.0 * p.audio_input + 200.0 * p.text_input + 500.0 * p.audio_output) / 1e6
}

/// The fake refuses what Gemini would, so an undocumented field fails here first.
#[test]
fn strict_fake_refuses_undocumented_messages() {
    let setup = json!({"setup": {"model": "models/gemini-4-live"}});
    assert_eq!(gemini::invalid(&setup, true), None);
    assert!(gemini::invalid(&json!({"setup": {"model": "gemini-4-live"}}), true).is_some());
    assert!(
        gemini::invalid(
            &json!({"setup": {"model": "models/m", "voice": "Kore"}}),
            true
        )
        .is_some()
    );
    assert!(gemini::invalid(&setup, false).is_some(), "setup only first");
    let audio = json!({"realtimeInput": {"audio": {"data": "AA==", "mimeType": "audio/pcm"}}});
    assert_eq!(gemini::invalid(&audio, false), None);
    assert!(
        gemini::invalid(
            &json!({"realtimeInput": {"audio": {"data": "AA=="}, "text": "hi"}}),
            false
        )
        .is_some()
    );
    let response = |r: Value| json!({"toolResponse": {"functionResponses": [r]}});
    assert_eq!(
        gemini::invalid(
            &response(json!({"id": "a", "name": "n", "response": {}})),
            false
        ),
        None
    );
    assert!(gemini::invalid(&response(json!({"id": "a", "response": {}})), false).is_some());
    assert!(
        gemini::invalid(
            &response(json!({"id": "a", "name": "n", "response": "x"})),
            false
        )
        .is_some()
    );
    assert!(gemini::invalid(&json!({"type": "session.close"}), false).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exchange_with_tools_search_and_summary() {
    let script = Script {
        reply_ms: 300,
        turn_ms: 200,
        tools: vec![
            (
                "pass_to_cataly".into(),
                json!({"request": "check `the` build", "high_risk": false}),
            ),
            (
                "read_status".into(),
                json!({"parts": ["work"], "early_update": false}),
            ),
        ],
        search: vec!["main build status".into()],
        ..Script::default()
    };
    let host = FakeHost::new();
    let mut h = harness(script, Arc::clone(&host)).await;
    h.presence.send(Some(1)).unwrap();
    assert!(
        h.until(Duration::from_secs(10), |h| h.played > 0).await,
        "the greeting is spoken"
    );
    let greeting = h.messages("clientContent");
    assert_eq!(greeting.len(), 1);
    assert_eq!(greeting[0]["turns"][0]["role"], "user");
    assert_eq!(greeting[0]["turnComplete"], true);
    assert_eq!(h.status().await.provider, "gemini");

    h.speak(600, true).await;
    assert!(
        h.until(Duration::from_secs(10), |h| h.responses().len() == 2)
            .await,
        "both calls answered: {:?}",
        h.log().messages
    );
    {
        let log = h.log();
        assert!(log.rejected.is_empty(), "{:?}", log.rejected);
        assert_eq!(log.stray_responses, Vec::<String>::new());
        let setup = &log.setups[0];
        assert_eq!(setup["model"], "models/gemini-4-live");
        assert_eq!(
            setup["generationConfig"]["responseModalities"],
            json!(["AUDIO"])
        );
        assert_eq!(
            setup["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
            "Kore"
        );
        assert_eq!(setup["tools"][0], json!({"googleSearch": {}}));
        assert_eq!(
            setup["tools"][1]["functionDeclarations"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(setup["sessionResumption"], json!({}));
        assert_eq!(
            setup["contextWindowCompression"],
            json!({"slidingWindow": {}})
        );
        assert!(setup["inputAudioTranscription"].is_object());
        assert!(setup["outputAudioTranscription"].is_object());
        assert_eq!(log.requests[0], (GEMINI_PATH.to_string(), KEY.to_string()));
        assert_ne!(log.input_bytes[0].len(), 0);
        assert!(log.mime.iter().all(|m| m == "audio/pcm;rate=24000"));
    }
    let responses = h.responses();
    let pass = responses.iter().find(|r| r["id"] == "fc_0").unwrap();
    assert_eq!(pass["name"], "pass_to_cataly");
    assert_eq!(pass["response"]["delivered"], true);
    let status = responses.iter().find(|r| r["id"] == "fc_1").unwrap();
    assert_eq!(status["name"], "read_status");
    assert_eq!(status["response"]["ok"], true);
    {
        let seen = realtime::lock(&host.seen);
        assert_eq!(seen.passes.len(), 1);
        assert!(
            seen.passes[0].1.contains("check the build"),
            "request cleaned"
        );
        assert!(seen.holds.is_empty(), "{:?}", seen.holds);
    }

    // The owner leaves: Gemini's session ends with its connection, and the summary follows.
    h.speak(300, false).await;
    h.presence.send(None).unwrap();
    assert!(
        h.until(Duration::from_secs(10), |h| h
            .posted("Voice session summary")
            .is_some())
            .await
    );
    let post = h.posted("Voice session summary").unwrap();
    assert!(post.contains("Owner asked for the build status."), "{post}");
    assert!(
        !post.contains("thinking it over"),
        "thought parts are not the summary"
    );
    assert_eq!(
        post.matches("web search: completed").count(),
        1,
        "a repeated grounding is one search: {post}"
    );
    assert!(post.contains("Estimated cost today:"), "{post}");
    {
        let log = h.log();
        let (path, body) = &log.summaries[0];
        assert_eq!(
            path,
            &format!("/v1beta/models/{}:generateContent", s::SUMMARY_MODEL)
        );
        assert!(
            body["contents"][0]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .contains("check the build")
        );
        assert!(
            log.requests.iter().any(|(p, k)| p == path && k == KEY),
            "the summary carries the key in x-goog-api-key"
        );
    }
    // Spending: whole turns of live usage, one search and the summary, nothing else.
    let spent: f64 = realtime::lock(&host.seen).records.iter().map(|r| r.2).sum();
    let summary = (100.0 * s::SUMMARY_PRICES.input + 20.0 * s::SUMMARY_PRICES.output) / 1e6;
    let turns = (spent - s::SEARCH_PRICE - summary) / turn_usd();
    assert!(
        turns >= 2.0 - 1e-6 && (turns - turns.round()).abs() < 1e-6,
        "spent {spent} is not whole turns plus one search and the summary"
    );
    h.task.abort();
}

/// At `goAway` the session moves at the next checkpoint to a resumed connection; the usage the
/// announcement carried is billed, and the call goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_away_resumes_the_session_on_a_new_connection() {
    let script = Script {
        reply_ms: 200,
        turn_ms: 200,
        go_away_after_ms: Some(1500),
        ..Script::default()
    };
    let host = FakeHost::new();
    let mut h = harness(script, Arc::clone(&host)).await;
    h.presence.send(Some(1)).unwrap();
    assert!(
        h.until(Duration::from_secs(10), |h| h.log().setups.len() == 2)
            .await,
        "a second connection resumes the session"
    );
    {
        let log = h.log();
        assert_eq!(
            log.setups[1]["sessionResumption"],
            json!({"handle": gemini::FRESH_HANDLE}),
            "from the first checkpoint after goAway"
        );
        let mut first = log.setups[0].clone();
        first["sessionResumption"] = json!({"handle": gemini::FRESH_HANDLE});
        assert_eq!(first, log.setups[1], "the same setup, resumed");
        assert_eq!(log.requests[1].1, KEY);
    }
    // The call goes on over the new connection.
    h.speak(600, true).await;
    assert!(
        h.until(Duration::from_secs(5), |h| !h.log().input_bytes[1]
            .is_empty())
            .await
    );
    assert_eq!(h.status().await.state, "live");
    // The goAway's usage counts with whole turns.
    let go_away = gemini::GO_AWAY_AUDIO_TOKENS as f64 * s::LIVE_PRICES.audio_input / 1e6;
    let spent = |h: &Harness| -> f64 {
        realtime::lock(&h.host.seen)
            .records
            .iter()
            .map(|r| r.2)
            .sum()
    };
    assert!(
        h.until(Duration::from_secs(5), |h| spent(h) >= go_away + turn_usd())
            .await
    );
    let turns = (spent(&h) - go_away) / turn_usd();
    assert!(
        (turns - turns.round()).abs() < 1e-6,
        "spent {} is not whole turns plus the goAway's usage",
        spent(&h)
    );
    let seen = realtime::lock(&host.seen);
    assert!(seen.holds.is_empty(), "{:?}", seen.holds);
    assert_eq!(
        seen.records.iter().map(|r| r.1).sum::<u32>(),
        1,
        "one session across both connections"
    );
    drop(seen);
    let log = h.log();
    assert!(log.rejected.is_empty(), "{:?}", log.rejected);
    drop(log);
    h.task.abort();
}

/// A tool still running when its session ended answers no later session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_tool_result_reaches_no_later_session() {
    let script = Script {
        reply_ms: 200,
        turn_ms: 200,
        tools: vec![(
            "pass_to_cataly".into(),
            json!({"request": "check the build", "high_risk": false}),
        )],
        ..Script::default()
    };
    let host = FakeHost::new();
    let gate = Arc::new(tokio::sync::Notify::new());
    *realtime::lock(&host.pass_gate) = Some(Arc::clone(&gate));
    let mut h = harness(script, Arc::clone(&host)).await;
    h.presence.send(Some(1)).unwrap();
    assert!(h.until(Duration::from_secs(10), |h| h.played > 0).await);
    h.speak(600, true).await;
    assert!(
        h.until(Duration::from_secs(10), |h| realtime::lock(&h.host.seen)
            .gated
            == 1)
            .await,
        "the pass is running"
    );
    // The owner leaves and comes back: the first session ends, its summary goes out, and a new
    // session greets the owner while the old pass still waits.
    h.presence.send(None).unwrap();
    assert!(
        h.until(Duration::from_secs(10), |h| h
            .posted("Voice session summary")
            .is_some())
            .await
    );
    h.presence.send(Some(2)).unwrap();
    // Rejoining greets at once unless the summary was still finishing; then speech wakes it.
    if !h
        .until(Duration::from_secs(2), |h| h.log().setups.len() == 2)
        .await
    {
        h.speak(400, true).await;
    }
    assert!(
        h.until(Duration::from_secs(10), |h| h.log().setups.len() == 2)
            .await
    );
    gate.notify_one();
    assert!(
        h.until(Duration::from_secs(5), |h| realtime::lock(&h.host.seen)
            .passes
            .len()
            == 1)
            .await,
        "the old pass finished"
    );
    h.speak(1000, false).await;
    assert!(h.responses().is_empty(), "{:?}", h.responses());
    {
        let log = h.log();
        assert!(log.stray_responses.is_empty() && log.rejected.is_empty());
    }
    assert_eq!(realtime::lock(&host.seen).holds, Vec::<String>::new());
    assert_eq!(h.status().await.state, "live");
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_setup_holds_voice_with_the_provider_reason() {
    let script = Script {
        refuse_setup: Some((
            1008,
            "API key not valid. Please pass a valid API key.".into(),
        )),
        ..Script::default()
    };
    let host = FakeHost::new();
    let mut h = harness(script, Arc::clone(&host)).await;
    h.presence.send(Some(1)).unwrap();
    assert!(
        h.until(Duration::from_secs(10), |h| !realtime::lock(&h.host.seen)
            .holds
            .is_empty())
            .await
    );
    let hold = realtime::lock(&host.seen).holds[0].clone();
    assert!(
        hold.contains("1008") && hold.contains("API key not valid"),
        "{hold}"
    );
    h.task.abort();
}

/// A call Gemini cancels while it runs finishes, but its result is not sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_cancelled_while_it_runs_gets_no_result() {
    let script = Script {
        turn_ms: 300,
        tools: vec![(
            "pass_to_cataly".into(),
            json!({"request": "deploy", "high_risk": true}),
        )],
        cancel: Some(0),
        ..Script::default()
    };
    let host = FakeHost::new();
    let gate = Arc::new(tokio::sync::Notify::new());
    *realtime::lock(&host.pass_gate) = Some(Arc::clone(&gate));
    let mut h = harness(script, Arc::clone(&host)).await;
    h.presence.send(Some(1)).unwrap();
    assert!(h.until(Duration::from_secs(10), |h| h.played > 0).await);
    h.speak(1000, false).await;
    let greeted = h.played;
    h.speak(600, true).await;
    // The fake speaks after its cancellation; events arrive in order, so once that audio plays,
    // the cancellation was handled while the call still waits at the gate.
    assert!(
        h.until(Duration::from_secs(10), |h| h.played > greeted)
            .await
    );
    gate.notify_one();
    assert!(
        h.until(Duration::from_secs(5), |h| realtime::lock(&h.host.seen)
            .passes
            .len()
            == 1)
            .await,
        "the call ran"
    );
    h.speak(1000, false).await;
    assert!(h.responses().is_empty(), "{:?}", h.responses());
    let log = h.log();
    assert!(log.stray_responses.is_empty() && log.rejected.is_empty());
    drop(log);
    h.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lead_reply_counts_as_spoken_only_when_covered_and_played() {
    let reply = Reply {
        id: 7,
        request_id: "v1".into(),
        subject: "build".into(),
        text: "The build on main passed all checks and the release branch is ready.".into(),
        spoken: 0,
    };
    // Covered by the transcript, played and drained: spoken.
    let host = FakeHost::new();
    realtime::lock(&host.replies).insert(7, reply.clone());
    let script = Script {
        cover_turns: true,
        turn_ms: 600,
        ..Script::default()
    };
    let mut h = harness(script, Arc::clone(&host)).await;
    h.presence.send(Some(1)).unwrap();
    assert!(
        h.until(Duration::from_secs(15), |h| !realtime::lock(&h.host.seen)
            .spoken
            .is_empty())
            .await
    );
    assert_eq!(
        realtime::lock(&host.seen).spoken,
        vec![(7, reply.text.len())]
    );
    let turns = h.messages("clientContent");
    assert!(
        turns.iter().any(|t| t["turns"][0]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains(&reply.text)),
        "the piece went out as a user turn"
    );
    h.task.abort();

    // Played, but the transcript covers too little: never counted.
    let host = FakeHost::new();
    realtime::lock(&host.replies).insert(7, reply);
    let script = Script {
        cover_turns: false,
        turn_ms: 600,
        ..Script::default()
    };
    let mut h = harness(script, Arc::clone(&host)).await;
    h.presence.send(Some(1)).unwrap();
    assert!(
        h.until(Duration::from_secs(10), |h| h
            .messages("clientContent")
            .len()
            >= 2)
            .await
    );
    h.speak(4000, false).await;
    assert_eq!(realtime::lock(&host.seen).spoken, Vec::new());
    h.task.abort();
}
