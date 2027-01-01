//! Discord REST posting (DISC-OUT-01, 03, 06, 23, 24, 27): resolve a destination by ID or unique
//! name, refuse forum and media channels, apply the outgoing text checks, render tables, split, and
//! post the parts in order. Every create parses no mentions and carries a nonce Discord enforces,
//! derived from the logical message, so a repeat after an uncertain outcome returns the existing
//! message instead of a duplicate. Rate-limit buckets are honoured before sending.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use hyper::Method;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use ring::digest;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use tokio::time::Instant;
use twilight_model::channel::ChannelType;
use twilight_model::channel::message::{
    AllowedMentions, MessageFlags, MessageReference, MessageReferenceType, MessageType,
};
use twilight_model::gateway::connection_info::ConnectionInfo;
use twilight_model::http::interaction::InteractionResponseType;
use twilight_model::id::{Id, marker::GenericMarker};

// Use the literal route template for the limiter, never its formatted IDs or tokens.
macro_rules! route {
    ($method:ident, $path:literal) => {
        Route {
            method: hyper::Method::$method,
            path: $path.into(),
            bucket: (concat!(stringify!($method), $path), None),
        }
    };
    ($method:ident, $path:literal, $major:expr $(,)?) => {
        Route {
            method: hyper::Method::$method,
            path: format!($path).into(),
            bucket: (concat!(stringify!($method), $path), $major),
        }
    };
}

pub(crate) mod away;
pub(crate) mod bots;
pub(crate) mod form;
pub(crate) mod gateway;
pub(crate) mod intake;
pub(crate) mod questions;
pub(crate) mod rooms;
pub(crate) mod tap;
pub(crate) mod threadless;
pub(crate) mod threads;
pub(crate) mod types;

use super::http::{self, Base, Kind, Outcome, Policy, Response};
use super::text::{self, Checks, DISCORD_LIMIT};

/// The real API; tests use a loopback base instead (DISC-OUT req. 10).
pub(crate) const API: &str = "https://discord.com/api/v10";
/// Longest text accepted for one post (DISC-OUT req. 13).
const INPUT_MAX: usize = 256 * 1024;
/// Discord's nonce length limit.
const NONCE_LEN: usize = 25;
/// Retry well inside Discord's short nonce deduplication window, never after an old restart.
const NONCE_RETRY_MS: i64 = 60_000;
/// Channel types cached at most; the cache starts over when full (each lane thread adds one).
const CHANNEL_TYPES_MAX: usize = 512;

/// Discord's unknown-message error code (DISC-OUT req. 26).
const UNKNOWN_MESSAGE: u64 = 10_008;
/// Discord's unknown-channel error code (a deleted thread).
const UNKNOWN_CHANNEL: u64 = 10_003;
/// Discord's "operation cannot be performed on an archived thread" error code.
const ARCHIVED_THREAD: u64 = 50_083;
/// Discord's epoch, in Unix milliseconds.
const EPOCH_MS: u64 = 1_420_070_400_000;
/// Receipt marks encoded for the reaction path: hourglass (U+23F3), check mark (U+2705)
/// and warning (U+26A0 U+FE0F) for a failed turn without an answer (DISC-OUT req. 30).
pub(crate) const SEEN: &str = "%E2%8F%B3";
pub(crate) const DONE: &str = "%E2%9C%85";
pub(crate) const FAILED: &str = "%E2%9A%A0%EF%B8%8F";

/// A callback's share of Discord's three-second interaction window.
const CALLBACK_BUDGET: Duration = Duration::from_millis(2_500);

/// Discord subtext describes the live session, not its configured startup selector.
pub(crate) fn session_footer(session: &crate::host::Snapshot, checks: &Checks) -> Option<String> {
    let model = session.routed_model()?;
    let effort = session.thinking.as_deref()?;
    let role = match session.role {
        crate::host::Role::Lead => "lead",
        crate::host::Role::Lane => "lane",
    };
    if model.is_empty()
        || effort.is_empty()
        || model.contains(['`', '\r', '\n'])
        || !effort
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let line = format!("\n-# {role} · `{model}` · {effort}");
    let line = crate::sys::secrets::mask(&line);
    text::check(&line, checks).ok()?;
    Some(line.into_owned())
}

/// A Discord ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Snowflake(Id<GenericMarker>);

impl Snowflake {
    /// Parses the canonical decimal form only.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        // Twilight also accepts padded IDs and a leading '+'. Neither proves identity.
        if text.starts_with(['0', '+']) {
            return None;
        }
        text.parse().ok().map(Self)
    }

    /// The ID as an ordering number for the store (IDs stay below 2^63 until 2084).
    pub(crate) fn seq(self) -> i64 {
        i64::try_from(self.0.get()).unwrap_or(i64::MAX)
    }

    /// When Discord made the ID, in Unix milliseconds.
    pub(crate) fn sent_ms(self) -> i64 {
        i64::try_from((self.0.get() >> 22).saturating_add(EPOCH_MS)).unwrap_or(i64::MAX)
    }

    /// The smallest ID made at Unix time `ms`.
    pub(crate) fn at_ms(ms: i64) -> i64 {
        let since = u64::try_from(ms).unwrap_or(0).saturating_sub(EPOCH_MS);
        i64::try_from(since << 22).unwrap_or(i64::MAX)
    }
}

/// A REST failure: the HTTP status and Discord's error code when an answer came, and a reason that
/// never carries a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RestError {
    pub(crate) status: Option<u16>,
    pub(crate) code: Option<u64>,
    pub(crate) why: String,
    /// The request may have taken effect.
    pub(crate) uncertain: bool,
}

impl fmt::Display for RestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.why)
    }
}

impl RestError {
    /// The channel permission a refused read lacks: View Channel when the channel cannot be seen
    /// (50001, or 404), Read Message History when Discord says permissions are missing (50013).
    /// `None` for any other failure.
    pub(crate) fn missing_permission(&self) -> Option<&'static str> {
        match (self.status, self.code) {
            (_, Some(50001)) | (Some(404), _) => Some("View Channel"),
            (_, Some(50013)) => Some("Read Message History"),
            _ => None,
        }
    }

    fn refused(why: &str) -> Self {
        Self {
            status: None,
            code: None,
            why: why.into(),
            uncertain: false,
        }
    }

    fn uncertain(why: &str) -> Self {
        Self {
            uncertain: true,
            ..Self::refused(why)
        }
    }

    fn response(outcome: Outcome) -> Result<Response, Self> {
        Err(match outcome {
            Outcome::Done(resp) => return Ok(resp),
            Outcome::Rejected(resp) => {
                // Only the code, sometimes sent as text. Never echo a provider's message.
                #[derive(Deserialize)]
                struct DiscordError {
                    code: Value,
                }
                let code = serde_json::from_slice::<DiscordError>(&resp.body)
                    .ok()
                    .and_then(|e| e.code.as_u64().or_else(|| e.code.as_str()?.parse().ok()));
                let status = resp.status;
                Self {
                    status: Some(status),
                    code,
                    why: match code {
                        Some(code) => format!("HTTP {status}, Discord error {code}"),
                        None => format!("HTTP {status}"),
                    },
                    uncertain: false,
                }
            }
            Outcome::RateLimited(d) => Self {
                status: Some(429),
                code: None,
                why: format!("rate limited for {} s", d.as_secs()),
                uncertain: false,
            },
            Outcome::Failed(why) => Self {
                status: None,
                code: None,
                why,
                uncertain: false,
            },
            Outcome::Uncertain(why) => Self {
                status: None,
                code: None,
                why,
                uncertain: true,
            },
        })
    }

    /// 404 with Discord's unknown-message code.
    pub(crate) fn unknown_message(&self) -> bool {
        self.status == Some(404) && self.code == Some(UNKNOWN_MESSAGE)
    }

    /// 404 with Discord's unknown-channel code: the channel or thread is gone.
    pub(crate) fn unknown_channel(&self) -> bool {
        self.status == Some(404) && self.code == Some(UNKNOWN_CHANNEL)
    }

    /// An archived thread refused the change: it takes it once opened again.
    pub(crate) fn archived(&self) -> bool {
        self.code == Some(ARCHIVED_THREAD)
    }

    /// A definite refusal of the channel itself: no access (403), unknown channel, or an archived
    /// thread the bot may not reopen.
    pub(crate) fn closed(&self) -> bool {
        self.status == Some(403) || self.unknown_channel() || self.code == Some(ARCHIVED_THREAD)
    }
}

impl fmt::Display for Snowflake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A destination as configured: an exact channel or thread ID, or a channel name in the guild.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChannelRef {
    Id(Snowflake),
    Name(String),
}

impl ChannelRef {
    /// Digits are an ID; anything else is a name, with a leading `#` ignored.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        if let Some(id) = Snowflake::parse(text) {
            return Some(Self::Id(id));
        }
        let name = text.strip_prefix('#').unwrap_or(text).trim();
        (!name.is_empty() && !name.bytes().all(|b| b.is_ascii_digit()))
            .then(|| Self::Name(name.to_string()))
    }
}

/// How a post ended (MSG-05): confirmed parts are never deleted or re-sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Sent {
    Confirmed,
    /// Nothing more was created; the reason names status and Discord's error code, never a token.
    Rejected(String),
    /// The last part may or may not exist.
    Uncertain(String),
}

/// A confirmed message in the requested channel. Replies and decision cards also check the
/// returned message against the specific request they made.
#[derive(Debug)]
pub(crate) struct Created {
    pub(crate) id: Snowflake,
    pub(crate) body: Value,
}

impl Created {
    fn confirm(channel: Snowflake, body: Value) -> Result<Self, RestError> {
        let Some((id, _)) = types::ids(&body).filter(|(_, room)| *room == channel) else {
            return Err(RestError::uncertain(
                "Discord's acknowledgement named no message in this channel",
            ));
        };
        Ok(Self { id, body })
    }

    fn linked(&self, channel: Snowflake, source: Snowflake) -> bool {
        let Some(reference) = self.body.get("message_reference") else {
            return false;
        };
        types::message_type(&self.body) == Some(MessageType::Reply)
            && reference
                .get("message_id")
                .and_then(Value::as_str)
                .and_then(Snowflake::parse)
                == Some(source)
            && reference
                .get("channel_id")
                .is_none_or(|id| id.as_str().and_then(Snowflake::parse) == Some(channel))
    }
}

/// The result of one post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Posted {
    pub(crate) channel: Option<Snowflake>,
    /// Confirmed message IDs, in order.
    pub(crate) ids: Vec<Snowflake>,
    pub(crate) outcome: Sent,
}

/// Text that passed the outgoing checks, rendered and split into Discord message parts.
pub(crate) struct PostText(Vec<String>);

/// HTTP method and route template, scoped to a channel, guild or webhook when applicable.
type Bucket = (&'static str, Option<Snowflake>);

struct Route {
    method: Method,
    path: std::borrow::Cow<'static, str>,
    bucket: Bucket,
}

fn history(channel: Snowflake, before: Option<Snowflake>, limit: u8) -> Route {
    use std::fmt::Write as _;
    let mut route = route!(GET, "/channels/{channel}/messages", Some(channel));
    let path = route.path.to_mut();
    let _ = write!(path, "?limit={limit}");
    if let Some(before) = before {
        let _ = write!(path, "&before={before}");
    }
    route
}

#[derive(Default)]
struct Limits {
    routes: HashMap<Bucket, Instant>,
    global: Option<Instant>,
}

/// A thread's parent is fixed. A non-thread's parent is a category and may change.
type ChannelInfo = (ChannelType, Option<Snowflake>);

/// A REST client for one bot.
pub(crate) struct Rest {
    base: Base,
    auth: HeaderValue,
    /// For the Gateway identify; never logged.
    token: String,
    guild: Option<Snowflake>,
    bot_id: OnceCell<Snowflake>,
    limits: Mutex<Limits>,
    channel_types: Mutex<HashMap<Snowflake, ChannelInfo>>,
}

impl fmt::Debug for Rest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rest")
            .field("guild", &self.guild)
            .finish_non_exhaustive()
    }
}

fn channel_kind(channel: &Value) -> Option<ChannelType> {
    ChannelType::deserialize(channel.get("type")?).ok()
}

/// Time left since the original attempt, including any wait for a slot or a store write.
pub(crate) fn replay_window(attempted_ms: Option<i64>) -> Option<Duration> {
    let age = crate::sys::now_ms().checked_sub(attempted_ms?)?;
    if !(0..NONCE_RETRY_MS).contains(&age) {
        return None;
    }
    let millis = u64::try_from(NONCE_RETRY_MS - age).ok()?;
    Some(Duration::from_millis(millis))
}

/// Recheck at dispatch: a transport waiting on a rate limit must not outlive the nonce.
pub(crate) async fn replay<T>(
    attempted_ms: Option<i64>,
    send: impl Future<Output = T>,
) -> Option<T> {
    let remaining = replay_window(attempted_ms)?;
    tokio::select! {
        biased;
        () = tokio::time::sleep(remaining) => None,
        result = send => Some(result),
    }
}

/// The deterministic nonce of part `index` of a logical message.
pub(crate) fn nonce(seed: &str, index: usize) -> String {
    let hash = digest::digest(&digest::SHA256, format!("cataly:{seed}:{index}").as_bytes());
    let mut out = crate::sys::hex(hash.as_ref());
    out.truncate(NONCE_LEN);
    out
}

impl Rest {
    pub(crate) fn new(base: Base, token: &str, guild: Option<Snowflake>) -> Result<Self, String> {
        let mut auth = HeaderValue::from_str(&format!("Bot {}", token.trim()))
            .map_err(|_| "the Discord token contains invalid characters".to_string())?;
        auth.set_sensitive(true);
        Ok(Self {
            base,
            auth,
            token: token.trim().to_string(),
            guild,
            bot_id: OnceCell::new(),
            limits: Mutex::default(),
            channel_types: Mutex::default(),
        })
    }

    /// The bot token, for the Gateway identify.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// One request under the shared policy, waiting first for its route's bucket and the global
    /// limit, and recording the rate-limit headers of every answer.
    async fn request(&self, route: Route, body: Option<Body>, kind: Kind) -> Outcome {
        let Route {
            method,
            path,
            bucket,
        } = route;
        let wait_until = {
            let limits = self.limits.lock().unwrap_or_else(PoisonError::into_inner);
            limits.routes.get(&bucket).copied().max(limits.global)
        };
        if let Some(until) = wait_until
            && let Some(wait) = until.checked_duration_since(Instant::now())
        {
            // Waiting for a prior bucket is not a second delivery attempt. A single
            // attempt still returns its own 429 immediately, without replaying it.
            if wait > Duration::from_secs(60)
                || matches!(&body, Some(Body::Callback(_, deadline)) if until >= *deadline)
            {
                return Outcome::RateLimited(wait);
            }
            tokio::time::sleep_until(until).await;
        }
        let mut headers = if path.starts_with("/interactions/") || path.starts_with("/webhooks/") {
            Vec::new()
        } else {
            vec![(AUTHORIZATION, self.auth.clone())]
        };
        let mut policy = Policy::RELAY;
        let bytes = match body {
            None => None,
            Some(Body::Json(v)) => Some(v.to_string().into_bytes()),
            Some(Body::Callback(v, deadline)) => {
                // Only the start of an attempt must fit the interaction window. Kind::Once
                // retries known non-delivery only, never an uncertain acknowledgement.
                policy.budget = deadline.saturating_duration_since(Instant::now());
                if policy.budget.is_zero() {
                    return Outcome::Failed("interaction window elapsed".into());
                }
                Some(v.to_string().into_bytes())
            }
            Some(Body::Form(bytes, kind)) => {
                policy = Policy::UPLOAD;
                let Ok(kind) = HeaderValue::try_from(kind) else {
                    return Outcome::Failed("invalid Discord form content type".into());
                };
                headers.push((CONTENT_TYPE, kind));
                Some(bytes)
            }
        };
        let req = http::Request {
            method,
            path: &path,
            headers,
            json: bytes.map(Into::into),
            kind,
        };
        http::call(&self.base, &req, policy, |resp| {
            self.observe(bucket, resp);
        })
        .await
    }

    fn observe(&self, route: Bucket, resp: &Response) {
        let seconds = |name: &str| {
            resp.header(name)
                .and_then(|v| v.parse::<f64>().ok())
                .and_then(http::server_delay)
        };
        let exhausted = resp.header("x-ratelimit-remaining") == Some("0");
        if !exhausted && resp.status != 429 {
            return;
        }
        let (delay, global) = resp.rate_limit();
        let retry = (resp.status == 429).then(|| delay.unwrap_or(Duration::from_secs(1)));
        let mut limits = self.limits.lock().unwrap_or_else(PoisonError::into_inner);
        if global {
            limits.global = limits.global.max(retry.map(deadline));
        }
        if let Some(after) = seconds("x-ratelimit-reset-after")
            .filter(|_| exhausted)
            .max(retry.filter(|_| !global))
        {
            let now = Instant::now();
            limits.routes.retain(|_, until| *until > now);
            let until = deadline(after);
            limits
                .routes
                .entry(route)
                .and_modify(|t| *t = (*t).max(until))
                .or_insert(until);
        }
    }

    async fn get(&self, route: Route) -> Result<Value, RestError> {
        self.call(route, None, Kind::Read).await
    }

    /// An exact ID, or the one channel in the guild with that name (DISC-OUT req. 12).
    pub(crate) async fn resolve(&self, dest: &ChannelRef) -> Result<Snowflake, String> {
        let name = match dest {
            ChannelRef::Id(id) => return Ok(*id),
            ChannelRef::Name(name) => name,
        };
        let guild = self
            .guild
            .ok_or("a channel name needs [discord] guild in the config")?;
        self.resolve_name(guild, name).await
    }

    async fn resolve_name(&self, guild: Snowflake, name: &str) -> Result<Snowflake, String> {
        let all = self.guild_channels(guild).await.map_err(|e| e.why)?;
        let mut matches = all
            .iter()
            .filter(|c| c.get("name").and_then(Value::as_str) == Some(name))
            .filter_map(|c| Snowflake::parse(c.get("id")?.as_str()?));
        let Some(first) = matches.next() else {
            return Err(format!("no channel named '{name}' in the guild"));
        };
        match matches.count() {
            0 => Ok(first),
            more => Err(format!(
                "{} channels are named '{name}'; use the ID",
                more + 1
            )),
        }
    }

    async fn channel_type(&self, id: Snowflake) -> Result<ChannelInfo, String> {
        if let Some(t) = self
            .channel_types
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
        {
            return Ok(*t);
        }
        let channel = self.channel(id).await.map_err(|e| e.why)?;
        let kind = channel_kind(&channel).ok_or("Discord did not report the channel type")?;
        let parent = if kind.is_thread() {
            let Some(parent) = channel
                .get("parent_id")
                .and_then(Value::as_str)
                .and_then(Snowflake::parse)
            else {
                return Ok((kind, None));
            };
            Some(parent)
        } else {
            None
        };
        cache_type(
            &mut self
                .channel_types
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            id,
            (kind, parent),
        );
        Ok((kind, parent))
    }

    /// Posts `text` to `dest` in parts; `seed` names the logical message for its nonces.
    pub(crate) async fn post(
        &self,
        dest: &ChannelRef,
        text: &str,
        seed: &str,
        checks: &Checks,
    ) -> Posted {
        self.post_with(dest, text, seed, checks, &[], None).await
    }

    pub(crate) fn prepare_post_text(text: &str, checks: &Checks) -> Result<PostText, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("empty text".into());
        }
        if text.len() > INPUT_MAX {
            return Err("text over 256 KiB".into());
        }
        text::check(text, checks)
            .map_err(|why| format!("refused by the outgoing text checks: {why}"))?;
        text::split(&text::render_tables(text), DISCORD_LIMIT)
            .map(PostText)
            .ok_or_else(|| "empty text".into())
    }

    /// [`Rest::post`] with `files` attached to the last part (EVR req. 66).
    async fn post_with(
        &self,
        dest: &ChannelRef,
        text: &str,
        seed: &str,
        checks: &Checks,
        files: &[Upload<'_>],
        bots: Option<&crate::lanes::bots::Bots>,
    ) -> Posted {
        let refuse = |channel, why: String| Posted {
            channel,
            ids: Vec::new(),
            outcome: Sent::Rejected(why),
        };
        let text = match Self::prepare_post_text(text, checks) {
            Ok(text) => text,
            Err(why) => return refuse(None, why),
        };
        let channel = match self.resolve(dest).await {
            Ok(id) => id,
            Err(why) => return refuse(None, why),
        };
        let at = match self.channel_type(channel).await {
            Ok((ChannelType::GuildForum | ChannelType::GuildMedia, _)) => {
                return refuse(
                    Some(channel),
                    "a forum or media channel takes no plain post; target one of its threads"
                        .into(),
                );
            }
            Ok((kind, parent)) if kind.is_thread() => parent,
            Ok(_) => Some(channel),
            Err(why) => return refuse(Some(channel), format!("channel not readable: {why}")),
        };
        self.post_parts(
            channel,
            text,
            seed,
            files,
            Kind::Idempotent,
            bots.map(|bots| (bots, at)),
        )
        .await
    }

    /// Sends to a caller-verified text channel, without retrying an uncertain POST.
    pub(crate) async fn post_prepared_once(
        &self,
        channel: Snowflake,
        text: PostText,
        seed: &str,
    ) -> Posted {
        self.post_parts(channel, text, seed, &[], Kind::Single, None)
            .await
    }

    async fn post_parts(
        &self,
        channel: Snowflake,
        PostText(parts): PostText,
        seed: &str,
        files: &[Upload<'_>],
        kind: Kind,
        lane: Option<(&crate::lanes::bots::Bots, Option<Snowflake>)>,
    ) -> Posted {
        let mut posted = Posted {
            channel: Some(channel),
            ids: Vec::new(),
            outcome: Sent::Confirmed,
        };
        for (index, part) in parts.iter().enumerate() {
            if let Some((bots, at)) = lane
                && let Err(why) = bots.check_lane(at).await
            {
                posted.outcome = Sent::Rejected(why);
                break;
            }
            let body = json!({ "content": part, "nonce": nonce(seed, index) });
            let attached = if index + 1 == parts.len() { files } else { &[] };
            match self.create_as(channel, body, attached, kind).await {
                Ok(created) => posted.ids.push(created.id),
                Err(error) => {
                    posted.outcome = if error.uncertain {
                        Sent::Uncertain(error.why)
                    } else {
                        Sent::Rejected(error.why)
                    };
                    break;
                }
            }
        }
        posted
    }
}

/// The instant `after` from now. A delay too long to add (a server may send any number) ends about
/// 30 years from now instead of panicking: still far longer than a request may wait.
fn deadline(after: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(after)
        .unwrap_or_else(|| now + Duration::from_hours(30 * 365 * 24))
}

impl Rest {
    /// One call; the parsed body (`null` for an empty one) or why it failed.
    async fn call(&self, route: Route, body: Option<Body>, kind: Kind) -> Result<Value, RestError> {
        let resp = RestError::response(self.request(route, body, kind).await)?;
        if resp.body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&resp.body).map_err(|_| RestError {
            status: Some(resp.status),
            code: None,
            why: "Discord sent an unreadable answer".into(),
            uncertain: kind != Kind::Read,
        })
    }

    /// The bot account (DISC-IN req. 1).
    pub(crate) async fn me(&self) -> Result<Value, RestError> {
        self.get(route!(GET, "/users/@me")).await
    }

    /// The immutable bot ID for history matching, cached only on this client after a successful
    /// read. Account checks and profile reads still use `me` for the current facts.
    pub(crate) async fn bot_id(&self) -> Result<Snowflake, String> {
        self.bot_id
            .get_or_try_init(|| async {
                self.me()
                    .await
                    .map_err(|error| error.to_string())?
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(Snowflake::parse)
                    .ok_or_else(|| "Discord did not identify the bot".to_string())
            })
            .await
            .copied()
    }

    /// The direct-message channel with `user`; Discord answers the same channel every time.
    pub(crate) async fn dm(&self, user: Snowflake) -> Result<Snowflake, RestError> {
        let channel = self
            .call(
                route!(POST, "/users/@me/channels"),
                Some(Body::Json(json!({ "recipient_id": user.0 }))),
                Kind::Idempotent,
            )
            .await?;
        // A channel ID alone does not prove who can read the message.
        if channel_kind(&channel) != Some(ChannelType::Private)
            || channel
                .get("guild_id")
                .is_some_and(|guild| !guild.is_null())
            || !matches!(
                channel.get("recipients").and_then(Value::as_array).map(Vec::as_slice),
                Some([recipient]) if types::id_of(recipient.get("id")) == Some(user)
            )
        {
            return Err(RestError::refused(
                "Discord did not confirm the DM recipient",
            ));
        }
        types::id_of(channel.get("id"))
            .ok_or_else(|| RestError::refused("Discord named no direct-message channel"))
    }

    /// The application: flags and the interactions endpoint (DISC-IN req. 2, DISC-OUT req. 68).
    pub(crate) async fn application(&self) -> Result<Value, RestError> {
        self.get(route!(GET, "/applications/@me")).await
    }

    /// Registers this one command by name without replacing any other app commands.
    async fn register_command(
        &self,
        application: Snowflake,
        command: Value,
    ) -> Result<(), RestError> {
        self.call(
            route!(POST, "/applications/{application}/commands", None),
            Some(Body::Json(command)),
            Kind::Idempotent,
        )
        .await
        .map(drop)
    }

    /// Sets the application's flags. Discord takes only the limited intent flags from a bot.
    pub(crate) async fn set_application_flags(&self, flags: u64) -> Result<Value, RestError> {
        self.set_application(json!({ "flags": flags })).await
    }

    /// Edits the application (`flags`, or `icon` as an image data URI); returns it as Discord
    /// answers.
    pub(crate) async fn set_application(&self, fields: Value) -> Result<Value, RestError> {
        self.call(
            route!(PATCH, "/applications/@me"),
            Some(Body::Json(fields)),
            Kind::Idempotent,
        )
        .await
    }

    /// The servers the bot is in (at most 200 per page; a Cataly bot is in one or a few).
    pub(crate) async fn guilds(&self) -> Result<Vec<Value>, RestError> {
        let v = self.get(route!(GET, "/users/@me/guilds")).await?;
        list(v, "Discord sent no server list")
    }

    /// Every channel of a guild.
    pub(crate) async fn guild_channels(&self, guild: Snowflake) -> Result<Vec<Value>, RestError> {
        let v = self
            .get(route!(GET, "/guilds/{guild}/channels", Some(guild)))
            .await?;
        list(v, "Discord sent no channel list")
    }

    /// Never retry an uncertain creation: the next setup finds the channel by name.
    async fn create_guild_channel(
        &self,
        guild: Snowflake,
        body: Value,
    ) -> Result<Value, RestError> {
        self.call(
            route!(POST, "/guilds/{guild}/channels", Some(guild)),
            Some(Body::Json(body)),
            Kind::Once,
        )
        .await
    }

    /// Creates one text channel inside the category `parent`.
    pub(crate) async fn create_text_channel(
        &self,
        guild: Snowflake,
        name: &str,
        topic: &str,
        parent: Snowflake,
    ) -> Result<Value, RestError> {
        self.create_guild_channel(
            guild,
            json!({ "name": name, "type": ChannelType::GuildText, "topic": topic, "parent_id": parent.0 }),
        )
        .await
    }

    /// Creates one forum (channel type 15) with a tag for each name in `tags`.
    pub(crate) async fn create_forum(
        &self,
        guild: Snowflake,
        name: &str,
        topic: &str,
        parent: Option<Snowflake>,
        tags: &[&str],
    ) -> Result<Value, RestError> {
        let tags: Vec<Value> = tags.iter().map(|t| json!({ "name": t })).collect();
        let mut body = json!({"name": name, "type": ChannelType::GuildForum, "topic": topic, "available_tags": tags});
        if let Some(parent) = parent {
            put(&mut body, "parent_id", json!(parent.0));
        }
        self.create_guild_channel(guild, body).await
    }

    /// Creates one category (channel type 4).
    pub(crate) async fn create_category(
        &self,
        guild: Snowflake,
        name: &str,
    ) -> Result<Value, RestError> {
        self.create_guild_channel(
            guild,
            json!({ "name": name, "type": ChannelType::GuildCategory }),
        )
        .await
    }

    /// Creates one voice channel (channel type 2).
    pub(crate) async fn create_voice_channel(
        &self,
        guild: Snowflake,
        name: &str,
    ) -> Result<Value, RestError> {
        self.create_guild_channel(
            guild,
            json!({ "name": name, "type": ChannelType::GuildVoice }),
        )
        .await
    }

    /// One server: its roles with their permissions, and its owner.
    pub(crate) async fn guild(&self, guild: Snowflake) -> Result<Value, RestError> {
        self.get(route!(GET, "/guilds/{guild}", Some(guild))).await
    }

    /// One member of a server: the roles it has.
    pub(crate) async fn member(&self, guild: Snowflake, user: &str) -> Result<Value, RestError> {
        let user = Snowflake::parse(user)
            .ok_or_else(|| RestError::refused("Discord named no member ID"))?;
        self.get(route!(GET, "/guilds/{guild}/members/{user}", Some(guild)))
            .await
    }

    /// The Gateway URL Discord names.
    pub(crate) async fn gateway_url(&self) -> Result<String, RestError> {
        ConnectionInfo::deserialize(self.get(route!(GET, "/gateway")).await?)
            .map(|info| info.url)
            .map_err(|_| RestError::refused("Discord named no Gateway URL"))
    }

    pub(crate) async fn channel(&self, id: Snowflake) -> Result<Value, RestError> {
        self.get(route!(GET, "/channels/{id}", Some(id))).await
    }

    /// A history page, newest first (DISC-IN req. 31).
    pub(crate) async fn messages(
        &self,
        channel: Snowflake,
        before: Option<Snowflake>,
        limit: u8,
    ) -> Result<Vec<Value>, RestError> {
        let v = self.get(history(channel, before, limit)).await?;
        list(v, "Discord sent no message list")
    }

    /// An empty history page alone does not prove absence when history permission is missing.
    /// `Err` keeps Discord's refusal, so a caller can tell a room it may not read.
    pub(crate) async fn history_readable(&self, channel: Snowflake) -> Result<(), RestError> {
        let room = self.channel(channel).await?;
        let parent = match channel_kind(&room) {
            Some(ChannelType::Private | ChannelType::Group) => None,
            Some(kind) if kind.is_thread() => Some(
                room.get("parent_id")
                    .and_then(Value::as_str)
                    .and_then(Snowflake::parse)
                    .ok_or_else(|| RestError::refused("thread history has no parent"))?,
            ),
            Some(_) => Some(channel),
            None => return Err(RestError::refused("unrecognized history channel")),
        };
        if let Some(parent) = parent {
            self.readable(parent).await?;
        }
        Ok(())
    }

    /// Whether the bot may view the channel and read its history: one listing of its public
    /// archived threads, which needs both, for text and forum channels alike. Two is Discord's
    /// minimum page size. `Err` names the missing permission ([`RestError::missing_permission`]).
    pub(crate) async fn readable(&self, channel: Snowflake) -> Result<(), RestError> {
        self.get(route!(
            GET,
            "/channels/{channel}/threads/archived/public?limit=2",
            Some(channel),
        ))
        .await
        .map(drop)
    }

    pub(crate) async fn message(
        &self,
        channel: Snowflake,
        id: Snowflake,
    ) -> Result<Value, RestError> {
        self.get(route!(
            GET,
            "/channels/{channel}/messages/{id}",
            Some(channel)
        ))
        .await
    }

    /// The thread started from `message` in the text or announcement channel `channel` that may take
    /// the answer to it (DISC-OUT req. 25); `None` when there is none.
    pub(crate) async fn started_thread(
        &self,
        channel: Snowflake,
        message: Snowflake,
    ) -> Result<Option<Snowflake>, String> {
        // Only messages of text and announcement channels start threads.
        if !matches!(
            self.channel_type(channel).await?.0,
            ChannelType::GuildText | ChannelType::GuildAnnouncement
        ) {
            return Ok(None);
        }
        let source = self
            .message(channel, message)
            .await
            .map_err(|e| e.to_string())?;
        Ok(thread_of(&source, channel))
    }

    /// Active threads of a guild (DISC-IN req. 8).
    pub(crate) async fn active_threads(&self, guild: Snowflake) -> Result<Value, RestError> {
        self.get(route!(GET, "/guilds/{guild}/threads/active", Some(guild)))
            .await
    }

    /// The bot's reaction with `emoji` ([`SEEN`], [`DONE`]) on a message (DISC-OUT
    /// req. 30); adding it again changes nothing.
    pub(crate) async fn react(
        &self,
        channel: Snowflake,
        message: Snowflake,
        emoji: &str,
    ) -> Result<(), RestError> {
        self.call(
            route!(
                PUT,
                "/channels/{channel}/messages/{message}/reactions/{emoji}/@me",
                Some(channel),
            ),
            None,
            Kind::Idempotent,
        )
        .await
        .map(drop)
    }

    /// Removes the bot's reaction with `emoji` from a message (DISC-OUT req. 30); a 404 (the
    /// reaction or the message is gone) counts as removed.
    pub(crate) async fn unreact(
        &self,
        channel: Snowflake,
        message: Snowflake,
        emoji: &str,
    ) -> Result<(), RestError> {
        match self
            .call(
                route!(
                    DELETE,
                    "/channels/{channel}/messages/{message}/reactions/{emoji}/@me",
                    Some(channel),
                ),
                None,
                Kind::Idempotent,
            )
            .await
        {
            Err(e) if e.status == Some(404) => Ok(()),
            other => other.map(drop),
        }
    }

    /// The typing indicator (about 10 s on Discord's side).
    pub(crate) async fn typing(&self, channel: Snowflake) -> Result<(), RestError> {
        self.call(
            route!(POST, "/channels/{channel}/typing", Some(channel)),
            None,
            Kind::Once,
        )
        .await
        .map(drop)
    }

    /// Creates a message from a full body; the caller sets the nonce. Confirmed only by a body
    /// naming a message in the channel (DISC-OUT req. 5).
    pub(crate) async fn create(
        &self,
        channel: Snowflake,
        body: Value,
    ) -> Result<Created, RestError> {
        self.create_with(channel, body, &[]).await
    }

    /// One literal private reply, with no previews or uncertain retries.
    pub(crate) async fn send_private(
        &self,
        dm: Snowflake,
        text: &str,
        seed: &str,
    ) -> Result<(), RestError> {
        let body = json!({
            "content": text,
            "nonce": nonce(seed, 0),
            "flags": MessageFlags::SUPPRESS_EMBEDS.bits(),
        });
        self.create_as(dm, body, &[], Kind::Single).await.map(drop)
    }

    /// [`Rest::create`] with files attached (`multipart/form-data`); an embed shows one with
    /// `attachment://<name>`.
    pub(crate) async fn create_with(
        &self,
        channel: Snowflake,
        body: Value,
        files: &[Upload<'_>],
    ) -> Result<Created, RestError> {
        self.create_as(channel, body, files, Kind::Idempotent).await
    }

    async fn create_as(
        &self,
        channel: Snowflake,
        mut body: Value,
        files: &[Upload<'_>],
        kind: Kind,
    ) -> Result<Created, RestError> {
        put(
            &mut body,
            "allowed_mentions",
            json!({ "parse": [], "replied_user": false }),
        );
        put(&mut body, "enforce_nonce", json!(true));
        let body = Body::message(body, files);
        let v = self
            .call(
                route!(POST, "/channels/{channel}/messages", Some(channel)),
                Some(body),
                kind,
            )
            .await?;
        Created::confirm(channel, v)
    }

    /// Replaces a bot message's content and components (DISC-OUT req. 19); never split.
    pub(crate) async fn edit(
        &self,
        channel: Snowflake,
        message: Snowflake,
        body: Value,
    ) -> Result<(), RestError> {
        self.edit_with(channel, message, body, &[]).await
    }

    /// Edits the same message when its replacement content needs an attachment.
    pub(crate) async fn edit_with(
        &self,
        channel: Snowflake,
        message: Snowflake,
        mut body: Value,
        files: &[Upload<'_>],
    ) -> Result<(), RestError> {
        if body
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|c| c.encode_utf16().count() > DISCORD_LIMIT)
        {
            return Err(RestError::refused(
                "an edit over 2000 UTF-16 units is refused",
            ));
        }
        put(
            &mut body,
            "allowed_mentions",
            json!(AllowedMentions::default()),
        );
        let v = self
            .call(
                route!(
                    PATCH,
                    "/channels/{channel}/messages/{message}",
                    Some(channel)
                ),
                Some(Body::message(body, files)),
                Kind::Idempotent,
            )
            .await?;
        let same = v
            .get("id")
            .and_then(Value::as_str)
            .and_then(Snowflake::parse)
            == Some(message);
        if same {
            Ok(())
        } else {
            Err(RestError::uncertain(
                "Discord's acknowledgement named another message",
            ))
        }
    }

    /// Deletes a message; a message already gone answers Unknown Message
    /// ([`RestError::unknown_message`]).
    pub(crate) async fn delete(
        &self,
        channel: Snowflake,
        message: Snowflake,
    ) -> Result<(), RestError> {
        self.call(
            route!(
                DELETE,
                "/channels/{channel}/messages/{message}",
                Some(channel)
            ),
            None,
            Kind::Idempotent,
        )
        .await
        .map(drop)
    }

    /// Opens an archived thread again, so its messages can be edited or deleted.
    pub(crate) async fn unarchive(&self, thread: Snowflake) -> Result<(), RestError> {
        self.update_thread(thread, json!({ "archived": false }))
            .await
    }

    async fn update_thread(&self, thread: Snowflake, body: Value) -> Result<(), RestError> {
        self.call(
            route!(PATCH, "/channels/{thread}", Some(thread)),
            Some(Body::Json(body)),
            Kind::Idempotent,
        )
        .await
        .map(drop)
    }

    /// Pins a message; refused without the permission to pin.
    pub(crate) async fn pin(
        &self,
        channel: Snowflake,
        message: Snowflake,
    ) -> Result<(), RestError> {
        self.call(
            route!(
                PUT,
                "/channels/{channel}/messages/pins/{message}",
                Some(channel)
            ),
            None,
            Kind::Idempotent,
        )
        .await
        .map(drop)
    }

    /// Discord rejects late or repeated callbacks, but may take longer to return the verdict
    /// on one it already accepted. Give that response the normal REST timeout (req. 69, 82).
    async fn callback(&self, press: &types::Press, body: Value) -> Result<(), RestError> {
        self.send_callback(
            press.id,
            &press.token,
            Body::Callback(body, press.deadline),
            Instant::now() + Policy::RELAY.attempt,
        )
        .await
    }

    /// Native commands share their entire callback budget with preparation.
    async fn callback_until(
        &self,
        id: Snowflake,
        token: &str,
        body: Value,
        deadline: Instant,
    ) -> Result<(), RestError> {
        self.send_callback(id, token, Body::Json(body), deadline)
            .await
    }

    async fn send_callback(
        &self,
        id: Snowflake,
        token: &str,
        body: Body,
        deadline: Instant,
    ) -> Result<(), RestError> {
        let call = self.request(
            route!(POST, "/interactions/{id}/{token}/callback", None),
            Some(body),
            Kind::Once,
        );
        match tokio::time::timeout_at(deadline, call).await {
            Ok(outcome) => RestError::response(outcome).map(drop),
            Err(_) => Err(RestError::uncertain("no interaction response in time")),
        }
    }

    /// Sends a follow-up message to an acknowledged interaction with its token (valid 15 minutes);
    /// `flags` 64 in `body` keeps it private to the user who pressed.
    pub(crate) async fn follow_up(
        &self,
        application: Snowflake,
        token: &str,
        body: Value,
    ) -> Result<(), RestError> {
        let call = self.request(
            route!(POST, "/webhooks/{application}/{token}", Some(application)),
            Some(Body::Json(body)),
            Kind::Once,
        );
        match tokio::time::timeout(Duration::from_secs(5), call).await {
            Ok(outcome) => RestError::response(outcome).map(drop),
            Err(_) => Err(RestError::uncertain("no answer within 5 s")),
        }
    }

    /// Updates the message acknowledged by this interaction, including an ephemeral picker.
    /// The interaction token lasts 15 minutes, so this uses the normal idempotent REST budget.
    pub(crate) async fn edit_original(
        &self,
        application: Snowflake,
        token: &str,
        body: Value,
    ) -> Result<(), RestError> {
        let route = route!(
            PATCH,
            "/webhooks/{application}/{token}/messages/@original",
            Some(application),
        );
        RestError::response(
            self.request(route, Some(Body::Json(body)), Kind::Idempotent)
                .await,
        )
        .map(drop)
    }

    /// Sets the bot's avatar and banner (`fields`: `avatar` and/or `banner` as image data URIs);
    /// returns the bot account as Discord answers it, with the new image hashes.
    pub(crate) async fn set_profile(&self, fields: Value) -> Result<Value, RestError> {
        self.call(
            route!(PATCH, "/users/@me"),
            Some(Body::Json(fields)),
            Kind::Idempotent,
        )
        .await
    }

    /// One part of an answer: a linked reply for the first part (fail if the source is gone), with
    /// an enforced deterministic nonce (DISC-OUT req. 15-16, 24-26), carrying `files`.
    pub(crate) async fn reply_part(
        &self,
        channel: Snowflake,
        reply_to: Option<Snowflake>,
        text: &str,
        nonce: &str,
        files: &[Upload<'_>],
    ) -> crate::relay::PartOutcome {
        use crate::relay::PartOutcome;
        let mut body = json!({ "content": text, "nonce": nonce });
        link_reply(&mut body, channel, reply_to, true);
        match self.create_with(channel, body, files).await {
            Ok(created)
                if super::guidance::exact(text)
                    && created.body.get("content").and_then(Value::as_str) != Some(text) =>
            {
                PartOutcome::Uncertain("Discord did not confirm the exact guidance text".into())
            }
            Ok(created) => PartOutcome::Posted {
                id: created.id.to_string(),
                linked: reply_to.is_some_and(|source| created.linked(channel, source)),
            },
            Err(e) if e.unknown_message() => PartOutcome::SourceGone,
            Err(e) => {
                let source_gone = match reply_to {
                    Some(source) if matches!(e.status, Some(400 | 404)) => matches!(
                        self.message(channel, source).await,
                        Err(check) if check.unknown_message()
                    ),
                    _ => false,
                };
                if source_gone {
                    PartOutcome::SourceGone
                } else if e.closed() {
                    PartOutcome::Closed(e.why)
                } else if e.uncertain {
                    PartOutcome::Uncertain(e.why)
                } else {
                    PartOutcome::Rejected(e.why)
                }
            }
        }
    }
}

fn link_reply(body: &mut Value, channel: Snowflake, source: Option<Snowflake>, required: bool) {
    if let Some(source) = source {
        put(
            body,
            "message_reference",
            json!(MessageReference {
                channel_id: Some(channel.0.cast()),
                message_id: Some(source.0.cast()),
                kind: MessageReferenceType::Default,
                guild_id: None,
                fail_if_not_exists: Some(required),
            }),
        );
    }
}

/// No content yet: defer and reserve this interaction's own private original.
fn private_response(content: Option<String>) -> Value {
    let flags = MessageFlags::EPHEMERAL;
    match content {
        Some(text) => json!({
            "type": InteractionResponseType::ChannelMessageWithSource,
            "data": {"flags": flags, "content": text},
        }),
        None => json!({
            "type": InteractionResponseType::DeferredChannelMessageWithSource,
            "data": {"flags": flags},
        }),
    }
}

/// A JSON array answer as its items; anything else is an error named by `what`.
fn list(v: Value, what: &str) -> Result<Vec<Value>, RestError> {
    match v {
        Value::Array(items) => Ok(items),
        _ => Err(RestError::refused(what)),
    }
}

/// A request body.
enum Body {
    Json(Value),
    /// A component or modal response, with its latest dispatch time.
    Callback(Value, Instant),
    /// A `multipart/form-data` body and its content type with the boundary.
    Form(Vec<u8>, Vec<u8>),
}

impl Body {
    fn message(body: Value, files: &[Upload<'_>]) -> Self {
        if files.is_empty() {
            Self::Json(body)
        } else {
            form(body, files)
        }
    }
}

/// A file uploaded with a message.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Upload<'a> {
    pub(crate) name: &'a str,
    pub(crate) mime: &'a str,
    pub(crate) bytes: &'a [u8],
}

impl<'a> Upload<'a> {
    pub(crate) fn of(file: &'a crate::lanes::attach::File) -> Self {
        Self {
            name: &file.name,
            mime: file.mime,
            bytes: &file.bytes,
        }
    }
}

/// The form Discord takes for a message with files: `payload_json`, then `files[n]`; the payload
/// lists each file under `attachments`.
fn form(mut payload: Value, files: &[Upload<'_>]) -> Body {
    use std::io::Write as _;
    let listed = files
        .iter()
        .enumerate()
        .map(|(id, f)| json!({ "id": id, "filename": f.name }))
        .collect();
    put(&mut payload, "attachments", Value::Array(listed));
    let boundary = crate::host::random_hex(16);
    let kind = format!("multipart/form-data; boundary={boundary}").into_bytes();
    let mut out = Vec::new();
    let _ = write!(
        out,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n{payload}\r\n"
    );
    // Reserve once after the JSON, including each part's headers and the closing delimiter.
    out.reserve_exact(
        files
            .iter()
            .map(|f| f.bytes.len() + f.name.len() + f.mime.len() + 160)
            .sum::<usize>()
            + 40,
    );
    for (i, f) in files.iter().enumerate() {
        let _ = write!(
            out,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"files[{i}]\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
            f.name, f.mime
        );
        out.extend_from_slice(f.bytes);
        out.extend_from_slice(b"\r\n");
    }
    let _ = write!(out, "--{boundary}--\r\n");
    Body::Form(out, kind)
}

/// Sets one key of a JSON object body.
pub(super) fn put(body: &mut Value, key: &str, value: Value) {
    if let Some(map) = body.as_object_mut() {
        map.insert(key.to_string(), value);
    }
}

/// The thread a message names as started from it, when that thread is under `channel` and not
/// locked (a locked thread takes posts only from members who may manage threads).
fn thread_of(message: &Value, channel: Snowflake) -> Option<Snowflake> {
    let thread = message.get("thread")?;
    let field = |key| {
        thread
            .get(key)
            .and_then(Value::as_str)
            .and_then(Snowflake::parse)
    };
    let kind = channel_kind(thread)?;
    let locked = thread
        .pointer("/thread_metadata/locked")
        .and_then(Value::as_bool)
        == Some(true);
    (kind.is_thread() && field("parent_id") == Some(channel) && !locked)
        .then(|| field("id"))
        .flatten()
}

/// Caches a channel's type and thread parent; a full cache starts over (`CHANNEL_TYPES_MAX`).
fn cache_type(cache: &mut HashMap<Snowflake, ChannelInfo>, id: Snowflake, info: ChannelInfo) {
    if cache.len() >= CHANNEL_TYPES_MAX {
        cache.clear();
    }
    cache.insert(id, info);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_create_receipt_proves_the_channel_and_message_but_not_necessarily_a_reply() {
        let channel = Snowflake::parse("7").unwrap();
        let source = Snowflake::parse("8").unwrap();
        for body in [
            json!({"id": "9", "channel_id": "6"}),
            json!({"id": "9"}),
            json!({"id": "0", "channel_id": "7"}),
            json!({"id": "+9", "channel_id": "7"}),
            json!({"id": 9, "channel_id": "7"}),
            json!({"id": "9", "channel_id": "07"}),
            json!({"channel_id": "7"}),
        ] {
            assert!(Created::confirm(channel, body).unwrap_err().uncertain);
        }

        for (reference, linked) in [
            (json!({"message_id":"8"}), true),
            (json!({"message_id":"8", "channel_id":"7"}), true),
            (json!({"message_id":"8", "channel_id":"6"}), false),
            (json!({"message_id":"8", "channel_id":"invalid"}), false),
            (json!({"message_id":"6", "channel_id":"7"}), false),
        ] {
            let body =
                json!({"id":"9", "channel_id":"7", "type":19, "message_reference":reference});
            let receipt = Created::confirm(channel, body).unwrap();
            assert_eq!(receipt.linked(channel, source), linked);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_uncertain_send_cannot_outlive_its_original_nonce() {
        let now = crate::sys::now_ms();
        for at in [
            None,
            Some(now - NONCE_RETRY_MS),
            Some(now + NONCE_RETRY_MS),
            Some(i64::MIN),
        ] {
            assert_eq!(replay(at, std::future::ready(1)).await, None);
        }
        assert_eq!(replay(Some(now), std::future::ready(1)).await, Some(1));
        let delayed = tokio::time::sleep(Duration::from_secs(10));
        assert_eq!(replay(Some(now - 55_000), delayed).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_confirmation_does_not_extend_the_callback_send_window() {
        let rest = Rest::new(Base::parse("http://127.0.0.1:1").unwrap(), "t", None).unwrap();
        let now = Instant::now();
        let raw = json!({"id": "1", "token": "press", "application_id": "2", "channel_id": "3",
            "type": 3, "data": {"component_type": 2, "custom_id": "choice"}, "message": {"id": "4"}});
        let press = types::Press::parse(&raw, now.into_std()).unwrap();
        rest.limits.lock().unwrap().global = Some(now + Duration::from_secs(4));
        let blocked = rest.callback(&press, json!({"type": 6})).await.unwrap_err();
        assert_eq!(blocked.status, Some(429));
        assert!(!blocked.uncertain);
        rest.limits.lock().unwrap().global = None;
        tokio::time::advance(Duration::from_secs(3)).await;
        let late = rest.callback(&press, json!({"type": 6})).await.unwrap_err();
        assert_eq!(late.why, "interaction window elapsed");
        assert!(!late.uncertain);
    }

    #[test]
    fn late_shorter_rate_limits_do_not_release_a_channel_early() {
        let rest = Rest::new(Base::parse("http://127.0.0.1:1").unwrap(), "t", None).unwrap();
        let channel = Snowflake::parse("11").unwrap();
        let room = route!(POST, "/channels/{channel}/messages", Some(channel)).bucket;
        let limit = |seconds| Response {
            status: 429,
            headers: hyper::HeaderMap::new(),
            body: format!(r#"{{"retry_after":{seconds}}}"#).into(),
        };
        rest.observe(room, &limit(30));
        let until = rest.limits.lock().unwrap().routes[&room];
        rest.observe(room, &limit(1));
        let limits = rest.limits.lock().unwrap();
        assert_eq!(limits.routes[&room], until);
        assert!(limits.global.is_none());
    }
    /// A route's bucket follows every answer; only a 429, global by its header or its body, sets
    /// the global limit.
    #[test]
    fn only_a_global_429_sets_the_global_limit() {
        use hyper::body::Bytes;
        use hyper::header::HeaderMap;
        let rest = Rest::new(Base::parse("http://127.0.0.1:1").unwrap(), "t", None).unwrap();
        let answer = |status: u16, headers: &[(&'static str, &'static str)], body: &str| {
            let mut map = HeaderMap::new();
            for (name, value) in headers {
                map.insert(*name, HeaderValue::from_static(value));
            }
            Response {
                status,
                headers: map,
                body: Bytes::from(body.to_string()),
            }
        };
        let global = || rest.limits.lock().unwrap().global.is_some();
        let spent = [
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-reset-after", "5"),
        ];
        let history = |channel: u64, before: Option<u64>| {
            let id = |n: u64| Snowflake::parse(&n.to_string()).unwrap();
            super::history(id(channel), before.map(id), 100).bucket
        };
        rest.observe(
            history(11, None),
            &answer(200, &spent, r#"{"global":true}"#),
        );
        {
            let limits = rest.limits.lock().unwrap();
            assert!(limits.routes.contains_key(&history(11, Some(8))));
            assert!(!limits.routes.contains_key(&history(22, None)));
        }
        assert!(!global());
        rest.observe(
            history(11, None),
            &answer(429, &[("retry-after", "1")], r#"{"global":false}"#),
        );
        assert!(!global());
        rest.observe(
            history(11, None),
            &answer(429, &[("retry-after", "1")], r#"{"global":true}"#),
        );
        assert!(global());
        rest.limits.lock().unwrap().global = None;
        rest.observe(
            history(11, None),
            &answer(429, &[("x-ratelimit-global", "true")], "not json"),
        );
        assert!(global());
        // A delay too long for a `Duration`, or for an instant, limits the route and the hub
        // instead of panicking.
        for after in ["1e20", "1e19"] {
            let huge = [
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset-after", after),
                ("retry-after", after),
                ("x-ratelimit-global", "true"),
            ];
            rest.observe(history(22, None), &answer(429, &huge, ""));
            let limits = rest.limits.lock().unwrap();
            let far = Instant::now() + Duration::from_hours(24);
            assert!(limits.routes[&history(22, None)] > far && limits.global.unwrap() > far);
        }
    }

    #[test]
    fn channel_type_cache_is_bounded() {
        let mut cache = HashMap::new();
        for n in 1..=10_000u64 {
            cache_type(
                &mut cache,
                Snowflake::parse(&n.to_string()).unwrap(),
                (ChannelType::GuildText, None),
            );
        }
        assert!(cache.len() <= CHANNEL_TYPES_MAX, "{}", cache.len());
        assert!(!cache.is_empty());
    }

    #[test]
    fn ids_names_and_nonces() {
        assert!(Snowflake::parse("123").is_some());
        assert!(Snowflake::parse("0123").is_none());
        assert!(Snowflake::parse("0").is_none());
        assert_eq!(
            ChannelRef::parse("#general"),
            Some(ChannelRef::Name("general".into()))
        );
        assert!(matches!(ChannelRef::parse("42"), Some(ChannelRef::Id(_))));
        assert_eq!(ChannelRef::parse("#"), None);
        let a = nonce("event:1:dest", 0);
        assert_eq!(a.len(), 25);
        assert_eq!(a, nonce("event:1:dest", 0), "deterministic");
        assert_ne!(a, nonce("event:1:dest", 1));
    }

    #[test]
    fn a_discord_error_keeps_its_code_without_echoing_the_response() {
        for body in [
            r#"{"message":"private webhook token","code":10008}"#,
            r#"{"code":"10008"}"#,
            r#"{"code":10008}"#,
        ] {
            let error = RestError::response(Outcome::Rejected(Response {
                status: 404,
                headers: hyper::HeaderMap::new(),
                body: body.into(),
            }))
            .unwrap_err();
            assert!(error.unknown_message());
            assert!(!error.uncertain);
            assert!(!error.why.contains("private"));
        }
    }

    #[test]
    fn unknown_message_needs_404_and_10008() {
        let e = |status, code| RestError {
            status: Some(status),
            code,
            why: String::new(),
            uncertain: false,
        };
        assert!(e(404, Some(10_008)).unknown_message());
        assert!(!e(400, Some(10_008)).unknown_message());
        assert!(!e(404, Some(10_003)).unknown_message());
        assert_eq!(Snowflake::at_ms(1_420_070_400_000), 0);
        assert_eq!(Snowflake::at_ms(1_420_070_400_001), 1 << 22);
    }

    #[test]
    fn a_thread_started_from_a_message_is_under_its_channel_and_open() {
        let channel = Snowflake::parse("10").unwrap();
        let message = |thread: Value| json!({ "id": "20", "channel_id": "10", "thread": thread });
        let open = json!({ "id": "20", "type": 11, "parent_id": "10",
            "thread_metadata": { "archived": true, "locked": false } });
        assert_eq!(
            thread_of(&message(open.clone()), channel),
            Snowflake::parse("20")
        );
        assert_eq!(
            thread_of(&json!({ "id": "20" }), channel),
            None,
            "no thread"
        );
        let mut other = open.clone();
        other["parent_id"] = json!("11");
        assert_eq!(thread_of(&message(other), channel), None, "another parent");
        let mut locked = open.clone();
        locked["thread_metadata"]["locked"] = json!(true);
        assert_eq!(thread_of(&message(locked), channel), None, "locked");
        let mut not_thread = open;
        not_thread["type"] = json!(0);
        assert_eq!(
            thread_of(&message(not_thread), channel),
            None,
            "not a thread"
        );
    }

    #[tokio::test]
    async fn checks_refuse_before_any_request() {
        let base = Base::parse("http://127.0.0.1:1").unwrap();
        let rest = Rest::new(base, "token", None).unwrap();
        let checks = Checks {
            placeholders: vec!["TODO".into()],
            banned: vec!['\u{2014}'],
        };
        let dest = ChannelRef::parse("42").unwrap();
        let posted = rest.post(&dest, "x \u{2014} y", "s", &checks).await;
        assert!(matches!(&posted.outcome, Sent::Rejected(w) if w.contains("U+2014")));
        let posted = rest.post(&dest, "hi {todo}", "s", &checks).await;
        assert!(matches!(&posted.outcome, Sent::Rejected(w) if w.contains("TODO")));
        let posted = rest
            .post(&ChannelRef::Name("x".into()), "ok", "s", &checks)
            .await;
        assert!(matches!(&posted.outcome, Sent::Rejected(w) if w.contains("guild")));
        assert!(format!("{rest:?}").find("token").is_none());
    }
}
