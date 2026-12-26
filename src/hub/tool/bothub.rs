//! External jobs stay in Bothub's ledger. Only its peer grants define named lanes.

use std::time::Duration;

use hyper::Method;
use hyper::header::{AUTHORIZATION, HeaderValue};
use serde_json::{Map, Value, json};

use crate::config::session::Bothub;
use crate::hub::owner;
use crate::params as p;
use crate::relay::http::{self, Kind, Outcome, Policy, Request};
use crate::store::Store;
use crate::sys::{fs, secrets};

const UNKNOWN: &str = "Bothub outcome unconfirmed. Check bothub.jobs or bothub.result before doing more. Keep the original message and request_id.";
const KEY_ERROR: &str = "Bothub needs a private peer-cataly.key in its configured home";

fn authorization(peer: &Bothub) -> Result<HeaderValue, String> {
    let bytes = fs::read_private(&peer.key, 64)
        .map_err(|_| KEY_ERROR)?
        .ok_or(KEY_ERROR)?;
    let token = std::str::from_utf8(&bytes).map_err(|_| KEY_ERROR)?.trim();
    if token.len() != 43
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(KEY_ERROR.into());
    }
    secrets::learn(token);
    let mut header = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| KEY_ERROR)?;
    header.set_sensitive(true);
    Ok(header)
}

async fn post(peer: &Bothub, auth: &HeaderValue, path: &str, body: Value) -> Result<Value, String> {
    let req = Request {
        method: Method::POST,
        path,
        headers: vec![(AUTHORIZATION, auth.clone())],
        json: Some(body.to_string().into()),
        kind: Kind::Single,
    };
    match http::call(&peer.base, &req, Policy::poll(Duration::ZERO), |_| {}).await {
        Outcome::Done(reply) => serde_json::from_slice(&reply.body).map_err(|_| UNKNOWN.into()),
        Outcome::Rejected(reply) => {
            let error = serde_json::from_slice::<Value>(&reply.body).unwrap_or_default();
            let code = error
                .pointer("/error/code")
                .and_then(Value::as_str)
                .filter(|s| {
                    s.len() <= 80
                        && s.bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                })
                .unwrap_or("refused");
            Err(format!(
                "Bothub HTTP {}: {}",
                reply.status,
                secrets::mask_known(code)
            ))
        }
        Outcome::RateLimited(_) => Err("Bothub rate limited".into()),
        Outcome::Failed(_) => Err("Bothub peer unavailable. Nothing sent.".into()),
        Outcome::Uncertain(_) => Err(UNKNOWN.into()),
    }
}

async fn lanes(peer: &Bothub, auth: &HeaderValue) -> Result<Value, String> {
    let status = post(peer, auth, "/hub_status", json!({})).await?;
    let mut lanes = Map::new();
    lanes.insert(
        "bothub".into(),
        json!({"routing": "auto", "requires": "worker routing policy"}),
    );
    for (name, info) in status.as_object().ok_or(UNKNOWN)? {
        if name == "auto" || !info.get("configured").is_some_and(Value::is_boolean) {
            return Err(UNKNOWN.into());
        }
        lanes.insert(
            format!("bothub/{name}"),
            json!({
                "configured": info.get("configured"), "paused": info.get("paused"),
                "queued": info.get("queued"), "in_flight": info.get("in_flight"),
            }),
        );
    }
    Ok(Value::Object(lanes))
}

async fn assignment(store: &Store, input: &Value, op: &str) -> Result<owner::Word, String> {
    let word = owner::original_word(store, input).await?;
    if word.relay != "discord" {
        return Err("Bothub requires the owner's original Discord request".into());
    }
    owner::preflight(store, &word, op).await?;
    Ok(word)
}

pub(super) async fn dispatch(hub: &super::Hub, op: &str, input: &Value) -> Result<String, String> {
    let config = hub.config();
    let peer = config
        .lead
        .as_ref()
        .and_then(|lead| lead.bothub.as_ref())
        .ok_or("Bothub is not configured")?;
    run(peer, &hub.store, op, input).await
}

fn receipt(job: &Value) -> Result<Value, String> {
    let field = |key: &str| {
        job.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    if field("sender") != Some("cataly") {
        return Err(UNKNOWN.into());
    }
    Ok(json!({
        "id": field("id").ok_or(UNKNOWN)?, "model": field("model").ok_or(UNKNOWN)?,
        "state": field("state").ok_or(UNKNOWN)?, "requested_model": field("requested_model"),
        "created_at": job.get("created_at"), "workspace": field("workspace"),
        "error": field("error"), "output": field("output").map(secrets::mask_all),
    }))
}

async fn run(peer: &Bothub, store: &Store, op: &str, input: &Value) -> Result<String, String> {
    let auth = authorization(peer)?;
    let result = match op {
        "bothub.lanes" => lanes(peer, &auth).await?,
        "bothub.jobs" => {
            let page = post(peer, &auth, "/hub_jobs", json!({})).await?;
            let jobs = page.get("jobs").and_then(Value::as_array).ok_or(UNKNOWN)?;
            json!({"jobs":jobs.iter().map(receipt).collect::<Result<Vec<_>, _>>()?, "more":page.get("more")})
        }
        "bothub.delegate" => {
            let word = assignment(store, input, op).await?;
            let request = p::REQUEST_ID.need(input, 96, true)?;
            let name = p::NAME.need(input, 40, true)?;
            let prompt = p::TEXT.need(input, 32768, false)?;
            if prompt.len() > 32768 || secrets::mask_all(prompt) != prompt {
                return Err(
                    "Use a brief of at most 32768 bytes without secrets or private paths".into(),
                );
            }
            let model = if name == "bothub" {
                "auto"
            } else {
                // Reject aliases (including bothub/auto) before sending the brief.
                let available = lanes(peer, &auth).await?;
                name.strip_prefix("bothub/")
                    .filter(|_| available.get(name).is_some())
                    .ok_or("Unknown Bothub lane. Check bothub.lanes")?
            };
            let key = crate::config::sha256_hex(format!("{}:{request}", word.tag()).as_bytes());
            let job = post(
                peer,
                &auth,
                "/hub_delegate",
                json!({"key": key, "model": model, "prompt": prompt}),
            )
            .await?;
            let target = if model == "auto" {
                "requested_model"
            } else {
                "model"
            };
            if job.get(target).and_then(Value::as_str) != Some(model) {
                return Err(UNKNOWN.into());
            }
            receipt(&job)?
        }
        "bothub.result" | "bothub.cancel" => {
            let id = p::ID.need(input, 36, true)?;
            let path = if op == "bothub.cancel" {
                assignment(store, input, op).await?;
                "/hub_cancel"
            } else {
                "/hub_result"
            };
            let job = post(peer, &auth, path, json!({"id": id})).await?;
            if job.get("id").and_then(Value::as_str) != Some(id) {
                return Err(UNKNOWN.into());
            }
            receipt(&job)?
        }
        _ => return Err("Unknown Bothub operation".into()),
    };
    let text = result.to_string();
    if secrets::mask_known(&text) != text {
        return Err(UNKNOWN.into());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::relay::{OwnerWords, RelayWrite};

    fn response(body: &Value) -> String {
        let text = body.to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        )
    }

    #[tokio::test]
    async fn only_granted_names_and_explicit_hub_routing_reach_the_peer() {
        let (store, _writer, dir) = crate::store::tests::open_temp("bothub");
        store
            .relay(RelayWrite::Handed {
                relay: "discord".into(),
                room: "7".into(),
                message: "1".into(),
                seq: 1,
                target: crate::host::inbox::LEAD.into(),
                request_id: "r1".into(),
                digest: "d".into(),
                words: Some(OwnerWords::Lead {
                    text: "private context".into(),
                    original_owner_sent_ms: Some(crate::sys::now_ms()),
                    superkit_text: None,
                }),
            })
            .await
            .unwrap();
        let status = response(&json!({"alpha":{"configured":true}}));
        let id = "00000000-0000-0000-0000-000000000001";
        let job = json!({"id":id,"model":"alpha","sender":"cataly","state":"queued"});
        let token = "Q".repeat(43);
        let mut done = job.clone();
        done["state"] = json!("completed");
        done["output"] = json!(format!("result {token}"));
        let (base, seen) = http::tests::canned(vec![
            status.clone(),
            status.clone(),
            status,
            response(&job),
            String::new(),
            response(&done),
        ])
        .await;
        let peer = Bothub {
            base: http::Base::parse(&format!("http://{}/peer", base.authority())).unwrap(),
            key: dir.join("peer-cataly.key"),
        };
        let call = async |op: &str, args: &Value| run(&peer, &store, op, args).await;
        let mut args = json!({"request_id":"task", "name":"bothub/alpha", "text":"brief"});
        assert!(call("bothub.lanes", &args).await.is_err());
        fs::write_atomic(&peer.key, token.as_bytes()).unwrap();
        let list = call("bothub.lanes", &args).await.unwrap();
        assert!(list.contains("bothub/alpha") && list.contains("\"bothub\""));
        assert!(call("bothub.delegate", &args).await.is_err());
        args["message"] = json!("discord:7/1");
        args["name"] = json!("bothub/auto");
        assert!(call("bothub.delegate", &args).await.is_err());
        args["name"] = json!("bothub/alpha");
        assert!(call("bothub.delegate", &args).await.unwrap().contains(id));
        args["name"] = json!("bothub");
        assert_eq!(call("bothub.delegate", &args).await.unwrap_err(), UNKNOWN);
        let result = call("bothub.result", &json!({"id":id})).await.unwrap();
        assert!(result.contains("result") && !result.contains(&token));
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 6);
        let body = |i: usize| {
            serde_json::from_str::<Value>(requests[i].split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        assert!(requests[3].starts_with("POST /peer/hub_delegate "));
        assert!(requests[3].contains(&format!("Bearer {token}")));
        let key = body(3)["key"].clone();
        assert!(key.is_string());
        assert_eq!(body(3), json!({"key":key,"model":"alpha","prompt":"brief"}));
        assert_eq!(body(4), json!({"key":key,"model":"auto","prompt":"brief"}));
        assert!(requests[5].starts_with("POST /peer/hub_result "));
    }
}
