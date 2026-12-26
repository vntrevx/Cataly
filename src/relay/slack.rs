//! Slack (SLACK-01 to SLACK-10, SLACK-12, DISC-OUT-14): one installed app in Socket Mode, taking part
//! as its bot user. Slack's Events API delivers bot events to an app's Socket Mode connection, so no
//! public endpoint is needed.
//!
//! - Tokens (SLACK req. 35): one owner-only file holding `app=xapp-…` (opens the socket) and
//!   `api=xoxb-…`. Only the hub reads it.
//! - Start (SLACK req. 36): `auth.test` names the workspace and the account; 10 s, then unhealthy and
//!   tried again in the background. State is bound to (workspace/account, owner).
//! - Intake (SLACK req. 38-44): Socket Mode events for DMs, group DMs, mentions, and replies in
//!   threads the account posted in (thread memory: one room per thread, `<channel>:<root ts>`, whose
//!   position is the seen timestamp). Envelopes are acknowledged within 3 s only after durable
//!   admission or a deliberate drop; failed or timed-out admissions remain unacknowledged for Slack
//!   to redeliver. Dedupe uses the message's queue or hand-off record, not a newer room position.
//!   After start and every reconnect, remembered threads, DMs and known group DMs are read from
//!   their positions (200 at most, oldest first), alongside socket reads and durable admission.
//!   Each recovering room waits for its history before hand-off; other rooms keep running.
//!   Transient read failures reconnect; permanent read failures hold only the unreadable room.
//!   Own and bot messages are dropped; a reply whose
//!   channel or root disagrees with where it was read stops that read. Only allowlisted senders are
//!   admitted (owner decision 10: the owner alone by default).
//! - Posts (SLACK req. 45-47): a post answers in the request's thread and records that thread; the
//!   answer must carry the channel and a `digits.digits` timestamp, else it is uncertain. Uploads
//!   allocate a ticket whose URL must be https on exactly `files.slack.com` under Slack's upload path
//!   before any byte is sent. The receipt is `hourglass_flowing_sand`, replaced by
//!   `white_check_mark` once the answer is posted (SLACK req. 48).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, Weak};
use std::time::{Duration, Instant};

use futures_util::{SinkExt as _, StreamExt as _};
use hyper::Method;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::Value;
use slack_morphism::prelude::{
    SlackApiAppsConnectionOpenRequest, SlackApiConversationsHistoryRequest,
    SlackApiConversationsInfoRequest, SlackApiConversationsRepliesRequest, SlackApiFilesComplete,
    SlackApiFilesGetUploadUrlExternalRequest, SlackApiReactionsAddRequest,
    SlackApiReactionsRemoveRequest, SlackChannelId, SlackClientHttpApiUri, SlackFileId,
    SlackMessageResponseType, SlackReactionName, SlackTextFormat as _, SlackTs, SlackUserId,
};
use tokio::sync::{RwLock, watch};
use tokio_tungstenite::tungstenite::Message as Frame;

use super::http::{self, ApiError, Base, Kind, Policy, Request};
use super::intake::{self, Env, Round, Shared, Stop};
use super::superkit::Command;
use super::text::{self, Checks};
use super::usage_reset::Command as UsageReset;
use super::{Facts, Inbound, PartOutcome, Relay};
use crate::config::Config;
use crate::config::relays::slack_channel;
use crate::host::Runtime;
use crate::log;
use crate::store::Store;
use crate::store::lead::{LeadWrite, SuperkitSource};
use crate::store::relay::{Arrived, PositionRow, QueueRow, RelayWrite, slack_mpim_flag};
use crate::sys::backoff::Backoff;
use crate::sys::now_ms;

/// The relay's store key.
pub(crate) const NAME: &str = "slack";
const SEEN: &str = "hourglass_flowing_sand";
/// The real Web API; tests use a loopback base instead.
pub(crate) const API: &str = SlackClientHttpApiUri::SLACK_API_URI_STR;
/// Answer parts (Slack advises 4,000 characters per message).
const LIMIT: usize = 4000;
const IDENTITY_TIMEOUT: Duration = Duration::from_secs(10);
/// Envelopes are acknowledged within 3 s (SLACK req. 38); admission gets this much of it.
const ADMIT_WITHIN: Duration = Duration::from_millis(2500);
/// The remaining envelope budget: a stalled acknowledgement must not prevent a restart.
const ACK_WITHIN: Duration = Duration::from_millis(500);
const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
const FRAME_MAX: usize = 1024 * 1024;
/// Catch-up reads take this many messages at most per room (SLACK req. 39).
const CATCH_UP_MAX: u16 = 200;
/// Largest file uploaded; it is held in memory while it is sent.
pub(crate) const UPLOAD_MAX: u64 = 32 * 1024 * 1024;
/// How long an untagged thread reply whose thread is not recorded waits for posts in flight; well
/// inside [`ADMIT_WITHIN`].
const RECORD_WAIT: Duration = Duration::from_secs(1);
/// Jobs and intake use separate API clients. Share a rendezvous only for overlapping posts in
/// the same channel; a new thread's root isn't known until Slack confirms the post.
static POSTING: std::sync::Mutex<BTreeMap<String, Weak<RwLock<()>>>> =
    std::sync::Mutex::new(BTreeMap::new());

fn channel_posts(channel: &str) -> Arc<RwLock<()>> {
    let mut posts = POSTING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(active) = posts.get(channel).and_then(Weak::upgrade) {
        return active;
    }
    // Keep only live channels when adding a key, including after cancellation.
    posts.retain(|_, lock| lock.strong_count() != 0);
    let active = Arc::new(RwLock::new(()));
    posts.insert(channel.to_owned(), Arc::downgrade(&active));
    active
}

/// A `digits.digits` message timestamp.
pub(crate) fn valid_ts(ts: &str) -> bool {
    ts_seq(ts).is_some()
}

/// A timestamp as microseconds. At most 18 decimal digits, including padding, fit in `i64`.
pub(crate) fn ts_seq(ts: &str) -> Option<i64> {
    let (s, f) = ts.split_once('.')?;
    if s.is_empty() || s.len() > 12 || f.is_empty() || f.len() > 6 {
        return None;
    }
    let mut us = 0;
    for b in s.bytes().chain(f.bytes()) {
        if !b.is_ascii_digit() {
            return None;
        }
        us = us * 10 + i64::from(b - b'0');
    }
    for _ in f.len()..6 {
        us *= 10;
    }
    Some(us)
}

/// A position as a timestamp again.
fn seq_ts(seq: i64) -> String {
    format!(
        "{}.{:06}",
        seq.div_euclid(1_000_000),
        seq.rem_euclid(1_000_000)
    )
}

/// A room: `<channel>` or `<channel>:<thread root ts>`.
pub(crate) fn room_of(room: &str) -> Option<(&str, Option<&str>)> {
    match room.split_once(':') {
        Some((c, t)) if slack_channel(c) && valid_ts(t) => Some((c, Some(t))),
        None if slack_channel(room) => Some((room, None)),
        _ => None,
    }
}

/// Connection, response and token failures reconnect; they must not hold individual rooms.
fn retry_catch_up(error: &ApiError) -> bool {
    error
        .status
        .is_none_or(|status| matches!(status, 401 | 408 | 429 | 500..=599))
        || UNCERTAIN_ERRORS.contains(&error.why.as_str())
        || matches!(
            error.why.as_str(),
            "ratelimited"
                | "no success field"
                | "invalid_auth"
                | "token_expired"
                | "token_revoked"
                | "account_inactive"
                | "not_authed"
        )
}

/// The two tokens of the token file.
struct Tokens {
    app: HeaderValue,
    api: HeaderValue,
}

fn tokens(text: &str) -> Result<Tokens, String> {
    let mut app = None;
    let mut api = None;
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        match line.split_once('=') {
            Some(("app", v)) => app = Some(v.trim()),
            Some(("api", v)) => api = Some(v.trim()),
            _ => return Err("the Slack token file holds a line that is not app=… or api=…".into()),
        }
    }
    let app = app
        .filter(|t| t.starts_with("xapp-"))
        .ok_or("the Slack token file needs app=xapp-… (the app-level token for Socket Mode)")?;
    let api = api
        .filter(|t| t.starts_with("xoxb-"))
        .ok_or("the Slack token file needs api=xoxb-… (the app's bot token)")?;
    let bearer = |token: &str| {
        if !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("a Slack token holds characters a token never has");
        }
        crate::sys::secrets::learn(token);
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "the Slack token cannot be sent")?;
        value.set_sensitive(true);
        Ok(value)
    };
    Ok(Tokens {
        app: bearer(app)?,
        api: bearer(api)?,
    })
}

/// A Web API client for one account.
pub(crate) struct Api {
    base: Base,
    tokens: Tokens,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

/// Slack errors that leave a write's effect unknown (SLACK req. 46).
const UNCERTAIN_ERRORS: [&str; 5] = [
    "internal_error",
    "fatal_error",
    "request_timeout",
    "service_unavailable",
    "timeout",
];

// Slack often returns partial objects. Read just the fields we use, borrowing from the
// original event for admission and moving strings out of disposable API responses.
fn field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str()
}

fn take_string(v: &mut Value, key: &str) -> Option<String> {
    match v.get_mut(key)?.take() {
        Value::String(s) => Some(s),
        _ => None,
    }
}

impl Api {
    /// The client for the current config's token file.
    pub(crate) fn from_config(
        config: &Config,
        config_file: &std::path::Path,
    ) -> Result<Self, String> {
        let path = intake::secret_path(
            config.slack.token_file.as_ref(),
            config_file,
            "slack-tokens",
        );
        let tokens = tokens(&intake::read_secret(&path)?)?;
        let base = match &config.slack.api_base {
            Some(b) => b.clone(),
            None => Base::parse(API)?,
        };
        Ok(Self { base, tokens })
    }

    // Encode each SDK request in its one wire format and drop it before the network wait.
    fn get(
        &self,
        method: &'static str,
        args: impl serde::Serialize,
    ) -> impl Future<Output = Result<Value, ApiError>> {
        self.call(method, serde_urlencoded::to_string(args).ok(), Kind::Read)
    }

    fn post(
        &self,
        method: &'static str,
        args: impl serde::Serialize,
        kind: Kind,
    ) -> impl Future<Output = Result<Value, ApiError>> {
        self.call(method, serde_json::to_string(&args).ok(), kind)
    }

    /// Slack's Hyper connector collects an unbounded response and retains its body in errors.
    async fn call(
        &self,
        method: &str,
        args: Option<String>,
        kind: Kind,
    ) -> Result<Value, ApiError> {
        let args = args.ok_or_else(|| ApiError::refused(format!("cannot encode {method}")))?;
        let (verb, path, json) = if kind == Kind::Read {
            (Method::GET, format!("/{method}?{args}"), None)
        } else {
            (Method::POST, format!("/{method}"), Some(args.into()))
        };
        let token = if method == "apps.connections.open" {
            &self.tokens.app
        } else {
            &self.tokens.api
        };
        let req = Request {
            method: verb,
            path: &path,
            headers: vec![(AUTHORIZATION, token.clone())],
            json,
            kind,
        };
        let resp = http::chat(&self.base, &req, Policy::CHAT).await?;
        let status = Some(resp.status);
        let unreadable = || ApiError::unreadable("no success field", status, kind);
        let mut v: Value = serde_json::from_slice(&resp.body).map_err(|_| unreadable())?;
        match v.get("ok").and_then(Value::as_bool) {
            Some(true) => return Ok(v),
            Some(false) => {}
            None => return Err(unreadable()),
        }
        let code = match v.get_mut("error").map(Value::take) {
            Some(Value::String(code)) => code,
            Some(Value::Null) | None => "error".into(),
            _ => return Err(unreadable()),
        };
        Err(ApiError {
            status,
            uncertain: kind != Kind::Read && UNCERTAIN_ERRORS.contains(&code.as_str()),
            ..ApiError::refused(code)
        })
    }

    /// `auth.test`: the workspace and the account (SLACK req. 36).
    pub(crate) async fn identity(&self) -> Result<(String, String), ApiError> {
        let mut v = self.get("auth.test", ()).await?;
        let valid = |s: &str| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        };
        match (
            take_string(&mut v, "team_id"),
            take_string(&mut v, "user_id"),
        ) {
            (Some(team), Some(user)) if valid(&team) && valid(&user) => Ok((team, user)),
            _ => Err(ApiError::refused(
                "the identity check named no valid workspace and account",
            )),
        }
    }

    /// Slack opens the one-to-one DM for a member ID. Never take a conversation or thread
    /// from the request, even when the request itself came from a DM.
    pub(crate) async fn send_private(&self, owner: &str, text: &str) -> Result<(), ApiError> {
        // Slack requires separate flags for parsing and the two kinds of previews.
        #[allow(clippy::struct_excessive_bools)]
        #[derive(serde::Serialize)]
        struct Direct<'a> {
            channel: &'a str,
            text: &'a str,
            mrkdwn: bool,
            parse: &'static str,
            link_names: bool,
            unfurl_links: bool,
            unfurl_media: bool,
        }
        if !crate::config::relays::slack_member(owner) {
            return Err(ApiError::refused("not a Slack member ID"));
        }
        let body = Direct {
            channel: owner,
            text,
            mrkdwn: false,
            parse: "none",
            link_names: false,
            unfurl_links: false,
            unfurl_media: false,
        };
        let receipt = self
            .post("chat.postMessage", body, Kind::Single)
            .await
            .map_err(|error| ApiError {
                // Even Slack's error field may echo the submitted text.
                why: "Slack did not confirm the direct message".into(),
                ..error
            })?;
        if field(&receipt, "channel").is_some_and(|c| c.starts_with('D') && slack_channel(c))
            && field(&receipt, "ts").is_some_and(valid_ts)
        {
            Ok(())
        } else {
            Err(ApiError::unreadable(
                "the answer named no direct conversation and timestamp",
                None,
                Kind::Single,
            ))
        }
    }

    /// Posts one message; its timestamp (SLACK req. 45).
    async fn post_message(
        &self,
        channel: &str,
        thread: Option<&str>,
        text: &str,
    ) -> Result<String, ApiError> {
        // Text posts never carry Block Kit or attachments. Borrow the exact wire fields
        // rather than cloning the part and linking both rich-message encoders.
        #[derive(serde::Serialize)]
        struct Post<'a> {
            channel: &'a str,
            text: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            thread_ts: Option<&'a str>,
            unfurl_links: bool,
        }
        let body = Post {
            channel,
            text,
            thread_ts: thread,
            unfurl_links: false,
        };
        let mut v = self.post("chat.postMessage", body, Kind::Once).await?;
        // Slack can confirm the post without echoing the entire message.
        match take_string(&mut v, "ts") {
            Some(ts) if field(&v, "channel") == Some(channel) && valid_ts(&ts) => Ok(ts),
            _ => Err(ApiError::unreadable(
                "the answer named no channel and timestamp",
                None,
                Kind::Once,
            )),
        }
    }
}

/// Records a thread the account posted in (SLACK req. 40): its room's position starts at the post;
/// a thread already recorded keeps its older position.
async fn remember(store: &Store, channel: &str, root: &str, posted: &str) -> Result<(), String> {
    let position = ts_seq(posted).ok_or("bad timestamp")?;
    store
        .relay(RelayWrite::Baseline {
            relay: NAME.into(),
            room: format!("{channel}:{root}"),
            position,
            parent: Some(channel.to_string()),
        })
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

/// None means the thread's eligibility is unresolved: leave the envelope for redelivery.
async fn recorded(store: &Store, channel: &str, room: &str) -> Option<bool> {
    // Snapshot before reading: a concurrent post may finish recording during the read.
    let active = POSTING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(channel)
        .and_then(Weak::upgrade);
    let known = || async {
        store
            .read(|s| s.positions(NAME))
            .await
            .ok()
            .map(|rooms| rooms.iter().any(|p| p.room == room))
    };
    let found = known().await?;
    let Some(active) = active.filter(|_| !found) else {
        return Some(found);
    };
    // Even if another post is still outstanding, the relevant thread may now be recorded.
    let settled = tokio::time::timeout(RECORD_WAIT, active.write())
        .await
        .is_ok();
    let found = known().await?;
    (found || settled).then_some(found)
}

/// Posts one message and records its thread (SLACK req. 40, 45): a recording failure keeps the
/// confirmed post. Hold the channel's shared guard through the record, not just the request.
async fn post_and_record(
    api: &Api,
    store: &Store,
    channel: &str,
    thread: Option<&str>,
    text: &str,
) -> Result<String, ApiError> {
    let _posting = channel_posts(channel).read_owned().await;
    let ts = api.post_message(channel, thread, text).await?;
    if let Err(e) = remember(store, channel, thread.unwrap_or(&ts), &ts).await {
        log::warn("Slack thread not recorded; post kept", &[("error", &e)]);
    }
    Ok(ts)
}

/// A post to a destination `<workspace>/<conversation>` (job events, the board): split, the first
/// part may start or join a thread; every post records its thread. Confirmed timestamps, or the
/// failure with those already confirmed.
pub(crate) async fn send(
    api: &Api,
    store: &Store,
    target: &str,
    thread: Option<&str>,
    text: &str,
    checks: &Checks,
) -> Result<Vec<String>, (Vec<String>, ApiError)> {
    let refuse = |why: String| (Vec::new(), ApiError::refused(why));
    let channel = resolve(api, store, target)
        .await
        .map_err(|e| (Vec::new(), e))?;
    if thread.is_some_and(|t| !valid_ts(t)) {
        return Err(refuse("not a Slack conversation and thread".into()));
    }
    text::check(text, checks)
        .map_err(|e| refuse(format!("refused by the outgoing text checks: {e}")))?;
    let parts = text::split(&text::render_tables(text.trim()), LIMIT)
        .ok_or_else(|| refuse("empty text".into()))?;
    let mut done = Vec::new();
    for part in parts {
        match post_and_record(api, store, channel, thread, &part).await {
            Ok(ts) => done.push(ts),
            Err(e) => return Err((done, e)),
        }
    }
    Ok(done)
}

/// Check the exact authority and keep the signed target verbatim, before URL normalization.
fn upload_path(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let (authority, path) = rest.split_at(rest.find('/')?);
    (authority.eq_ignore_ascii_case("files.slack.com") && path.starts_with("/upload/"))
        .then_some(path)
}

/// A destination `<workspace>/<conversation>` (SLACK-04), such as `T0123/C0456`.
pub(crate) fn destination(target: &str) -> Option<(&str, &str)> {
    let (team, channel) = target.split_once('/')?;
    (team.starts_with('T') && crate::config::relays::slack_id(team) && slack_channel(channel))
        .then_some((team, channel))
}

/// The conversation of `target`, once its workspace is this hub's Slack account's: the one the
/// intake bound at its identity check, else what `auth.test` names now. Another workspace is refused
/// before any post or upload request (SLACK-04).
pub(crate) async fn resolve<'a>(
    api: &Api,
    store: &Store,
    target: &'a str,
) -> Result<&'a str, ApiError> {
    let (team, channel) = destination(target)
        .ok_or_else(|| ApiError::refused("not a Slack destination <workspace>/<conversation>"))?;
    let bound = store
        .read(|r| r.binding(NAME))
        .await
        .map_err(|e| ApiError::refused(format!("the Slack binding is unreadable: {e}")))?
        .and_then(|b| b.split_once('/').map(|(t, _)| t.to_string()));
    let own = match bound {
        Some(t) => t,
        None => api.identity().await?.0,
    };
    if own == team {
        Ok(channel)
    } else {
        Err(ApiError::refused(format!(
            "{team} is not the workspace of this Slack account; nothing was sent"
        )))
    }
}

/// Uploads a file into a conversation (SLACK req. 47); the file ID.
pub(crate) async fn upload(
    api: &Api,
    store: &Store,
    target: &str,
    thread: Option<&str>,
    name: &str,
    bytes: Vec<u8>,
) -> Result<String, ApiError> {
    #[derive(serde::Serialize)]
    struct Complete<'a> {
        files: [SlackApiFilesComplete; 1],
        channel_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_ts: Option<&'a str>,
    }
    let channel = resolve(api, store, target).await?;
    if thread.is_some_and(|t| !valid_ts(t)) {
        return Err(ApiError::refused("not a Slack conversation and thread"));
    }
    if bytes.is_empty()
        || bytes.len() as u64 > UPLOAD_MAX
        || name.trim().is_empty()
        || name.len() > 255
    {
        return Err(ApiError::refused(
            "the file must be 1 byte to 32 MiB with a name",
        ));
    }
    let ticket = api
        .get(
            "files.getUploadURLExternal",
            SlackApiFilesGetUploadUrlExternalRequest::new(name.into(), bytes.len()),
        )
        .await?;
    let file = field(&ticket, "file_id")
        .filter(|f| {
            f.len() > 1
                && f.starts_with('F')
                && f.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        })
        .ok_or_else(|| ApiError::refused("the upload ticket named no valid file ID"))?;
    let path = field(&ticket, "upload_url")
        .and_then(upload_path)
        .ok_or_else(|| {
            ApiError::refused(
                "the upload URL is not https://files.slack.com/upload/…; nothing was sent",
            )
        })?;
    transfer(api, path, bytes).await?;
    let body = Complete {
        files: [SlackApiFilesComplete::new(SlackFileId(file.into())).with_title(name.into())],
        channel_id: channel,
        thread_ts: thread,
    };
    let mut done = api
        .post("files.completeUploadExternal", body, Kind::Once)
        .await?;
    done.get_mut("files")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(|f| take_string(f, "id"))
        .find(|id| id == file)
        .ok_or_else(|| {
            ApiError::unreadable("the completion did not list the file", None, Kind::Once)
        })
}

/// Sends the file bytes to a checked upload URL; a loopback API base (tests) stands in for
/// files.slack.com.
async fn transfer(api: &Api, path: &str, bytes: Vec<u8>) -> Result<(), ApiError> {
    let files;
    let base = if api.base.is_loopback() {
        &api.base
    } else {
        files = Base::parse("https://files.slack.com").map_err(ApiError::refused)?;
        &files
    };
    let req = Request {
        method: Method::POST,
        path,
        headers: vec![(
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        )],
        json: Some(bytes.into()),
        kind: Kind::Once,
    };
    let response = http::chat(base, &req, Policy::TRANSFER).await?;
    if response.status != 200 {
        return Err(ApiError {
            status: Some(response.status),
            ..ApiError::refused("the upload was not taken")
        });
    }
    Ok(())
}

/// The Slack side of the relay trait.
pub(crate) struct SlackRelay {
    pub(crate) api: Arc<Api>,
    store: Store,
    owner: String,
    mention: String,
    checks: Checks,
    shared: Arc<Shared>,
    /// Cleared when the app lacks the reactions scope (SLACK req. 48).
    receipts: AtomicBool,
}

impl SlackRelay {
    /// Adds (`reactions.add`) or removes (`reactions.remove`) the reaction `name` on an admitted
    /// message when the app has the reactions scope (SLACK req. 48); one already there, or already
    /// gone, counts as done.
    async fn react(&self, add: bool, room: &str, message: &str, name: &str) -> Result<(), String> {
        if !self.receipts.load(Ordering::Acquire) {
            return Ok(());
        }
        let (channel, _) = room_of(room).ok_or("bad room")?;
        let channel = SlackChannelId(channel.into());
        let timestamp = SlackTs(message.into());
        let name = SlackReactionName(name.into());
        let result = if add {
            let body = SlackApiReactionsAddRequest::new(channel, name, timestamp);
            self.api.post("reactions.add", body, Kind::Idempotent).await
        } else {
            let body = SlackApiReactionsRemoveRequest::new(name)
                .with_channel(channel)
                .with_timestamp(timestamp);
            self.api
                .post("reactions.remove", body, Kind::Idempotent)
                .await
        };
        match result {
            Ok(_) => Ok(()),
            Err(e) if e.why == "already_reacted" || e.why == "no_reaction" => Ok(()),
            Err(e) if e.why == "missing_scope" || e.why == "not_allowed_token_type" => {
                self.receipts.store(false, Ordering::Release);
                self.shared.set(|h| {
                    h.last_error = Some("seen marks skipped: the app lacks reactions:write".into());
                });
                log::warn("Slack seen marks skipped: no reactions scope", &[]);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Shares can have ordinary-looking fallback text. Only direct rich-text sections
/// supply the owner's own words, never a quote, preformatted block or shared attachment.
fn direct_text(m: &Value, mut visit: impl FnMut(&str, bool) -> bool) -> Option<()> {
    if let Some(attachments) = m.get("attachments")
        && !attachments.as_array()?.is_empty()
    {
        return None;
    }
    let Some(blocks) = m.get("blocks") else {
        return Some(());
    };
    let blocks = blocks.as_array()?;
    // Mentions, emoji and inline code can accompany words, not supply them via fallback text.
    let mut words = blocks.is_empty();
    for block in blocks {
        let sections = match field(block, "type")? {
            "rich_text" => block.get("elements")?.as_array()?.as_slice(),
            "rich_text_section" => std::slice::from_ref(block),
            _ => return None,
        };
        for section in sections {
            if field(section, "type")? != "rich_text_section" {
                return None;
            }
            for item in section.get("elements")?.as_array()? {
                let code = item.pointer("/style/code") == Some(&Value::Bool(true));
                match field(item, "type")? {
                    "text" => {
                        let part = field(item, "text")?;
                        if !visit(part, code) {
                            return None;
                        }
                        words |= !code && !part.trim().is_empty();
                    }
                    "user" if !code => {}
                    "emoji" if !code && !field(item, "name")?.trim().is_empty() => {}
                    _ => return None,
                }
            }
        }
    }
    words.then_some(())
}

fn original_text(m: &Value) -> bool {
    direct_text(m, |_, code| !code).is_some()
}

/// Keep only the surrounding prose as citation evidence, never as a standalone control.
/// The lead still sees the original message, including the identifier.
fn citation_only(m: &Value) -> Option<String> {
    let mut prose = String::new();
    let mut identifier = false;
    direct_text(m, |part, code| {
        if code {
            identifier = true;
            prose.push(' ');
            super::inline_identifier(part)
        } else {
            prose.push_str(part);
            true
        }
    })?;
    (identifier && super::citation_prose(&prose)).then_some(prose)
}

/// A caption can contain the owner's words without being a standalone command.
fn plain_message(m: &Value) -> bool {
    original_text(m) && standalone(m)
}

fn standalone(m: &Value) -> bool {
    m.get("subtype").is_none_or(Value::is_null)
        && m.get("files")
            .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty))
}

impl Relay for SlackRelay {
    const NAME: &'static str = NAME;
    const REFUSED_FALLBACK: bool = false;
    const POSITION_DEDUPE: bool = false;

    fn parts(&self, answer: &str) -> Result<Vec<text::SplitPart>, String> {
        text::answer_parts(answer, &self.checks, LIMIT)
    }

    fn unaddressed<'a>(&self, text: &'a str) -> &'a str {
        text.trim_start()
            .strip_prefix(self.mention.as_str())
            .unwrap_or(text)
    }

    fn normalise(&self, row: &QueueRow) -> Result<Inbound, String> {
        let mut m: Value = serde_json::from_str(&row.raw).map_err(|e| e.to_string())?;
        let text = take_string(&mut m, "text").unwrap_or_default();
        let original = original_text(&m);
        let control_start = original.then(|| text.len() - self.unaddressed(&text).len());
        let authenticated_owner =
            field(&m, "user") == Some(self.owner.as_str()) && m.get("bot_id").is_none();
        // Live `message_changed` events are dropped; history returns the edited message.
        let edited = m.get("edited").is_some_and(|edit| !edit.is_null());
        let citation_only = if authenticated_owner && !edited && !original {
            citation_only(&m)
        } else {
            None
        };
        let attachments: Vec<String> = m
            .get("files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|f| {
                let id = field(f, "id").unwrap_or("?");
                let name = field(f, "name").unwrap_or("");
                match f.get("size").and_then(Value::as_i64) {
                    Some(n) => format!("file {id} {name} ({n} bytes)"),
                    None => format!("file {id} {name}"),
                }
            })
            .collect();
        Ok(Inbound {
            room: row.room.clone(),
            parent: row.parent.clone(),
            message: row.message.clone(),
            seq: row.seq,
            sent_ms: field(&m, "ts").and_then(ts_seq).map(|us| us / 1000),
            control_start,
            citation_only,
            reply_to: None,
            plain: original && standalone(&m),
            authenticated_owner,
            edited,
            stable: format!("{}|{text}|{attachments:?}", row.message),
            text,
            data: Vec::new(),
            attachments,
        })
    }

    /// A request at the top of a channel is answered in its own thread, every part and every
    /// later turn; the first part there still counts as the linked reply.
    fn answer_room(
        &self,
        room: &str,
        source: &str,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send {
        std::future::ready(Ok(match room_of(room) {
            Some((channel, None)) if valid_ts(source) => Some(format!("{channel}:{source}")),
            _ => None,
        }))
    }

    async fn post(
        &self,
        room: &str,
        reply_to: Option<&str>,
        text: &str,
        _nonce: &str,
    ) -> PartOutcome {
        let Some((channel, thread_ts)) = room_of(room) else {
            return PartOutcome::Rejected("bad room".into());
        };
        // An answer goes into the request's thread: the room's root, else under the request.
        let thread = thread_ts.or(reply_to.filter(|t| valid_ts(t)));
        match post_and_record(&self.api, &self.store, channel, thread, text).await {
            Ok(ts) => PartOutcome::Posted {
                id: ts,
                linked: thread.is_some(),
            },
            Err(e) if e.why == "thread_not_found" || e.why == "message_not_found" => {
                PartOutcome::SourceGone
            }
            Err(e) if e.uncertain => PartOutcome::Uncertain(e.to_string()),
            Err(e) => PartOutcome::Rejected(e.to_string()),
        }
    }

    async fn seen(&self, room: &str, message: &str) -> Result<(), String> {
        self.react(true, room, message, SEEN).await
    }

    /// Add the check mark before removing the hourglass.
    async fn done(&self, room: &str, message: &str) -> Result<(), String> {
        self.react(true, room, message, "white_check_mark").await?;
        self.react(false, room, message, SEEN)
            .await
            .map_err(|e| format!("the seen mark was not removed: {e}"))
    }

    async fn facts(&self, room: &str) -> Result<Facts, String> {
        let (channel, thread_ts) = room_of(room).ok_or("bad room")?;
        if let Some(root) = thread_ts {
            return Ok(Facts {
                name: Some(format!("thread {root}")),
                topic: None,
                dm: false,
            });
        }
        let mut v = self
            .api
            .get(
                "conversations.info",
                SlackApiConversationsInfoRequest::new(SlackChannelId(channel.into())),
            )
            .await
            .map_err(|e| e.to_string())?;
        let mut c = v.get_mut("channel").map_or(Value::Null, Value::take);
        Ok(Facts {
            name: take_string(&mut c, "name"),
            topic: c
                .get_mut("topic")
                .and_then(|t| take_string(t, "value"))
                .filter(|t| !t.trim().is_empty()),
            dm: c.get("is_im").and_then(Value::as_bool) == Some(true),
        })
    }
}

/// The supervised Slack intake task.
pub(crate) async fn run<T: Runtime>(
    shared: Arc<Shared>,
    env: Arc<Env<T>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    env.run(NAME, shared, shutdown, |c| c.slack.intake(), start)
        .await
}

async fn start<T: Runtime>(
    shared: Arc<Shared>,
    env: Arc<Env<T>>,
    config: Arc<Config>,
    shutdown: watch::Receiver<bool>,
) -> Stop {
    let settings = &config.slack;
    let Some(owner) = settings.owner.clone() else {
        return Stop::Fatal("no owner configured".into());
    };
    shared.set(|h| h.owner = Some(owner.clone()));
    let api = match Api::from_config(&config, &env.config_file) {
        Ok(api) => Arc::new(api),
        Err(e) => return Stop::Fatal(e),
    };
    let (team, account) = match tokio::time::timeout(IDENTITY_TIMEOUT, api.identity()).await {
        Ok(Ok(id)) => id,
        Ok(Err(e))
            if e.why == "invalid_auth" || e.why == "not_authed" || e.why == "token_revoked" =>
        {
            return Stop::Fatal(format!("the Slack token was refused ({})", e.why));
        }
        Ok(Err(e)) => return Stop::Retry(format!("identity check: {e}")),
        Err(_) => {
            shared.set(|h| h.state = "unhealthy".into());
            return Stop::Retry("identity check: no answer within 10 s".into());
        }
    };
    let binding = format!("{team}/{account}");
    if let Err(stop) = intake::bind(&env.store, NAME, &binding, &owner).await {
        return stop;
    }
    shared.set(|h| {
        h.bot = Some(binding);
        h.reason = None;
        h.state = "connecting".into();
    });
    let account = SlackUserId(account);
    let relay = Arc::new(SlackRelay {
        api,
        store: env.store.clone(),
        owner,
        mention: account.to_slack_format(),
        checks: config.outgoing.clone(),
        shared: Arc::clone(&shared),
        receipts: AtomicBool::new(true),
    });
    let round = env.round(Arc::clone(&relay), &shared, &shutdown);
    // A queue retained across restart must not overtake history either.
    round.recovering(None).await;
    let socket = Socket {
        relay,
        team,
        account: account.0,
        senders: settings.senders(),
        shared: Arc::clone(&shared),
        round: Arc::clone(&round),
        store: env.store.clone(),
    };
    round
        .serve(
            |stop| socket.run(stop),
            env.config.clone(),
            config,
            |c| &c.slack,
            &shared,
            shutdown,
        )
        .await
}

/// Acknowledges an admitted or dropped envelope. On failure the caller drops the connection,
/// keeping the admitted message even if Slack has to redeliver its envelope.
async fn acknowledge(
    ws: &mut http::WebSocket,
    envelope: &str,
    text: Option<String>,
) -> Result<(), String> {
    // The SDK listener acknowledges envelopes it cannot decode and passes only the payload
    // to command callbacks, losing the delivery attempt used to order durable commands.
    #[derive(serde::Serialize)]
    struct Ack<'a> {
        envelope_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        payload: Option<Reply>,
    }
    #[derive(serde::Serialize)]
    struct Reply {
        response_type: SlackMessageResponseType,
        text: String,
    }
    let payload = text.map(|text| Reply {
        response_type: SlackMessageResponseType::Ephemeral,
        text,
    });
    let ack = serde_json::to_string(&Ack {
        envelope_id: envelope,
        payload,
    })
    .map_err(|e| format!("cannot encode acknowledgement: {e}"))?;
    match tokio::time::timeout(ACK_WITHIN, ws.send(Frame::text(ack))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("acknowledgement not sent: {e}")),
        Err(_) => Err("acknowledgement not sent within 500 ms".into()),
    }
}

/// Why one Socket Mode connection ended.
enum Down {
    Again(String),
    Fatal(String),
    Shutdown,
}

/// Keep the original event (including file sizes, edits and bot-field presence) for admission.
struct Message<'a> {
    raw: &'a Value,
    ts: &'a str,
    seq: i64,
}

impl<'a> Message<'a> {
    fn parse(raw: &'a Value) -> Option<Self> {
        let ts = field(raw, "ts")?;
        let seq = ts_seq(ts)?;
        Some(Self { raw, ts, seq })
    }
}

#[derive(serde::Serialize)]
struct Ephemeral<'a> {
    channel: &'a str,
    user: &'a str,
    text: &'a str,
}

/// A native usage request must not start until its envelope has been acknowledged.
enum Admission {
    Ack(Option<String>),
    Reset {
        command: UsageReset,
        channel: String,
        trigger: String,
        received_ms: i64,
    },
}

fn report_reset_task(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        log::warn(
            "Slack usage command interrupted",
            &[("error", &error.to_string())],
        );
    }
}

/// The Socket Mode connection and its catch-up reads.
struct Socket<T: Runtime> {
    relay: Arc<SlackRelay>,
    team: String,
    account: String,
    senders: Vec<String>,
    shared: Arc<Shared>,
    round: Arc<Round<T>>,
    store: Store,
}

impl<T: Runtime> Socket<T> {
    async fn run(self, mut shutdown: watch::Receiver<bool>) -> Stop {
        let mut backoff = Backoff::new(BACKOFF_FIRST, BACKOFF_MAX);
        // Keep an acknowledged request alive across socket reconnects, but not past this
        // supervised source. Never queue multiple spends behind a slow child.
        let mut resets = tokio::task::JoinSet::new();
        let end = loop {
            let started = Instant::now();
            let down = self.connect(&mut shutdown, &mut resets).await;
            match down {
                Down::Shutdown => break Stop::Shutdown,
                Down::Fatal(why) => break Stop::Fatal(why),
                Down::Again(why) => {
                    log::info("Slack socket reconnecting", &[("reason", &why)]);
                    self.shared.set(|h| {
                        h.state = "connecting".into();
                        h.caught_up = false;
                        h.last_error = Some(why);
                    });
                }
            }
            backoff.reset_after(started.elapsed(), Duration::from_secs(60));
            let wait = backoff.next_delay();
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                _ = shutdown.changed() => break Stop::Shutdown,
            }
        };
        while let Some(result) = resets.join_next().await {
            report_reset_task(result);
        }
        end
    }

    /// Opens one Socket Mode connection; a halt wins over each step.
    async fn open(&self, shutdown: &mut watch::Receiver<bool>) -> Result<http::WebSocket, Down> {
        if *shutdown.borrow() {
            return Err(Down::Shutdown);
        }
        let args = SlackApiAppsConnectionOpenRequest::new();
        let opened = tokio::select! {
            biased;
            _ = shutdown.changed() => return Err(Down::Shutdown),
            opened = self.relay.api.post("apps.connections.open", args, Kind::Once) => match opened {
                Ok(v) => v,
                Err(e) if e.why == "invalid_auth" || e.why == "not_authed" => {
                    return Err(Down::Fatal("the app-level token was refused".into()));
                }
                Err(e) => return Err(Down::Again(format!("opening the socket: {e}"))),
            },
        };
        let Some(url) = field(&opened, "url") else {
            return Err(Down::Again("no socket URL".into()));
        };
        let Some(endpoint) =
            Base::service_socket(url, "slack.com", self.relay.api.base.is_loopback())
        else {
            return Err(Down::Fatal("the socket URL is not Slack's".into()));
        };
        tokio::select! {
            biased;
            _ = shutdown.changed() => Err(Down::Shutdown),
            connected = http::websocket(&endpoint, url, FRAME_MAX) => connected.map_err(Down::Again),
        }
    }

    async fn connect(
        &self,
        shutdown: &mut watch::Receiver<bool>,
        resets: &mut tokio::task::JoinSet<()>,
    ) -> Down {
        self.round.recovering(None).await;
        let mut ws = match self.open(shutdown).await {
            Ok(ws) => ws,
            Err(down) => return down,
        };
        let established = Instant::now();
        let mut greeted = false;
        let mut catching_up = false;
        // Completed or permanently held rooms release their catch-up fence. A transient error
        // keeps unread rooms fenced until the next connection resets the scope.
        let catch_up = self.catch_up();
        tokio::pin!(catch_up);
        loop {
            // Stop only between frames: a read envelope must finish admission and its ack before
            // an intake restart can replace this socket. A pending halt wins over the next frame.
            // Catch-up has no envelope to acknowledge; a halt drops it and the next intake reads
            // again from the saved positions.
            let frame = tokio::select! {
                biased;
                _ = shutdown.changed() => return Down::Shutdown,
                Some(result) = resets.join_next(), if !resets.is_empty() => {
                    report_reset_task(result);
                    continue;
                }
                result = &mut catch_up, if catching_up => {
                    catching_up = false;
                    match result {
                        Ok(()) => {
                            self.shared.catch_up_latency.record(established.elapsed());
                            self.shared.set(|h| h.caught_up = true);
                        }
                        Err(e) => return Down::Again(format!("catch-up read: {e}")),
                    }
                    continue;
                }
                incoming = ws.next() => match incoming {
                    Some(Ok(f)) => f,
                    Some(Err(e)) => return Down::Again(format!("socket read: {e}")),
                    None => return Down::Again("socket closed".into()),
                },
            };
            let read_at = Instant::now();
            let parsed = match frame {
                Frame::Text(t) => serde_json::from_str::<Value>(t.as_str()),
                Frame::Close(_) => return Down::Again("socket closed".into()),
                _ => continue,
            };
            let Ok(v) = parsed else { continue };
            match field(&v, "type") {
                Some("hello") => {
                    self.shared.set(|h| {
                        h.state = "connected".into();
                        h.connected_ms = Some(now_ms());
                        h.reason = None;
                    });
                    if !greeted {
                        greeted = true;
                        catching_up = true;
                    }
                }
                Some("disconnect") => {
                    let reason = field(&v, "reason").unwrap_or("asked");
                    return Down::Again(format!("Slack asked to reconnect ({reason})"));
                }
                _ => {}
            }
            let Some(envelope) = field(&v, "envelope_id") else {
                continue;
            };
            let admit = self.admit_envelope(&v, read_at);
            if let Ok(Ok(reply)) = tokio::time::timeout(ADMIT_WITHIN, admit).await
                && let Err(e) = self.respond(&mut ws, envelope, reply, resets).await
            {
                return Down::Again(e);
            }
        }
    }

    async fn respond(
        &self,
        ws: &mut http::WebSocket,
        envelope: &str,
        reply: Admission,
        resets: &mut tokio::task::JoinSet<()>,
    ) -> Result<(), String> {
        let (command, channel, trigger, received_ms) = match reply {
            Admission::Ack(text) => return acknowledge(ws, envelope, text).await,
            Admission::Reset {
                command,
                channel,
                trigger,
                received_ms,
            } => (command, channel, trigger, received_ms),
        };
        if !resets.is_empty() {
            let busy = match self.round.core.superkit_language() {
                crate::config::Language::English => "Another /usage-reset is in progress.",
                crate::config::Language::Korean => "다른 /usage-reset 요청을 처리 중입니다.",
            };
            return acknowledge(ws, envelope, Some(busy.into())).await;
        }
        acknowledge(ws, envelope, None).await?;
        let core = Arc::clone(&self.round.core);
        let relay = Arc::clone(&self.relay);
        resets.spawn(crate::sys::boxed_task(async move {
            let text = core
                .usage_reset_reply(command, &channel, &trigger, Some(received_ms), true)
                .await;
            // Never follow a response_url from the payload. Post only to the verified owner.
            let body = Ephemeral {
                channel: &channel,
                user: &relay.owner,
                text: &text,
            };
            if relay
                .api
                .post("chat.postEphemeral", body, Kind::Once)
                .await
                .is_err()
            {
                log::warn("Slack usage command reply not confirmed", &[]);
            }
        }));
        Ok(())
    }

    /// Returns a response to acknowledge, or leaves a failed admission eligible for redelivery.
    async fn admit_envelope(&self, envelope: &Value, read_at: Instant) -> Result<Admission, ()> {
        match field(envelope, "type") {
            Some("events_api") => {
                // The app socket can serve several installations. Only Web API history
                // already comes from the workspace bound by auth.test.
                if let Some(payload) = envelope.get("payload")
                    && field(payload, "team_id") == Some(self.team.as_str())
                    && let Some(event) = payload.get("event")
                    && !self.event(event, read_at).await
                {
                    return Err(());
                }
                Ok(Admission::Ack(None))
            }
            Some("slash_commands")
                if envelope.get("accepts_response_payload") == Some(&Value::Bool(true)) =>
            {
                self.slash_command(envelope, now_ms())
                    .await
                    .unwrap_or(Ok(Admission::Ack(None)))
                    .map_err(|e| {
                        log::warn("Slack command admission failed", &[("error", &e)]);
                    })
            }
            _ => Ok(Admission::Ack(None)),
        }
    }

    /// Native commands configured on the Slack app arrive on the authenticated socket.
    /// The short-lived Slack trigger ID is independent of the envelope's delivery attempts.
    async fn slash_command(
        &self,
        envelope: &Value,
        received_ms: i64,
    ) -> Option<Result<Admission, String>> {
        let envelope_id =
            field(envelope, "envelope_id").filter(|id| !id.is_empty() && id.len() <= 512)?;
        let payload = envelope.get("payload")?;
        let name = field(payload, "command")?;
        if !matches!(name, "/superkit" | "/usage-reset")
            || field(payload, "team_id") != Some(self.team.as_str())
        {
            return None;
        }
        let room = field(payload, "channel_id").filter(|c| slack_channel(c))?;
        let id = field(payload, "trigger_id").filter(|s| {
            !s.is_empty()
                && s.len() <= 512
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })?;
        let user = field(payload, "user_id")?;
        let owner = user == self.relay.owner.as_str();
        let text = field(payload, "text").unwrap_or("");
        // Slash commands lack issue times. Never assign a new admission time to a retry.
        let first = envelope
            .get("retry_attempt")
            .is_none_or(|n| n.as_u64() == Some(0))
            && envelope
                .get("retry_reason")
                .is_none_or(|why| why.as_str() == Some(""));
        intake::touched(&self.shared);
        if name == "/usage-reset" {
            if !first
                || !self.team.starts_with('T')
                || !crate::config::relays::slack_id(&self.team)
                || !user.starts_with(['U', 'W'])
                || !crate::config::relays::slack_id(user)
                || user == self.account
                || !id.bytes().any(|b| b.is_ascii_alphanumeric())
                || !envelope_id.bytes().any(|b| b.is_ascii_alphanumeric())
                || !envelope_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                || payload.get("bot_id").is_some()
                || payload.get("edited").is_some()
                || !plain_message(payload)
            {
                return None;
            }
            let command = UsageReset::arguments(text);
            if !owner || matches!(command, UsageReset::Help) {
                let text = self
                    .round
                    .core
                    .usage_reset_reply(command, room, id, Some(received_ms), owner)
                    .await;
                return Some(Ok(Admission::Ack(Some(text))));
            }
            return Some(Ok(Admission::Reset {
                command,
                channel: room.into(),
                trigger: id.into(),
                received_ms,
            }));
        }
        let command = if owner {
            Command::arguments(text)
        } else {
            Command::OwnerOnly
        };
        Some(
            command
                .native(
                    &self.store,
                    self.round.core.superkit_language(),
                    |enabled| LeadWrite::SlackSuperkit {
                        source: SuperkitSource {
                            relay: NAME.into(),
                            room: room.into(),
                            message: id.into(),
                        },
                        envelope_id: envelope_id.into(),
                        first_received_ms: first.then_some(received_ms),
                        enabled,
                    },
                )
                .await
                .map(|text| Admission::Ack(Some(text))),
        )
    }

    /// One live event: gate, then the durable queue (SLACK req. 41-44). True means safe to ack.
    async fn event(&self, e: &Value, read_at: Instant) -> bool {
        intake::touched(&self.shared);
        if !matches!(field(e, "type"), Some("message" | "app_mention")) {
            return true;
        }
        let Some(channel) = field(e, "channel").filter(|c| slack_channel(c)) else {
            return true;
        };
        let Some(message) = Message::parse(e) else {
            return true;
        };
        let direct =
            channel.starts_with('D') || matches!(field(e, "channel_type"), Some("im" | "mpim"));
        self.take(channel, &message, direct, read_at).await
    }

    /// Admits an allowlisted human's message addressed to the account, or a reply in a remembered
    /// thread; anything else is dropped before any receipt (SLACK req. 41-44). False means retry.
    async fn take(
        &self,
        channel: &str,
        message: &Message<'_>,
        direct: bool,
        read_at: Instant,
    ) -> bool {
        let m = message.raw;
        if let Some(subtype) = m.get("subtype").filter(|s| !s.is_null())
            && !matches!(subtype.as_str(), Some("file_share" | "thread_broadcast"))
        {
            return true;
        }
        let user = field(m, "user").unwrap_or("");
        if m.get("bot_id").is_some()
            || user == self.account
            || !self.senders.iter().any(|s| s == user)
        {
            return true;
        }
        let ts = message.ts;
        let thread_ts = match m.get("thread_ts") {
            None | Some(Value::Null) => None,
            Some(Value::String(t)) => Some(t.as_str()).filter(|t| *t != ts && valid_ts(t)),
            _ => return true,
        };
        let thread = thread_ts.map(|r| format!("{channel}:{r}"));
        if !direct && !field(m, "text").is_some_and(|t| t.contains(self.relay.mention.as_str())) {
            let Some(room) = thread.as_deref() else {
                return true;
            };
            match recorded(&self.store, channel, room).await {
                Some(true) => {}
                Some(false) => return true,
                None => return false,
            }
        }
        match self
            .round
            .arrive(
                thread.as_deref().unwrap_or(channel),
                ts,
                message.seq,
                thread_ts.map(|_| channel),
                m.to_string(),
                read_at,
            )
            .await
        {
            Ok(Arrived::Full) => {
                log::warn("Slack queue full", &[("message", &ts)]);
                false
            }
            Ok(Arrived::Queued | Arrived::Duplicate | Arrived::Handled) => true,
            Err(e) => {
                log::warn("Slack owner message not queued", &[("error", &e)]);
                false
            }
        }
    }

    /// Reads remembered threads and known direct conversations from their positions (SLACK req.
    /// 39, 43). Use the same selected rooms for both the recovery fence and the reads.
    async fn catch_up(&self) -> Result<(), String> {
        let (threads, positions) = self
            .store
            .read(|r| {
                let positions = r.positions(NAME)?;
                let threads = positions.iter().filter(|p| p.room.contains(':')).count();
                let mut recovering = Vec::new();
                for p in positions.into_iter().filter(|p| p.held.is_none()) {
                    let Some((channel, root)) = room_of(&p.room) else {
                        continue;
                    };
                    if root.is_some()
                        || channel.starts_with('D')
                        || r.flag(NAME, &slack_mpim_flag(channel))?
                    {
                        recovering.push(p);
                    }
                }
                Ok((threads, recovering))
            })
            .await
            .map_err(|e| e.to_string())?;
        self.shared.set(|h| h.followed_threads = threads);
        self.round
            .recovering(Some(positions.iter().map(|p| p.room.clone()).collect()))
            .await;
        for p in &positions {
            self.catch_up_room(p).await?;
            self.round.recovered(&p.room).await;
        }
        Ok(())
    }

    /// A permanent read error holds only this room; transient errors leave its catch-up pending.
    async fn catch_up_room(&self, p: &PositionRow) -> Result<(), String> {
        let Some((channel, root)) = room_of(&p.room) else {
            return Ok(());
        };
        let oldest = SlackTs(seq_ts(p.position));
        let id = SlackChannelId(channel.into());
        let api = &self.relay.api;
        let history = if let Some(root) = root {
            let args = SlackApiConversationsRepliesRequest::new(id, SlackTs(root.into()))
                .with_oldest(oldest)
                .with_limit(CATCH_UP_MAX);
            api.get("conversations.replies", args).await
        } else {
            // Only positively classified direct rooms were selected in catch_up.
            let args = SlackApiConversationsHistoryRequest::new()
                .with_channel(id)
                .with_oldest(oldest)
                .with_limit(CATCH_UP_MAX);
            api.get("conversations.history", args).await
        };
        let v = match history {
            Ok(v) => v,
            Err(e) if retry_catch_up(&e) => return Err(format!("{}: {e}", p.room)),
            Err(e) => {
                let reason = format!("catch-up read: {e}");
                self.store
                    .relay(RelayWrite::Hold {
                        relay: NAME.into(),
                        room: p.room.clone(),
                        reason: reason.clone(),
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                log::warn(
                    "Slack catch-up room held",
                    &[("room", &p.room), ("error", &e)],
                );
                self.shared.set(|h| h.last_error = Some(reason));
                return Ok(());
            }
        };
        let mut messages: Vec<_> = v
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Message::parse)
            .filter(|m| m.seq > p.position)
            .collect();
        messages.sort_by_key(|m| m.seq);
        messages.truncate(usize::from(CATCH_UP_MAX));
        // A reply whose stated channel or root disagrees stops this read (SLACK req. 43).
        // Group-DM history normally has no channel_type; explicit contrary metadata must not
        // turn a private channel's messages into direct messages.
        let consistent = messages.iter().all(|m| {
            m.raw
                .get("channel")
                .is_none_or(|c| c.is_null() || c == channel)
                && root.is_none_or(|r| field(m.raw, "thread_ts") == Some(r))
                && (root.is_some()
                    || channel.starts_with('D')
                    || m.raw
                        .get("channel_type")
                        .is_none_or(|t| t.is_null() || t == "mpim"))
        });
        if !consistent {
            log::warn(
                "Slack read stopped: inconsistent message data",
                &[("room", &p.room)],
            );
            return Ok(());
        }
        let now = Instant::now();
        for m in &messages {
            self.take(channel, m, root.is_none(), now).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;
    use std::sync::Mutex;
    use std::task::Poll;

    use crate::host::headless::Headless;
    use crate::host::lead::{Events, Factory, Lead};
    use crate::relay::pipeline::{Core, Parts};
    use crate::store::WriterHandle;
    use crate::sys::fs::tests::Scratch;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    /// A real arrival queue, without starting the lead or draining a round.
    fn socket(base: Base) -> (Socket<Headless>, WriterHandle, Scratch) {
        let (store, writer, dir) = crate::store::tests::open_temp("slack-halt");
        let config = watch::channel(Arc::new(Config::default())).1;
        let omp = crate::omp::Omp::new();
        let make = || -> Factory<Headless> {
            Box::new(|_, _, _| panic!("socket tests must not start a session"))
        };
        let events: Events = Arc::new(|_| panic!("socket tests must not emit lead events"));
        let lead = Lead::new(crate::host::lead::Env {
            config: config.clone(),
            omp: Arc::clone(&omp),
            bridge_link: Arc::new(crate::omp::extension::check),
            events: Arc::clone(&events),
            store: store.clone(),
            state_dir: dir.to_path_buf(),
            make: make(),
        });
        let threads = Arc::new(crate::relay::discord::threads::DiscordThreads::new(
            config.clone(),
            Arc::new(|_| panic!("socket tests must not call Discord")),
        ));
        let live = Arc::clone(&lead);
        let lanes = crate::lanes::Lanes::new(crate::lanes::Env {
            config: config.clone(),
            omp,
            store: store.clone(),
            event_stream: crate::jobs::Stream::new(
                store.clone(),
                Arc::new(tokio::sync::Notify::new()),
            ),
            state_dir: dir.to_path_buf(),
            events: Arc::clone(&events),
            make: make(),
            bridge_link: Arc::new(crate::omp::extension::check),
            lead_live: Arc::new(move || live.snapshot().is_some()),
            lead_nudge: Arc::new(|| panic!("socket tests must not nudge the lead")),
            threads,
        });
        let api = Arc::new(Api {
            base,
            tokens: tokens("app=xapp-test\napi=xoxb-test").unwrap(),
        });
        let shared = Arc::new(Shared::default());
        let relay = Arc::new(SlackRelay {
            api,
            store: store.clone(),
            owner: "U0OWNER".into(),
            mention: "<@U0SELF>".into(),
            checks: Checks::default(),
            shared: Arc::clone(&shared),
            receipts: AtomicBool::new(true),
        });
        let core = Core::new(
            Arc::clone(&relay),
            Parts {
                store: store.clone(),
                lead,
                lanes,
                spill_dir: dir.join("spill"),
                events,
                config,
                stop: watch::channel(false).1,
            },
            &shared,
        );
        let socket = Socket {
            relay,
            team: "T0TEAM".into(),
            account: "U0SELF".into(),
            senders: vec!["U0OWNER".into()],
            shared,
            round: Arc::new(Round::new(core)),
            store,
        };
        (socket, writer, dir)
    }

    #[tokio::test]
    async fn reload_during_startup_never_opens_a_disabled_source() {
        let (socket, writer, _dir) = socket(Base::parse("http://127.0.0.1:9").unwrap());
        let mut initial = Config::default();
        initial.slack.owner = Some("U0OWNER".into());
        let (reload, config) = watch::channel(Arc::new(initial));
        let started = Arc::clone(&config.borrow());
        // The owner was removed while the old account was being checked.
        reload.send_replace(Arc::new(Config::default()));
        let (_stop, shutdown) = watch::channel(false);
        let mut opened = false;
        let end = socket
            .round
            .serve(
                |_| {
                    opened = true;
                    std::future::ready(Stop::Shutdown)
                },
                config,
                started,
                |c| &c.slack,
                &socket.shared,
                shutdown,
            )
            .await;
        assert!(!opened, "the old socket must never start");
        assert!(matches!(end, Stop::Again));
        drop(socket);
        writer.join().unwrap().unwrap();
    }

    /// Answers apps.connections.open, then accepts its socket without completing the handshake.
    async fn open_socket(listener: &TcpListener) -> TcpStream {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }
        let mut args = [0; 2];
        stream.read_exact(&mut args).await.unwrap();
        assert_eq!(&args, b"{}");
        let response =
            json!({"ok": true, "url": format!("ws://{}/link", listener.local_addr().unwrap())})
                .to_string();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
                    response.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        drop(stream);
        listener.accept().await.unwrap().0
    }

    #[test]
    fn slack_shared_and_quoted_fallback_text_is_not_a_plain_command() {
        for message in [
            json!({"attachments": [{"is_msg_unfurl": true}]}),
            json!({"blocks": [{"type": "rich_text", "elements": [{"type": "rich_text_quote"}]}]}),
            json!({"blocks": [{"type": "rich_text", "elements": [{
                "type": "rich_text_section", "elements": [
                    {"type": "text", "text": "멈춰", "style": {"code": true}},
                    {"type": "emoji", "name": "wave"}
                ]
            }]}]}),
            json!({"text": "멈춰", "blocks": [{"type": "rich_text", "elements": [{
                "type": "rich_text_section", "elements": [
                    {"type": "user", "user_id": "U1"}, {"type": "text", "text": " "},
                    {"type": "emoji", "name": "wave"}
                ]
            }]}]}),
            json!({"blocks": [{"type": "rich_text", "elements": [{
                "type": "rich_text_section", "elements": [
                    {"type": "text", "text": "멈춰"}, {"type": "emoji", "name": ""}
                ]
            }]}]}),
        ] {
            assert!(!plain_message(&message));
            assert!(!original_text(&message));
            assert!(citation_only(&message).is_none());
        }
        let caption = json!({
            "subtype": "file_share", "files": [{"id":"F1"}],
            "blocks": [{"type":"rich_text","elements":[{
                "type":"rich_text_section","elements":[{"type":"text","text":"Call yourself Mi."}]
            }]}]
        });
        assert!(original_text(&caption));
        assert!(!plain_message(&caption));
    }

    #[test]
    fn slack_inline_identifiers_leave_only_surrounding_prose_for_citation() {
        let message = |before, code, after| {
            json!({"blocks": [{"type": "rich_text", "elements": [{
                "type": "rich_text_section", "elements": [
                    {"type": "user", "user_id": "U0SELF"},
                    {"type": "text", "text": before},
                    {"type": "text", "text": code, "style": {"code": true}},
                    {"type": "text", "text": after}
                ]
            }]}]})
        };
        let mixed = message(" DM me ", "API_TOKEN", " please");
        assert!(!original_text(&mixed));
        assert!(!plain_message(&mixed));
        let proof = citation_only(&mixed).unwrap();
        assert!(
            proof.contains("DM me") && proof.contains("please") && !proof.contains("API_TOKEN")
        );
        for example in [
            message(" ", "API_TOKEN", " "),
            message(" /superkit ", "on", ""),
            message(" Example: ", "/superkit on", ""),
        ] {
            assert!(citation_only(&example).is_none());
        }
    }

    fn slash_envelope(command: &str, trigger: &str, text: &str) -> Value {
        json!({
            "type": "slash_commands", "accepts_response_payload": true, "envelope_id": "original",
            "payload": {"team_id": "T0TEAM", "channel_id": "C1", "user_id": "U0OWNER",
                "command": command, "trigger_id": trigger, "text": text}
        })
    }

    #[tokio::test]
    async fn only_first_owner_slash_delivery_can_defer_a_usage_spend() {
        let (socket, writer, _dir) = socket(Base::parse("http://127.0.0.1:9").unwrap());
        let envelope = slash_envelope("/usage-reset", "stable.1.hash", "openai-codex/2 1");
        let admitted = socket.slash_command(&envelope, 123).await.unwrap().unwrap();
        assert!(
            matches!(admitted, Admission::Reset { command: UsageReset::Use(target), channel, trigger, received_ms: 123 }
            if target.account() == "openai-codex/2" && channel == "C1" && trigger == "stable.1.hash")
        );
        for (path, replacement) in [
            ("/payload/team_id", "T0OTHER"),
            ("/payload/channel_id", "C1:thread"),
            ("/payload/trigger_id", "bad/id"),
            ("/payload/user_id", "U0OTHER"),
            ("/payload/text", "openai-codex/2 2"),
        ] {
            let mut invalid = envelope.clone();
            *invalid.pointer_mut(path).unwrap() = json!(replacement);
            assert!(!matches!(
                socket.slash_command(&invalid, 123).await,
                Some(Ok(Admission::Reset { .. }))
            ));
        }
        for (key, value) in [
            ("retry_attempt", json!(1)),
            ("retry_reason", json!("timeout")),
        ] {
            let mut retry = envelope.clone();
            retry[key] = value;
            assert!(socket.slash_command(&retry, 123).await.is_none());
        }
        drop(socket);
        writer.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_slack_superkit_retry_cannot_replace_a_newer_setting() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Base::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (socket, writer, _dir) = socket(base);
        let store = socket.store.clone();
        let newer = now_ms() - 100;
        assert_eq!(
            store
                .lead(LeadWrite::Superkit {
                    source: SuperkitSource {
                        relay: "discord".into(),
                        room: "room".into(),
                        message: "newer-command".into(),
                    },
                    sent_ms: newer,
                    enabled: true,
                })
                .await
                .unwrap(),
            crate::store::lead::LeadDone::Done
        );
        let mut envelope = slash_envelope("/superkit", "superseded.1.hash", "off");
        let Admission::Ack(Some(original)) = socket
            .slash_command(&envelope, newer - 1)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected immediate Superkit reply");
        };
        assert!(original.contains("superseded"), "{original}");

        let (halt, halted) = watch::channel(false);
        {
            let run = socket.run(halted);
            tokio::pin!(run);
            let exchange = async {
                let mut ws = tokio_tungstenite::accept_async(open_socket(&listener).await)
                    .await
                    .unwrap();
                for (id, trigger, attempt, setting, reply) in [
                    (
                        "retry",
                        "old.1.hash",
                        Some(1),
                        "on",
                        Some("could not order"),
                    ),
                    (
                        "retry-as-first",
                        "old.1.hash",
                        None,
                        "on",
                        Some("already used"),
                    ),
                    (
                        "new-envelope",
                        "superseded.1.hash",
                        None,
                        "on",
                        Some("already used"),
                    ),
                    (
                        "original",
                        "different-trigger.1.hash",
                        None,
                        "on",
                        Some("already used"),
                    ),
                    ("first", "new.1.hash", None, "off", None),
                ] {
                    envelope["envelope_id"] = json!(id);
                    envelope["payload"]["trigger_id"] = json!(trigger);
                    if let Some(attempt) = attempt {
                        envelope["retry_attempt"] = json!(attempt);
                    } else {
                        envelope.as_object_mut().unwrap().remove("retry_attempt");
                    }
                    ws.send(Frame::text(envelope.to_string())).await.unwrap();
                    let ack = ws.next().await.unwrap().unwrap();
                    let ack: Value = serde_json::from_str(ack.to_text().unwrap()).unwrap();
                    assert_eq!(ack["envelope_id"], id);
                    assert_eq!(ack["payload"]["response_type"], "ephemeral");
                    if let Some(reply) = reply {
                        let text = ack["payload"]["text"].as_str().unwrap();
                        assert!(text.contains(reply), "{ack}");
                    }
                    let saved = store.read(|r| r.meta("superkit.enabled")).await.unwrap();
                    assert_eq!(saved.as_deref(), Some(setting), "{id}: {ack}");
                }
                halt.send(true).unwrap();
            };
            tokio::select! {
                _ = &mut run => panic!("socket stopped before answering the commands"),
                result = tokio::time::timeout(Duration::from_secs(5), exchange) => result.unwrap(),
            }
            assert!(matches!((&mut run).await, Stop::Shutdown));
        }
        drop(store);
        writer.join().unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_post_leaves_its_first_reply_for_redelivery() {
        let (socket, writer, _dir) = socket(Base::parse("http://127.0.0.1:9").unwrap());
        let reply = |channel: &str| {
            json!({"type": "events_api", "envelope_id": "reply",
                "payload": {"team_id": "T0TEAM", "event": {"type": "message", "channel": channel,
                    "user": "U0OWNER", "ts": "2.000001", "thread_ts": "1.000001", "text": "reply"}}})
        };
        let posting = channel_posts("CSLOW").read_owned().await;
        let first = reply("CSLOW");
        let start = tokio::time::Instant::now();
        assert!(socket.admit_envelope(&first, Instant::now()).await.is_err());
        assert!(start.elapsed() >= Duration::from_secs(1));
        assert!(matches!(
            socket
                .admit_envelope(&reply("COTHER"), Instant::now())
                .await,
            Ok(Admission::Ack(None))
        ));
        assert_eq!(socket.store.read(|r| r.queue_keys(NAME)).await.unwrap(), []);
        assert!(matches!(
            socket
                .admit_envelope(&reply("DOTHER"), Instant::now())
                .await,
            Ok(Admission::Ack(None))
        ));
        remember(&socket.store, "CSLOW", "1.000001", "1.000001")
            .await
            .unwrap();
        drop(posting);
        for _ in 0..2 {
            assert!(matches!(
                socket.admit_envelope(&first, Instant::now()).await,
                Ok(Admission::Ack(None))
            ));
        }
        let queue = socket.store.read(|r| r.queue_keys(NAME)).await.unwrap();
        assert_eq!(queue.len(), 2);
        for room in ["CSLOW:1.000001", "DOTHER:1.000001"] {
            assert!(
                queue
                    .iter()
                    .any(|q| q.room == room && q.message == "2.000001")
            );
        }
        drop(socket);
        writer.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_halt_finishes_the_read_envelope_before_stopping() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Base::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (socket, writer, _dir) = socket(base);
        let shared = Arc::clone(&socket.shared);
        let store = socket.store.clone();
        let (halt, halted) = watch::channel(false);
        {
            let run = socket.run(halted);
            tokio::pin!(run);
            let mut ws = tokio::select! {
                _ = &mut run => panic!("socket stopped before connecting"),
                ws = async {
                    tokio_tungstenite::accept_async(open_socket(&listener).await).await
                } => ws.unwrap(),
            };
            // An untagged reply waits for a post's thread record, just as it does while the
            // Web API response to a post is still in flight.
            let posting = channel_posts("C1").read_owned().await;
            tokio::time::pause();
            for (id, event) in [
                (
                    "read",
                    json!({"type": "message", "channel": "C1", "user": "U0OWNER",
                    "ts": "2.000001", "thread_ts": "1.000001", "text": "reply"}),
                ),
                (
                    "next",
                    json!({"type": "message", "channel": "D1", "user": "U0OWNER",
                    "ts": "3.000001", "text": "must wait for the next intake"}),
                ),
            ] {
                let envelope = json!({"type": "events_api", "envelope_id": id,
                    "payload": {"team_id": "T0TEAM", "event": event}});
                ws.send(Frame::text(envelope.to_string())).await.unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                assert!(
                    poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                if shared.health().last_event_ms.is_some() {
                    break;
                }
                assert!(Instant::now() < deadline, "event was not read");
                tokio::task::yield_now().await;
            }
            halt.send(true).unwrap();
            assert!(
                poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx)))
                    .await
                    .is_pending(),
                "halt cancelled an envelope before its admission and acknowledgement"
            );
            tokio::time::resume();
            remember(&store, "C1", "1.000001", "1.000001")
                .await
                .unwrap();
            drop(posting);
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(5), &mut run)
                    .await
                    .unwrap(),
                Stop::Shutdown
            ));
            let ack = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let ack: Value = serde_json::from_str(ack.to_text().unwrap()).unwrap();
            assert_eq!(ack, json!({"envelope_id": "read"}));
            let queue = store.read(|r| r.queue_keys(NAME)).await.unwrap();
            assert_eq!(queue.len(), 1, "the next frame must not be admitted");
            assert_eq!(queue[0].room, "C1:1.000001");
            assert_eq!(queue[0].message, "2.000001");
        }
        drop(store);
        writer.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_halt_interrupts_connecting_and_waiting_for_a_frame() {
        for stage in ["open", "handshake", "frame"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = Base::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            let (socket, writer, _dir) = socket(base);
            let shared = Arc::clone(&socket.shared);
            let (halt, halted) = watch::channel(false);
            {
                let run = socket.run(halted);
                tokio::pin!(run);
                let stream = tokio::select! {
                    _ = &mut run => panic!("socket stopped before {stage}"),
                    stream = async {
                        if stage == "open" {
                            listener.accept().await.unwrap().0
                        } else {
                            open_socket(&listener).await
                        }
                    } => stream,
                };
                // Keep the unanswered request or established socket alive until the halt.
                let (_pending, mut peer) = if stage == "frame" {
                    let ws = tokio::select! {
                        _ = &mut run => panic!("socket stopped before its handshake"),
                        ws = tokio_tungstenite::accept_async(stream) => ws.unwrap(),
                    };
                    (None, Some(ws))
                } else {
                    (Some(stream), None)
                };
                if let Some(ws) = &mut peer {
                    ws.send(Frame::text(json!({"type": "hello"}).to_string()))
                        .await
                        .unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    loop {
                        assert!(
                            poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx)))
                                .await
                                .is_pending()
                        );
                        if shared.health().caught_up {
                            break;
                        }
                        assert!(Instant::now() < deadline, "hello was not handled");
                        tokio::task::yield_now().await;
                    }
                }
                halt.send(true).unwrap();
                assert!(matches!(
                    tokio::time::timeout(Duration::from_secs(1), &mut run)
                        .await
                        .unwrap(),
                    Stop::Shutdown
                ));
            }
            writer.join().unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn a_halt_interrupts_a_pending_catch_up() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Base::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (socket, writer, _dir) = socket(base);
        remember(&socket.store, "C1", "1.000001", "1.000001")
            .await
            .unwrap();
        let shared = Arc::clone(&socket.shared);
        let (halt, halted) = watch::channel(false);
        {
            let run = socket.run(halted);
            tokio::pin!(run);
            let mut ws = tokio::select! {
                _ = &mut run => panic!("socket stopped before connecting"),
                ws = async {
                    tokio_tungstenite::accept_async(open_socket(&listener).await).await
                } => ws.unwrap(),
            };
            ws.send(Frame::text(json!({"type": "hello"}).to_string()))
                .await
                .unwrap();
            // Keep the catch-up HTTP request unanswered, as with an unresponsive Web API.
            let (_pending, request) = tokio::select! {
                _ = &mut run => panic!("socket stopped before catch-up"),
                request = async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    (stream, line)
                } => request,
            };
            assert!(
                request.starts_with("GET /conversations.replies?"),
                "{request}"
            );
            tokio::time::pause();
            halt.send(true).unwrap();
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(1), &mut run).await,
                Ok(Stop::Shutdown)
            ));
            assert!(!shared.health().caught_up);
            tokio::time::resume();
        }
        writer.join().unwrap().unwrap();
    }

    /// A round reads each queued message when its turn comes, not all of them up front: one that
    /// left the queue while the round ran is not handed off (#306).
    #[tokio::test]
    async fn a_round_reads_each_queued_message_at_its_turn() {
        let (socket, writer, _dir) = socket(Base::parse("http://127.0.0.1:9").unwrap());
        let store = socket.store.clone();
        for room in ["C1", "C2"] {
            let baseline = RelayWrite::Baseline {
                relay: NAME.into(),
                room: room.into(),
                position: 0,
                parent: None,
            };
            store.relay(baseline).await.unwrap();
        }
        for (room, seq) in [("C1", 1), ("C1", 2), ("C2", 3)] {
            let arrive = RelayWrite::Arrive {
                relay: NAME.into(),
                position_dedupe: true,
                room: room.into(),
                message: seq.to_string(),
                seq,
                parent: None,
                raw: "{}".into(),
            };
            assert_eq!(
                store.relay(arrive).await.unwrap(),
                crate::store::relay::RelayDone::Arrived(Arrived::Queued)
            );
        }
        let pipeline = Arc::clone(&socket.round.core);
        let handed = Mutex::new(Vec::new());
        pipeline
            .drain(|row| {
                handed.lock().unwrap().push(row.message.clone());
                let pipeline = Arc::clone(&pipeline);
                async move {
                    // Another path finishes C2's message while the round runs.
                    if row.message == "1" {
                        pipeline.finish("C2", "3", None).await?;
                    }
                    Ok(crate::relay::pipeline::Step::Done)
                }
            })
            .await
            .unwrap();
        assert_eq!(*handed.lock().unwrap(), ["1", "2"]);
        drop((socket, pipeline, store));
        writer.join().unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_acknowledgement_has_a_deadline() {
        let (stream, mut peer) = tokio::io::duplex(1);
        let io: Box<dyn http::Io> = Box::new(stream);
        let mut ws = http::WebSocket::from_raw_socket(
            io,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let started = tokio::time::Instant::now();
        // The peer stays open but never drains its one-byte buffer. The outer deadline makes
        // removing the send timeout fail rather than leaving the test hung as well.
        let why = tokio::time::timeout(Duration::from_secs(1), acknowledge(&mut ws, "read", None))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(why, "acknowledgement not sent within 500 ms");
        assert!(started.elapsed() >= ACK_WITHIN);
        assert!(started.elapsed() < Duration::from_secs(1));
        // connect returns on this error, dropping the partially written socket, not the queue.
        drop(ws);
        let mut byte = [0];
        peer.read_exact(&mut byte).await.unwrap();
        assert_eq!(peer.read(&mut byte).await.unwrap(), 0);
    }

    #[test]
    fn catch_up_errors_retry_only_when_transient() {
        for (status, why) in [
            (None, "send failed"),
            (Some(401), "refused"),
            (Some(408), "refused"),
            (Some(429), "rate limited"),
            (Some(500), "refused"),
            (Some(503), "refused"),
            (Some(599), "refused"),
            (Some(200), "ratelimited"),
            (Some(200), "no success field"),
            (Some(200), "invalid_auth"),
            (Some(200), "token_expired"),
            (Some(200), "token_revoked"),
            (Some(200), "account_inactive"),
            (Some(200), "not_authed"),
        ]
        .into_iter()
        .chain(UNCERTAIN_ERRORS.map(|why| (Some(200), why)))
        {
            let error = ApiError {
                status,
                ..ApiError::refused(why)
            };
            assert!(retry_catch_up(&error), "{error}");
        }
        for (status, why) in [
            (200, "thread_not_found"),
            (200, "channel_not_found"),
            (200, "not_in_channel"),
            (200, "missing_scope"),
            (403, "refused"),
            (404, "refused"),
        ] {
            let error = ApiError {
                status: Some(status),
                ..ApiError::refused(why)
            };
            assert!(!retry_catch_up(&error), "{error}");
        }
    }

    #[test]
    fn timestamps_rooms_and_urls() {
        assert!(valid_ts("1700000000.000100") && !valid_ts("1700000000") && !valid_ts("a.1"));
        assert_eq!(ts_seq("1.5"), Some(1_500_000));
        assert_eq!(seq_ts(1_500_000), "1.500000");
        assert_eq!(room_of("C1:1.000002"), Some(("C1", Some("1.000002"))));
        assert_eq!(room_of("U1"), None);
        assert_eq!(
            upload_path("https://files.slack.com/upload/v1/abc"),
            Some("/upload/v1/abc")
        );
        assert_eq!(
            upload_path("https://FILES.SLACK.COM/upload/v1/abc?ticket=%2F"),
            Some("/upload/v1/abc?ticket=%2F")
        );
        for url in [
            "https://files.slack.com.evil.example/upload/v1/abc",
            "https://user:pw@files.slack.com/upload/v1/abc",
            "https://files.slack.com:443/upload/v1/abc",
            "http://files.slack.com/upload/v1/abc",
            "https://files.slack.com/other",
        ] {
            assert_eq!(upload_path(url), None);
        }
        assert!(
            Base::service_socket(
                "wss://wss-primary.slack.com/link/?ticket=1",
                "slack.com",
                false
            )
            .is_some()
        );
        assert!(Base::service_socket("wss://evil.example/link", "slack.com", false).is_none());
        assert!(Base::service_socket("ws://127.0.0.1:9/link", "slack.com", true).is_some());
        assert!(Base::service_socket("ws://127.0.0.1:9/link", "slack.com", false).is_none());
    }

    #[tokio::test]
    async fn slack_private_posts_reject_conversations_before_connecting() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = Api {
            base: Base::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap(),
            tokens: tokens("app=xapp-test\napi=xoxb-test").unwrap(),
        };
        for target in ["C0PUBLIC", "G0GROUP", "D0OTHER", "U1,U2", "W1:1.0"] {
            tokio::select! {
                result = api.send_private(target, "synthetic") => assert!(result.is_err()),
                _ = listener.accept() => panic!("connected for {target}"),
            }
        }
    }

    #[test]
    fn token_file_names_both_tokens_of_the_app() {
        let app = format!("xapp-{}", "1-A1-1-abc");
        let bot = format!("xoxb-{}", "1-2-abc");
        let user = format!("xoxp-{}", "1-2-abc");
        assert!(tokens(&format!("app={app}\napi={bot}\n")).is_ok());
        assert!(tokens(&format!("app={app}\napi={user}")).is_err());
        assert!(tokens(&format!("api={bot}")).is_err());
    }

    /// Both tokens of the Slack file are masked once its client is made.
    #[test]
    fn the_slack_tokens_read_are_masked() {
        let dir = crate::sys::fs::tests::scratch("slack-tokens");
        let file = dir.join("slack-tokens");
        let (app, bot) = (
            format!("xapp-{}", "1-Q-fern-9"),
            format!("xoxb-{}", "7-k-quill-3"),
        );
        let text = format!("app={app}\napi={bot}\n");
        crate::sys::fs::create_atomic(&file, text.as_bytes()).unwrap();
        let mut config = Config::default();
        config.slack.token_file = Some(file);
        assert!(Api::from_config(&config, &dir.join("config.toml")).is_ok());
        let both = format!("{app} {bot}");
        assert_eq!(crate::sys::secrets::mask_known(&both), "[masked] [masked]");
    }
}
