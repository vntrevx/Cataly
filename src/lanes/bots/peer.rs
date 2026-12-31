//! Bot Hub's peer API. Cataly is one registered peer: Bot Hub alone decides which bots it may ask,
//! and keeps their queues and limits. A request's key names its job there, so asking again after a
//! lost answer finds that job instead of starting a second one.

use std::collections::BTreeMap;
use std::time::Duration;

use hyper::Method;
use hyper::header::{AUTHORIZATION, HeaderValue};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::config::session::Bothub;
use crate::relay::http::{self, Kind, Outcome, Policy, Request, Response};
use crate::sys::{fs, secrets};

/// The most Bot Hub takes in one request, in bytes.
pub(super) const REQUEST_BYTES: usize = 32 * 1024;
/// The longest Bot Hub lets a request wait for its bot, in seconds.
const WAIT_SECONDS: u32 = 24 * 60 * 60;
const KEY_BYTES: u64 = 256;
const CONFIG_BYTES: u64 = 256 * 1024;

/// Why Bot Hub gave nothing to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Failure {
    /// It cannot be reached, or its answer was lost: the same request may go again.
    Away(String),
    /// It is there but cannot take the request now, with this code: the same one may go again.
    Later(String),
    /// It said no, with this code.
    Refused(String),
}

impl Failure {
    pub(super) fn why(&self) -> String {
        match self {
            Self::Away(why) => format!("Bot Hub does not answer: {why}"),
            Self::Later(code) => format!("Bot Hub cannot take it now: {code}"),
            Self::Refused(code) => format!("Bot Hub refused: {code}"),
        }
    }
}

/// Whether this is one of Bot Hub's own codes. Prose can hold anything, and a code is shown.
fn is_code(text: &str) -> bool {
    text.len() <= 80
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn coded<'de, D: Deserializer<'de>>(from: D) -> Result<Option<String>, D::Error> {
    let reason = Option::<String>::deserialize(from)?;
    Ok(reason.map(|r| {
        if is_code(&r) {
            r
        } else {
            "other_reason".into()
        }
    }))
}

/// One bot Bot Hub lets Cataly ask.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct Route {
    #[serde(default)]
    pub(super) configured: bool,
    #[serde(default)]
    peer: bool,
    #[serde(default, deserialize_with = "coded")]
    pub(super) paused: Option<String>,
    #[serde(default)]
    pub(super) queued: u64,
    #[serde(default)]
    pub(super) in_flight: u64,
    /// The owner's own limit on requests to this bot in 5 hours, and how many went out.
    pub(super) dispatch_cap_5h: Option<u64>,
    pub(super) dispatches_5h: Option<u64>,
}

impl Route {
    /// Peer workers reserve their own jobs. Only the built-in dispatcher checks this cap.
    pub(super) fn limit(&self) -> Option<u64> {
        self.dispatch_cap_5h.filter(|_| !self.peer)
    }

    /// The 5-hour limit, once it is used up.
    pub(super) fn used_up(&self) -> Option<u64> {
        self.limit()
            .filter(|cap| self.dispatches_5h.is_some_and(|sent| sent >= *cap))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Job {
    pub(super) id: String,
    state: String,
    sent_at: Option<i64>,
    output: Option<String>,
    #[serde(default, deserialize_with = "coded")]
    error: Option<String>,
}

impl Job {
    /// It waits in Bot Hub and has not gone to the bot.
    pub(super) fn waiting(&self) -> bool {
        self.state == "queued"
    }

    /// When Bot Hub handed it to the bot's own program (ms).
    pub(super) fn sent_ms(&self) -> Option<i64> {
        self.sent_at.map(|s| s.saturating_mul(1000))
    }

    /// How it ended, once it did: the answer, or the code of what went wrong.
    pub(super) fn ended(self) -> Option<Result<String, String>> {
        match self.state.as_str() {
            "queued" | "sending" | "running" => None,
            "completed" => Some(
                self.output
                    .filter(|o| !o.trim().is_empty())
                    .ok_or_else(|| "empty_answer".into()),
            ),
            "failed" | "blocked" => Some(Err(self.error.unwrap_or(self.state))),
            state if is_code(state) => Some(Err(self.state)),
            _ => Some(Err("other_reason".into())),
        }
    }
}

pub(super) fn authorization(bothub: &Bothub) -> Result<HeaderValue, Failure> {
    let missing = || Failure::Refused("peer_key_unavailable".into());
    let bytes = fs::read_private(&bothub.key, KEY_BYTES)
        .map_err(|_| missing())?
        .ok_or_else(missing)?;
    let token = std::str::from_utf8(&bytes).unwrap_or_default().trim();
    if token.is_empty() {
        return Err(missing());
    }
    secrets::learn(token);
    let mut header = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| missing())?;
    header.set_sensitive(true);
    Ok(header)
}

/// Bot Hub's own code for a refusal.
fn code(answer: &Response) -> Option<String> {
    let body: Value = serde_json::from_slice(&answer.body).ok()?;
    let code = body.pointer("/error/code")?.as_str()?;
    is_code(code).then(|| code.to_string())
}

async fn post<T: DeserializeOwned>(
    bothub: &Bothub,
    path: &str,
    body: &Value,
) -> Result<T, Failure> {
    let request = Request {
        method: Method::POST,
        path,
        headers: vec![(AUTHORIZATION, authorization(bothub)?)],
        json: Some(body.to_string().into()),
        kind: Kind::Single,
    };
    let mut named = None;
    let outcome = http::call(
        &bothub.base,
        &request,
        Policy::poll(Duration::ZERO),
        |answer| named = code(answer),
    )
    .await;
    let why = match outcome {
        Outcome::Done(answer) => {
            return serde_json::from_slice(&answer.body)
                .map_err(|_| Failure::Away("its answer could not be read".into()));
        }
        Outcome::Rejected(answer) => {
            return Err(Failure::Refused(
                named.unwrap_or_else(|| format!("http_{}", answer.status)),
            ));
        }
        Outcome::RateLimited(_) => "too many requests".into(),
        Outcome::Uncertain(why) | Outcome::Failed(why) => why,
    };
    Err(match named {
        // A terminal code still counts when it comes with a retryable HTTP status.
        Some(code) if super::words::stops_request(&code) || code == "uncertain" => {
            Failure::Refused(code)
        }
        // These 503s need the owner to fix the configuration.
        Some(code)
            if matches!(
                code.as_str(),
                "not_configured" | "wrong_provider" | "gemini_gateway_auth" | "modu_gateway_auth"
            ) =>
        {
            Failure::Refused(code)
        }
        Some(code) => Failure::Later(code),
        None => Failure::Away(why),
    })
}

/// The bots Cataly may ask, by their Bot Hub names.
pub(super) async fn routes(bothub: &Bothub) -> Result<BTreeMap<String, Route>, Failure> {
    post(bothub, "/hub_status", &json!({})).await
}

pub(super) async fn ask(
    bothub: &Bothub,
    key: &str,
    bot: &str,
    prompt: &str,
) -> Result<Job, Failure> {
    let body = json!({
        "key": key, "model": bot, "prompt": prompt, "ttl_seconds": WAIT_SECONDS,
    });
    post(bothub, "/hub_delegate", &body).await
}

pub(super) async fn job(bothub: &Bothub, id: &str) -> Result<Job, Failure> {
    post(bothub, "/hub_result", &json!({ "id": id })).await
}

pub(super) async fn cancel(bothub: &Bothub, id: &str) -> Result<Job, Failure> {
    post(bothub, "/hub_cancel", &json!({ "id": id })).await
}

/// The name the owner already gave a bot in Bot Hub on this machine; a Dot has one.
pub(super) fn given_name(bothub: &Bothub, bot: &str) -> Option<String> {
    let bytes =
        fs::read_private(&bothub.key.with_file_name("config.json"), CONFIG_BYTES).ok()??;
    let config: Value = serde_json::from_slice(&bytes).ok()?;
    let name = config.get(bot)?.get("dot")?.as_str()?.trim();
    (!name.is_empty() && !name.contains(char::is_control)).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(value: Value) -> Job {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_job_ends_with_its_answer_or_the_code_of_what_went_wrong() {
        for state in ["queued", "sending", "running"] {
            assert_eq!(job(json!({ "id": "1", "state": state })).ended(), None);
        }
        let ended = |value: Value| job(value).ended().unwrap();
        assert_eq!(
            ended(json!({ "id": "1", "state": "completed", "output": "hi" })),
            Ok("hi".into())
        );
        assert_eq!(
            ended(json!({ "id": "1", "state": "completed", "output": " " })),
            Err("empty_answer".into())
        );
        assert_eq!(
            ended(json!({ "id": "1", "state": "blocked", "error": "dots_not_active" })),
            Err("dots_not_active".into())
        );
        // Only a code is shown to the owner.
        assert_eq!(
            ended(json!({ "id": "1", "state": "failed", "error": "see /home/me/key: abc" })),
            Err("other_reason".into())
        );
        assert_eq!(
            ended(json!({ "id": "1", "state": "Gave up." })),
            Err("other_reason".into())
        );
        // A state that holds the bot says more than the provider's own code.
        assert_eq!(
            ended(json!({ "id": "1", "state": "quota_exhausted", "error": "gemini_limit" })),
            Err("quota_exhausted".into())
        );
    }

    #[test]
    fn the_limit_counts_only_once_it_is_used_up() {
        let route = |sent: Value| -> Route {
            serde_json::from_value(json!({ "dispatch_cap_5h": 25, "dispatches_5h": sent })).unwrap()
        };
        assert_eq!(route(json!(24)).used_up(), None);
        assert_eq!(route(json!(25)).used_up(), Some(25));
        assert_eq!(route(Value::Null).used_up(), None);
    }

    #[test]
    fn a_hold_stays_one_whatever_its_reason() {
        let paused = |why: Value| -> Option<String> {
            serde_json::from_value::<Route>(json!({ "paused": why }))
                .unwrap()
                .paused
        };
        assert_eq!(
            paused(json!("quota_exhausted")).as_deref(),
            Some("quota_exhausted")
        );
        assert_eq!(
            paused(json!("Ask me first.")).as_deref(),
            Some("other_reason")
        );
        assert_eq!(paused(Value::Null), None);
    }
}
