//! A fake Bot Hub on loopback only: the peer calls Cataly makes (`hub_status`, `hub_delegate`,
//! `hub_result`, `hub_cancel`) with its key. `dots` and `modu` are connected, `muse` is switched
//! off. A repeated key finds its job again, as there. A job is answered at once with the last line
//! of its request, unless the test says how it goes for that line.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::sync::watch;

const KEY: &str = "fake-peer-key-0123456789abcdef";

struct Job {
    key: Value,
    words: String,
    /// How it goes, when not answered at once.
    goes: Option<Value>,
    /// How often Cataly has looked at it.
    looks: usize,
}

#[derive(Default)]
struct State {
    /// A job's place here is its ID.
    jobs: Vec<Job>,
    /// Last line -> how the next jobs with it go.
    script: HashMap<String, VecDeque<Value>>,
    /// Last line -> the code the next request with it is refused with.
    refusals: HashMap<String, String>,
    /// Why `modu` is on hold.
    paused: Option<String>,
    /// The call whose answers wait, and how many do.
    hold: Option<(String, watch::Receiver<()>)>,
    held: usize,
}

pub struct FakeBothub {
    port: u16,
    state: Arc<Mutex<State>>,
}

/// The answers held by [`FakeBothub::hold`] go out when this is dropped.
pub struct Held {
    _release: watch::Sender<()>,
}

impl FakeBothub {
    pub fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        continue;
                    };
                    let state = Arc::clone(&shared);
                    tokio::spawn(async move {
                        let service = service_fn(move |req| answer(req, Arc::clone(&state)));
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    });
                }
            });
        });
        Self { port, state }
    }

    /// The config lines that connect the hub to this fake.
    pub fn config(&self, hub: &super::TestHub) -> String {
        let key = hub.private_file("peer-cataly.key", KEY);
        format!(
            "[cataly.bothub]\nurl = \"http://127.0.0.1:{}\"\nkey_file = {}\n",
            self.port,
            super::toml_path(&key)
        )
    }

    /// The next job whose last line is `words` goes like this: the fields of its `hub_result`.
    pub fn goes(&self, words: &str, job: Value) {
        let mut s = self.state.lock().unwrap();
        s.script.entry(words.into()).or_default().push_back(job);
    }

    /// The jobs with `words` go like this from now on.
    pub fn now(&self, words: &str, job: Option<&Value>) {
        let mut s = self.state.lock().unwrap();
        let jobs = s.jobs.iter_mut().filter(|j| j.words == words);
        jobs.for_each(|j| j.goes = job.cloned());
    }

    /// The jobs with `words` that did not end are answered now.
    pub fn finish(&self, words: &str) {
        self.now(words, None);
    }

    /// How often Cataly has looked at the jobs with `words`.
    pub fn looks(&self, words: &str) -> usize {
        let s = self.state.lock().unwrap();
        let jobs = s.jobs.iter().filter(|j| j.words == words);
        jobs.map(|j| j.looks).sum()
    }

    /// The next request whose last line is `words` is refused with `code`.
    pub fn refuse(&self, words: &str, code: &str) {
        let mut s = self.state.lock().unwrap();
        s.refusals.insert(words.into(), code.into());
    }

    /// Puts `modu` on hold for this reason, or lifts the hold.
    pub fn pause(&self, why: Option<&str>) {
        self.state.lock().unwrap().paused = why.map(str::to_string);
    }

    /// The keys of the jobs whose last line is `words`.
    pub fn asked(&self, words: &str) -> Vec<Value> {
        let s = self.state.lock().unwrap();
        let jobs = s.jobs.iter().filter(|j| j.words == words);
        jobs.map(|j| j.key.clone()).collect()
    }

    /// Every answer to `call` waits from now on, until what this returns is dropped.
    pub fn hold(&self, call: &str) -> Held {
        let (release, wait) = watch::channel(());
        self.state.lock().unwrap().hold = Some((call.into(), wait));
        Held { _release: release }
    }

    /// How many answers wait now.
    pub fn held(&self) -> usize {
        self.state.lock().unwrap().held
    }
}

fn reply(status: u16, body: &Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

fn refused(status: u16, code: &str) -> Response<Full<Bytes>> {
    reply(
        status,
        &json!({ "error": { "code": code, "message": "scripted" } }),
    )
}

async fn answer(
    req: Request<Incoming>,
    state: Arc<Mutex<State>>,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let call = req.uri().path().trim_matches('/').to_string();
    let known = req
        .headers()
        .get("authorization")
        .is_some_and(|v| *v == format!("Bearer {KEY}"));
    let body = req.into_body().collect().await?.to_bytes();
    if !known {
        return Ok(refused(401, "unauthorized"));
    }
    let body: Value = serde_json::from_slice(&body).unwrap();
    let (response, hold) = {
        let mut s = state.lock().unwrap();
        let response = respond(&mut s, &call, &body);
        let hold = s.hold.as_ref().filter(|(held, _)| call.ends_with(held));
        let hold = hold.map(|(_, wait)| wait.clone());
        s.held += usize::from(hold.is_some());
        (response, hold)
    };
    if let Some(mut wait) = hold {
        let _ = wait.changed().await;
        state.lock().unwrap().held -= 1;
    }
    Ok(response)
}

fn respond(s: &mut State, call: &str, body: &Value) -> Response<Full<Bytes>> {
    match call {
        "peer/hub_status" => {
            let route = |on: bool, paused: Option<&str>| {
                json!({ "configured": on, "paused": paused, "dispatch_cap_5h": 25,
                    "dispatches_5h": 0, "queued": 0, "in_flight": 0 })
            };
            let bots = json!({ "dots": route(true, None), "modu": route(true, s.paused.as_deref()),
                "muse": route(false, None) });
            reply(200, &bots)
        }
        "peer/hub_delegate" => delegate(s, body),
        "peer/hub_result" => {
            let id = body["id"].as_str().unwrap();
            let job = &mut s.jobs[id.parse::<usize>().unwrap()];
            job.looks += 1;
            let mut now = job.goes.clone().unwrap_or_else(
                || json!({ "state": "completed", "output": format!("답: {}", job.words) }),
            );
            now["id"] = json!(id);
            reply(200, &now)
        }
        "peer/hub_cancel" => reply(200, &json!({ "id": body["id"], "state": "cancelled" })),
        _ => refused(404, "not_found"),
    }
}

fn delegate(s: &mut State, body: &Value) -> Response<Full<Bytes>> {
    let words = body["prompt"].as_str().unwrap().lines().last().unwrap();
    if let Some(code) = s.refusals.remove(words) {
        return refused(409, &code);
    }
    let known = s.jobs.iter().position(|j| j.key == body["key"]);
    let id = known.unwrap_or_else(|| {
        let goes = s.script.get_mut(words).and_then(VecDeque::pop_front);
        s.jobs.push(Job {
            key: body["key"].clone(),
            words: words.into(),
            goes,
            looks: 0,
        });
        s.jobs.len() - 1
    });
    reply(200, &json!({ "id": id.to_string(), "state": "queued" }))
}
