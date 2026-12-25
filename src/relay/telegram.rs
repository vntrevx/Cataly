//! Telegram (TELE-01 to TELE-10, TELE-15): a bot that takes the owner's messages from his DM or one
//! group and forum topic by long polling, marks them seen, and posts answers as replies in place.
//!
//! - Start (TELE req. 16-17): the token must name a bot with a positive ID and no webhook may be set
//!   (it is never changed); the poll state must be writable and is bound to (bot, owner).
//! - Poll (TELE req. 18-23): at most 100 new or edited messages, a 25 s wait, the next poll at once.
//!   The saved offset is sent only while the last non-empty batch is under 24 hours old by the local
//!   clock; a replay guard of the handed-off message identities in the latest batch (at most 100)
//!   skips repeats. Offset, batch time and guard are saved in one store commit after each update; a
//!   failed save stops polling until it succeeds (MSG req. 5). A full queue or failed arrival stops
//!   the batch without advancing past that update, then retries after 60 s. 409: unhealthy, every 30 s.
//!   401: stopped until the owner acts. 429: the requested delay is waited out however long.
//! - Gate and normalise (TELE req. 24-28): the owner, not a bot, in his DM or the group and topic;
//!   live-location edits are dropped. An edit is handed off as its own request; the room is the chat,
//!   or `<chat>:<topic>` in a forum (General is topic 1); the queue order is the update ID.
//! - Send (TELE req. 30-33): markdown split as Discord's is, at 4096 UTF-16 units, each part sent as
//!   Telegram HTML; a part whose markup Telegram refuses goes once more as plain text. Only to the
//!   owner's DM, the configured group and topic or a listed chat. An uncertain part is never sent
//!   again.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hyper::Method;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use telers_methods::base::Response;
use telers_methods::types::{MessageId, ReactionType, ReactionTypeEmoji};
use telers_methods::{
    GetChat, GetMe, GetMyName, GetUpdates, GetWebhookInfo, SetMessageReaction, SetMyName,
    TelegramMethod,
};
use telers_types::enums::{ChatType, ParseMode, UpdateType};
use tokio::sync::watch;

use super::http::{self, ApiError, Base, Kind, Policy, Request};
use super::intake::{self, Env, Round, Shared, Stop};
use super::text::{self, Checks};
use super::{Facts, Inbound, PartOutcome, Relay};
use crate::config::Config;
use crate::config::relays::TelegramSettings;
use crate::host::Runtime;
use crate::log;
use crate::store::relay::{Arrived, QueueRow, RelayWrite};
use crate::sys::backoff::Backoff;
use crate::sys::now_ms;

/// The relay's store key.
pub(crate) const NAME: &str = "telegram";
/// The real Bot API; tests use a loopback base instead.
pub(crate) const API: &str = "https://api.telegram.org";
/// Telegram's text limit in UTF-16 units (TELE req. 30).
pub(crate) const LIMIT: usize = 4096;
const POLL_SECONDS: u32 = 25;
const POLL_WAIT: Duration = Duration::from_secs(POLL_SECONDS as u64);
const CONFLICT_RETRY: Duration = Duration::from_secs(30);
const SAVE_RETRY: Duration = Duration::from_secs(60);
const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
const OFFSET_VALID_MS: i64 = 24 * 3600 * 1000;
const BATCH_MAX: u8 = 100;
/// Largest safe JSON integer.
const SAFE_MAX: i64 = (1 << 53) - 1;
const PROFILE_TIMEOUT: Duration = Duration::from_secs(5);
const PRODUCT: &str = "Cataly";

/// A Bot API client for one token.
pub(crate) struct Api {
    base: Base,
    token: String,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

/// A bot token: the bot ID, a colon, then letters, digits, `_` or `-`.
fn valid_token(token: &str) -> bool {
    token.split_once(':').is_some_and(|(id, secret)| {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
            && secret.len() >= 20
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

// Use the SDK envelope with serde_json's normal limits and end-of-input check. Telers'
// build_response disables the depth limit and traces the entire (private) body on errors.
fn result<'a, T: Deserialize<'a>>(resp: &'a http::Response, kind: Kind) -> Result<T, ApiError> {
    let unreadable = || ApiError::unreadable("unreadable answer", Some(resp.status), kind);
    let answer: Response<T> = serde_json::from_slice(&resp.body).map_err(|_| unreadable())?;
    if answer.ok {
        return answer.result.ok_or_else(unreadable);
    }
    // Some gateways return a Bot API error inside HTTP 200. A read can honor that
    // deadline/conflict, but an ambiguous write must never trigger a second send.
    if kind == Kind::Read
        && let Some(code) = answer.error_code.and_then(|c| u16::try_from(c).ok())
    {
        return Err(ApiError {
            status: Some(code),
            retry_after: answer
                .parameters
                .and_then(|p| u64::try_from(p.retry_after?).ok())
                .map(Duration::from_secs),
            ..ApiError::refused("Telegram refused the request")
        });
    }
    Err(unreadable())
}

impl Api {
    pub(crate) fn new(base: Base, token: impl Into<String>) -> Result<Self, String> {
        let token = token.into();
        if !valid_token(&token) {
            return Err("the Telegram token file does not hold a bot token".into());
        }
        Ok(Self { base, token })
    }

    /// The client for the current config's token file.
    pub(crate) fn from_config(
        config: &Config,
        config_file: &std::path::Path,
    ) -> Result<Self, String> {
        let path = intake::secret_path(
            config.telegram.token_file.as_ref(),
            config_file,
            "telegram-token",
        );
        let token = intake::read_secret(&path)?;
        let base = match &config.telegram.api_base {
            Some(b) => b.clone(),
            None => Base::parse(API)?,
        };
        Self::new(base, token)
    }

    async fn request(
        &self,
        method: &str,
        body: serde_json::Result<Vec<u8>>,
        kind: Kind,
        policy: Policy,
    ) -> Result<http::Response, ApiError> {
        let body = body.map_err(|e| ApiError::refused(format!("cannot encode {method}: {e}")))?;
        let path = format!("/bot{}/{method}", self.token);
        let req = Request {
            method: Method::POST,
            path: &path,
            headers: Vec::new(),
            json: Some(body.into()),
            kind,
        };
        http::chat(&self.base, &req, policy).await
    }

    fn call<M: TelegramMethod>(
        &self,
        method: M,
        kind: Kind,
    ) -> impl Future<Output = Result<M::Return, ApiError>> {
        self.project(method, kind)
    }

    // Release the SDK payload before waiting for the network.
    fn project<T: DeserializeOwned>(
        &self,
        method: impl TelegramMethod,
        kind: Kind,
    ) -> impl Future<Output = Result<T, ApiError>> {
        let request = method.build_request();
        let body = serde_json::to_vec(&request.data);
        let response = self.request(request.method_name, body, kind, Policy::CHAT);
        async move { result(&response.await?, kind) }
    }

    /// One literal, protected DM. Never route through the room or formatting fallback.
    pub(crate) async fn send_private(&self, owner: i64, text: &str) -> Result<(), ApiError> {
        #[derive(Serialize)]
        struct Preview {
            is_disabled: bool,
        }
        #[derive(Serialize)]
        struct Private<'a> {
            chat_id: i64,
            text: &'a str,
            protect_content: bool,
            link_preview_options: Preview,
        }
        #[derive(Deserialize)]
        struct Receipt<'a> {
            message_id: i64,
            #[serde(borrow)]
            chat: Chat<'a>,
        }
        if !(1..=SAFE_MAX).contains(&owner) {
            return Err(ApiError::refused("invalid Telegram owner ID"));
        }
        let body = serde_json::to_vec(&Private {
            chat_id: owner,
            text,
            protect_content: true,
            link_preview_options: Preview { is_disabled: true },
        });
        let response = self
            .request("sendMessage", body, Kind::Single, Policy::CHAT)
            .await
            .map_err(|e| ApiError {
                // Telegram's description can echo the submitted text.
                why: "Telegram private send failed".into(),
                ..e
            })?;
        let Receipt { message_id, chat } = result(&response, Kind::Single)?;
        if message_id <= 0 || chat.id != owner || chat.r#type != "private" {
            return Err(ApiError::unreadable(
                "Telegram did not confirm the owner's private message",
                Some(response.status),
                Kind::Single,
            ));
        }
        Ok(())
    }

    /// Sends one part as Telegram HTML (TELE req. 30), as plain text when nothing would show
    /// formatted or Telegram refuses the markup, which creates nothing (TELE req. 33); the created
    /// message ID, which must be positive.
    async fn send_part(
        &self,
        chat: i64,
        topic: Option<i64>,
        reply_to: Option<i64>,
        text: &str,
    ) -> Result<i64, ApiError> {
        // Borrow the part; Telers' full SendMessage owns the text and brings in
        // recursive rich text and keyboards even for a simple reply.
        #[derive(Serialize)]
        struct Reply {
            message_id: i64,
            allow_sending_without_reply: bool,
        }
        #[derive(Serialize)]
        struct Part<'a> {
            chat_id: i64,
            text: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            message_thread_id: Option<i64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            reply_parameters: Option<Reply>,
            #[serde(skip_serializing_if = "Option::is_none")]
            parse_mode: Option<ParseMode>,
        }
        let html = text::telegram_html(text);
        let send = |formatted: Option<&str>| {
            let part = Part {
                chat_id: chat,
                text: formatted.unwrap_or(text),
                message_thread_id: topic.filter(|t| *t > 1),
                reply_parameters: reply_to.map(|message_id| Reply {
                    message_id,
                    allow_sending_without_reply: false,
                }),
                parse_mode: formatted.map(|_| ParseMode::HTML),
            };
            let body = serde_json::to_vec(&part);
            self.request("sendMessage", body, Kind::Once, Policy::CHAT)
        };
        let response = match send(html.as_deref()).await {
            Err(e)
                if html.is_some()
                    && e.status == Some(400)
                    && e.why.contains("can't parse entities") =>
            {
                log::warn(
                    "Telegram refused the formatting; the part goes as plain text",
                    &[("error", &e)],
                );
                send(None).await?
            }
            outcome => outcome?,
        };
        Self::sent_id(&response)
    }

    fn sent_id(response: &http::Response) -> Result<i64, ApiError> {
        let MessageId { message_id } = result(response, Kind::Once)?;
        (message_id > 0)
            .then_some(message_id)
            .ok_or_else(|| ApiError::unreadable("the answer named no message ID", None, Kind::Once))
    }
}

/// Where sends may go (TELE req. 31).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Scope {
    pub(crate) owner: i64,
    pub(crate) group: Option<i64>,
    pub(crate) topic: Option<i64>,
    pub(crate) chats: Vec<i64>,
}

impl Scope {
    pub(crate) fn of(settings: &TelegramSettings) -> Option<Self> {
        Some(Self {
            owner: settings.owner?,
            group: settings.group,
            topic: settings.topic,
            chats: settings.chats.clone(),
        })
    }

    fn in_group(&self, chat: i64, topic: Option<i64>) -> bool {
        self.group == Some(chat) && self.topic.is_none_or(|t| t == topic.unwrap_or(1))
    }

    /// Refuses a destination outside the owner's DM, the configured group and topic and the listed
    /// chats, before any request.
    pub(crate) fn check(&self, chat: i64, topic: Option<i64>) -> Result<(), String> {
        if topic.is_some_and(|t| t < 1) {
            return Err("a topic must be a positive number".into());
        }
        if (chat == self.owner && topic.is_none())
            || self.in_group(chat, topic)
            || self.chats.contains(&chat)
        {
            Ok(())
        } else {
            Err(format!(
                "chat {chat} is not the owner's DM, the configured group and topic, or a listed chat"
            ))
        }
    }
}

/// A sent text, part by part (MSG-05).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Sent {
    Confirmed(Vec<i64>),
    /// Nothing more was created; the IDs already confirmed.
    Rejected(Vec<i64>, String),
    Uncertain(Vec<i64>, String),
}

/// The parts of a text: tables rendered, then split at the limit with code blocks closed and
/// reopened and inline code never cut (DISC-OUT req. 38-45); `None` when it is blank.
fn split(text: &str) -> Option<Vec<String>> {
    text::split(&text::render_tables(text.trim()), LIMIT)
}

/// Sends a text to a chat in scope, part by part (TELE req. 30-33).
pub(crate) async fn send(
    api: &Api,
    scope: &Scope,
    chat: i64,
    topic: Option<i64>,
    reply_to: Option<i64>,
    text: &str,
) -> Sent {
    if let Err(e) = scope.check(chat, topic) {
        return Sent::Rejected(Vec::new(), e);
    }
    let Some(parts) = split(text) else {
        return Sent::Rejected(Vec::new(), "empty text".into());
    };
    let mut done = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let reply = if i == 0 { reply_to } else { None };
        match api.send_part(chat, topic, reply, part).await {
            Ok(id) => done.push(id),
            Err(e) if e.uncertain => return Sent::Uncertain(done, e.to_string()),
            Err(e) => return Sent::Rejected(done, e.to_string()),
        }
    }
    Sent::Confirmed(done)
}

/// A room: the chat, or `<chat>:<topic>` in a forum.
pub(crate) fn room_of(room: &str) -> Option<(i64, Option<i64>)> {
    match room.split_once(':') {
        Some((chat, topic)) => Some((chat.parse().ok()?, Some(topic.parse().ok()?))),
        None => Some((room.parse().ok()?, None)),
    }
}

/// The Telegram side of the relay trait.
pub(crate) struct TelegramRelay {
    pub(crate) api: Arc<Api>,
    pub(crate) scope: Scope,
    pub(crate) checks: Checks,
    username: Option<String>,
}

/// The message ID of a queue key: `<id>` for a new message, `<id>.<edit date>` for an edit.
fn message_id(key: &str) -> Option<i64> {
    key.split('.').next()?.parse().ok()
}

impl TelegramRelay {
    /// Sets the bot's one reaction on a new message to `emoji`, replacing the one before; edits
    /// get none (MSG req. 6). Setting the same reaction again changes nothing.
    async fn react(&self, room: &str, message: &str, emoji: &str) -> Result<(), String> {
        if message.contains('.') {
            return Ok(());
        }
        let (chat, _) = room_of(room).ok_or("bad room")?;
        let id = message_id(message).ok_or("bad message")?;
        let reaction = SetMessageReaction::new(chat, id)
            .reaction(ReactionType::Emoji(ReactionTypeEmoji::new(emoji)));
        self.api
            .call(reaction, Kind::Idempotent)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

impl Relay for TelegramRelay {
    const NAME: &'static str = NAME;

    fn parts(&self, answer: &str) -> Result<Vec<text::SplitPart>, String> {
        text::answer_parts(answer, &self.checks, LIMIT)
    }

    fn normalise(&self, row: &QueueRow) -> Result<Inbound, String> {
        normalise(row, self.scope.owner)
    }

    fn bot_username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    async fn post(
        &self,
        room: &str,
        reply_to: Option<&str>,
        text: &str,
        _nonce: &str,
    ) -> PartOutcome {
        let Some((chat, topic)) = room_of(room) else {
            return PartOutcome::Rejected("bad room".into());
        };
        if let Err(e) = self.scope.check(chat, topic) {
            return PartOutcome::Rejected(e);
        }
        let reply = reply_to.and_then(message_id);
        match self.api.send_part(chat, topic, reply, text).await {
            Ok(id) => PartOutcome::Posted {
                id: id.to_string(),
                linked: reply.is_some(),
            },
            Err(e) if e.why.contains("message to be replied not found") => PartOutcome::SourceGone,
            Err(e) if e.uncertain => PartOutcome::Uncertain(e.to_string()),
            Err(e) => PartOutcome::Rejected(e.to_string()),
        }
    }

    async fn seen(&self, room: &str, message: &str) -> Result<(), String> {
        self.react(room, message, "\u{270D}").await
    }

    /// ⏳ and ✅ are not among the reactions bots may set, so receipt is ✍ (U+270D) and the done
    /// mark is 👌 (U+1F44C), which replaces it: a bot sets one reaction per message (MSG-04).
    async fn done(&self, room: &str, message: &str) -> Result<(), String> {
        self.react(room, message, "\u{1F44C}").await
    }

    async fn facts(&self, room: &str) -> Result<Facts, String> {
        let (chat, topic) = room_of(room).ok_or("bad room")?;
        if let Some(t) = topic {
            return Ok(Facts {
                name: Some(if t == 1 {
                    "General".into()
                } else {
                    format!("topic {t}")
                }),
                topic: None,
                dm: false,
            });
        }
        let info: ChatInfo = self
            .api
            .project(GetChat::new(chat), Kind::Read)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Facts {
            name: info.title,
            topic: info.description.filter(|d| !d.trim().is_empty()),
            dm: matches!(info.r#type.parse(), Ok(ChatType::Private)),
        })
    }
}

#[derive(Deserialize)]
struct ChatInfo {
    r#type: String,
    title: Option<String>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct Chat<'a> {
    id: i64,
    #[serde(borrow)]
    r#type: Cow<'a, str>,
    is_forum: Option<bool>,
}

#[derive(Deserialize)]
struct Author {
    id: i64,
    is_bot: bool,
}

// Telers' untagged Update/Message picks one content variant (losing e.g.
// text alongside a partial photo), recursively decodes replies, and falls
// back to an owned JSON tree. Keep the original update body for admission.
#[derive(Deserialize)]
struct PollItem<'a> {
    update_id: i64,
    #[serde(borrow)]
    message: Option<&'a RawValue>,
    edited_message: Option<&'a RawValue>,
}

// The gate and the durable queue share one projection. Decode only the
// selected words, reply, entities and attachment when draining the queue.
#[derive(Deserialize)]
struct Incoming<'a> {
    message_id: i64,
    #[serde(borrow)]
    chat: Chat<'a>,
    from: Option<Author>,
    date: Option<i64>,
    edit_date: Option<i64>,
    message_thread_id: Option<i64>,
    is_topic_message: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    location: bool,
    text: Option<&'a RawValue>,
    caption: Option<&'a RawValue>,
    #[serde(default, deserialize_with = "present")]
    forward_origin: bool,
    reply_to_message: Option<&'a RawValue>,
    entities: Option<&'a RawValue>,
    caption_entities: Option<&'a RawValue>,
    voice: Option<&'a RawValue>,
    audio: Option<&'a RawValue>,
    video: Option<&'a RawValue>,
    video_note: Option<&'a RawValue>,
    animation: Option<&'a RawValue>,
    document: Option<&'a RawValue>,
    photo: Option<&'a RawValue>,
    sticker: Option<&'a RawValue>,
}

// Even an opaque or null forward marker disqualifies owner controls.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(d).map(|_| true)
}

impl Incoming<'_> {
    fn owner_wrote(&self, owner: i64) -> bool {
        self.from
            .as_ref()
            .is_some_and(|from| !from.is_bot && from.id == owner)
    }

    // Outside a marked topic, a reply's thread ID is not a topic. General is 1.
    fn topic(&self) -> Option<i64> {
        if self.is_topic_message == Some(true) {
            return self.message_thread_id;
        }
        (self.chat.is_forum == Some(true)).then_some(1)
    }

    /// First attachment only (TELE req. 27). Older files can lack the
    /// `file_unique_id` required by `File` and `PhotoSize`. Never download anything.
    fn attachment(&self) -> Option<String> {
        #[derive(Deserialize, Default)]
        struct Attachment<'a> {
            #[serde(borrow, default)]
            file_id: Cow<'a, str>,
            file_size: Option<i64>,
            width: Option<i64>,
            height: Option<i64>,
        }
        let describe = |kind: &str, file: Attachment<'_>| {
            let id: &str = &file.file_id;
            let id = if id.is_empty() { "?" } else { id };
            match file.file_size {
                Some(size) => format!("{kind} {id} ({size} bytes)"),
                None => format!("{kind} {id}"),
            }
        };
        for (kind, raw) in [
            ("voice", self.voice),
            ("audio", self.audio),
            ("video", self.video),
            ("video_note", self.video_note),
            ("animation", self.animation),
            ("document", self.document),
            ("photo", self.photo),
            ("sticker", self.sticker),
        ] {
            let Some(raw) = raw else { continue };
            if kind != "photo" {
                let file = serde_json::from_str(raw.get()).unwrap_or_default();
                return Some(describe(kind, file));
            }
            if let Ok(photos) = serde_json::from_str::<Vec<Attachment<'_>>>(raw.get())
                && let Some(largest) = photos.into_iter().max_by_key(|p| {
                    i128::from(p.width.unwrap_or(0)) * i128::from(p.height.unwrap_or(0))
                })
            {
                return Some(describe(kind, largest));
            }
        }
        None
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Authored {
    Direct,
    Citation(String),
}

// Telegram strips the markup. Only unformatted prose beside inline identifiers
// can be cited, and a message containing code is never a direct command.
fn authored(text: &str, raw: Option<&RawValue>) -> Option<Authored> {
    #[derive(Deserialize)]
    struct Entity<'a> {
        #[serde(borrow)]
        r#type: Cow<'a, str>,
        offset: usize,
        length: usize,
    }
    let Some(raw) = raw else {
        return Some(Authored::Direct);
    };
    let entities: Vec<Entity<'_>> = serde_json::from_str(raw.get()).ok()?;
    // Nested styles may share boundaries. Map UTF-16 offsets once; a boundary
    // inside a surrogate pair must fail the same slice check as an out-of-range one.
    let mut offsets = Vec::new();
    if !entities.is_empty() && !text.is_ascii() {
        for (byte, c) in text.char_indices() {
            offsets.push(byte);
            if c.len_utf16() == 2 {
                offsets.push(usize::MAX);
            }
        }
        offsets.push(text.len());
    }
    let byte = |n: usize| {
        if offsets.is_empty() {
            Some(n)
        } else {
            offsets.get(n).copied()
        }
    };
    let mut prose = String::new();
    let (mut copied, mut furthest) = (0, 0);
    for entity in entities {
        let start = byte(entity.offset)?;
        let end = byte(entity.offset.checked_add(entity.length)?)?;
        let span = text.get(start..end)?;
        if span.is_empty() || start < copied {
            return None;
        }
        match entity.r#type.as_ref() {
            "blockquote" | "expandable_blockquote" | "pre" => return None,
            "code" => {
                // Unlike ordinary styles, code cannot contain or overlap other entities.
                if start < furthest || !super::inline_identifier(span) {
                    return None;
                }
                prose.push_str(text.get(copied..start)?);
                prose.push(' ');
                copied = end;
            }
            _ => {}
        }
        furthest = furthest.max(end);
    }
    if copied == 0 {
        return Some(Authored::Direct);
    }
    prose.push_str(text.get(copied..)?);
    super::citation_prose(&prose).then_some(Authored::Citation(prose))
}

/// The queued owner message as the shared event (TELE req. 26-27; MSG-01).
fn normalise(row: &QueueRow, owner: i64) -> Result<Inbound, String> {
    #[derive(Deserialize)]
    struct Queued<'a> {
        kind: Option<&'a str>,
        #[serde(borrow)]
        message: Incoming<'a>,
    }
    #[derive(Deserialize)]
    struct Reply {
        message_id: i64,
        text: Option<String>,
        caption: Option<String>,
    }
    let Queued { kind, message: m } =
        serde_json::from_str(&row.raw).map_err(|_| "unreadable Telegram message")?;
    let edit = kind == Some("edit") || m.edit_date.is_some();
    let id = m.message_id;
    let mut data = Vec::new();
    // A reply to the topic's own root is no reply (TELE req. 26).
    let reply_to = m
        .reply_to_message
        .and_then(|r| serde_json::from_str::<Reply>(r.get()).ok())
        .filter(|r| Some(r.message_id) != m.topic().filter(|t| *t > 1))
        .map(|r| {
            let quoted = r.text.or(r.caption).unwrap_or_default();
            data.push(format!(
                "replying to message {}: {quoted:.300}",
                r.message_id
            ));
            r.message_id.to_string()
        });
    let attachments: Vec<String> = m.attachment().into_iter().collect();
    let (words, entities) = match m.text {
        Some(text) => (Some(text), m.entities),
        None => (m.caption, m.caption_entities),
    };
    let mut text: String = match words {
        Some(raw) => serde_json::from_str(raw.get()).map_err(|_| "unreadable Telegram text")?,
        None => String::new(),
    };
    if m.forward_origin {
        text.insert_str(0, "a forwarded message: ");
        data.push(std::mem::take(&mut text));
    }
    if edit {
        data.push(format!("this edits the owner's earlier message {id}"));
    }
    let (control_start, citation_only) = if m.forward_origin || edit {
        (None, None)
    } else {
        match authored(&text, entities) {
            Some(Authored::Direct) => (Some(0), None),
            Some(Authored::Citation(prose)) => (None, Some(prose)),
            None => (None, None),
        }
    };
    let plain = reply_to.is_none() && !m.forward_origin && attachments.is_empty();
    let stable = format!("{}|{}|{:?}", row.message, text, attachments);
    Ok(Inbound {
        room: row.room.clone(),
        parent: row.parent.clone(),
        message: row.message.clone(),
        seq: row.seq,
        sent_ms: m.date.and_then(|s| s.checked_mul(1000)),
        reply_to,
        text,
        control_start,
        citation_only,
        data,
        attachments,
        plain,
        authenticated_owner: m.owner_wrote(owner),
        edited: edit,
        stable,
    })
}

/// Room and parent for an in-scope owner message, excluding live-location refreshes.
fn gate(m: &Incoming<'_>, edit: bool, scope: &Scope) -> Option<(String, Option<String>)> {
    let live = edit && m.location && m.text.is_none() && m.caption.is_none();
    if live || !m.owner_wrote(scope.owner) {
        return None;
    }
    let id = m.chat.id;
    let topic = m.topic();
    match m.chat.r#type.parse().ok()? {
        ChatType::Private if id == scope.owner => Some((id.to_string(), None)),
        ChatType::Group | ChatType::Supergroup if scope.in_group(id, topic) => Some(match topic {
            Some(t) => (format!("{id}:{t}"), Some(id.to_string())),
            None => (id.to_string(), None),
        }),
        _ => None,
    }
}

/// The saved poll state (TELE req. 21-23), bound to the bot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PollState {
    bot: i64,
    offset: Option<i64>,
    /// Local time of the last non-empty batch.
    batch_ms: Option<i64>,
    /// (chat, message, edit date) of handed-off messages in the latest batch.
    guard: Vec<(i64, i64, i64)>,
}

impl PollState {
    /// The offset to send: only while the last non-empty batch is under 24 hours old by the local
    /// clock, and never after the clock went backwards (TELE req. 21).
    fn offset(&self, now: i64) -> Option<i64> {
        let at = self.batch_ms?;
        (now >= at && now - at < OFFSET_VALID_MS).then_some(self.offset?)
    }
}

/// The supervised Telegram intake task.
pub(crate) async fn run<T: Runtime>(
    shared: Arc<Shared>,
    env: Arc<Env<T>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    env.run(NAME, shared, shutdown, |c| c.telegram.intake(), start)
        .await
}

async fn start<T: Runtime>(
    shared: Arc<Shared>,
    env: Arc<Env<T>>,
    config: Arc<Config>,
    shutdown: watch::Receiver<bool>,
) -> Stop {
    let Some(scope) = Scope::of(&config.telegram) else {
        return Stop::Fatal("no owner configured".into());
    };
    shared.set(|h| h.owner = Some(scope.owner.to_string()));
    let api = match Api::from_config(&config, &env.config_file) {
        Ok(api) => Arc::new(api),
        Err(e) => return Stop::Fatal(e),
    };
    let (bot, username) = match identity(&api).await {
        Ok(identity) => identity,
        Err(stop) => return stop,
    };
    if let Err(stop) =
        intake::bind(&env.store, NAME, &bot.to_string(), &scope.owner.to_string()).await
    {
        return stop;
    }
    let state = match load_state(&env, bot).await {
        Ok(s) => s,
        Err(stop) => return stop,
    };
    if config.telegram.profile {
        profile(&api).await;
    }
    shared.set(|h| {
        h.bot = Some(bot.to_string());
        h.reason = None;
        h.state = "connecting".into();
    });
    let relay = Arc::new(TelegramRelay {
        api,
        scope,
        checks: config.outgoing.clone(),
        username,
    });
    let round = env.round(Arc::clone(&relay), &shared, &shutdown);
    let poller = Poller {
        relay,
        shared: Arc::clone(&shared),
        round: Arc::clone(&round),
        store: env.store.clone(),
        state,
    };
    round
        .serve(
            |stop| poller.run(stop),
            env.config.clone(),
            config,
            |c| &c.telegram,
            &shared,
            shutdown,
        )
        .await
}

fn identity_failure(what: &str, e: &ApiError) -> Stop {
    match e.status {
        Some(401 | 404) => Stop::Fatal(format!("{what}: the bot token was refused")),
        Some(s) if (400..500).contains(&s) && s != 429 => Stop::Fatal(format!("{what}: {e}")),
        _ => Stop::Retry(format!("{what}: {e}")),
    }
}

/// Identify the actual sender before polling or delivering a private message.
pub(crate) async fn bot_identity(api: &Api) -> Result<(i64, Option<String>), Stop> {
    #[derive(Deserialize)]
    struct Identity {
        id: i64,
        is_bot: bool,
        username: Option<String>,
    }
    let me: Identity = api
        .project(GetMe::new(), Kind::Read)
        .await
        .map_err(|e| identity_failure("reading the bot", &e))?;
    if !me.is_bot || me.id <= 0 {
        return Err(Stop::Fatal("the token does not belong to a bot".into()));
    }
    Ok((me.id, me.username))
}

/// The start-up checks (TELE req. 16): a bot with a positive ID and no webhook.
async fn identity(api: &Api) -> Result<(i64, Option<String>), Stop> {
    #[derive(Deserialize)]
    struct Webhook {
        url: String,
    }
    let me = bot_identity(api).await?;
    let hook: Webhook = api
        .project(GetWebhookInfo::new(), Kind::Read)
        .await
        .map_err(|e| identity_failure("reading the webhook", &e))?;
    if !hook.url.is_empty() {
        return Err(Stop::Fatal(
            "a webhook is set for this bot; another program takes its updates (Cataly never changes it)"
                .into(),
        ));
    }
    Ok(me)
}

/// The saved poll state; an unreadable one is left out once, another bot's refused (TELE req. 17).
async fn load_state<T: Runtime>(env: &Env<T>, bot: i64) -> Result<PollState, Stop> {
    let doc = env
        .store
        .read(|r| r.relay_state(NAME))
        .await
        .map_err(|e| Stop::Retry(e.to_string()))?;
    if let Some(doc) = doc {
        match serde_json::from_str::<PollState>(&doc) {
            Ok(state) if state.bot == bot => return Ok(state),
            Ok(state) => {
                return Err(Stop::Fatal(format!(
                    "the saved position belongs to bot {}; `cataly telegram reset` starts afresh",
                    state.bot
                )));
            }
            Err(e) => log::warn(
                "Telegram position unreadable; starting without it",
                &[("error", &e)],
            ),
        }
    }
    let state = PollState {
        bot,
        ..PollState::default()
    };
    save(&env.store, &state).await.map_err(Stop::Retry)?;
    Ok(state)
}

async fn save(store: &crate::store::Store, state: &PollState) -> Result<(), String> {
    let doc = serde_json::to_string(state).map_err(|e| e.to_string())?;
    store
        .relay(RelayWrite::State {
            relay: NAME.into(),
            doc,
        })
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Runs `save` until it succeeds, calling `failed` and waiting `SAVE_RETRY` after each failure;
/// false when `halt` is raised first.
async fn save_until_halt<F: Future<Output = Result<(), String>>>(
    mut save: impl FnMut() -> F,
    failed: impl Fn(String),
    halt: &watch::Receiver<bool>,
) -> bool {
    let mut halt = halt.clone();
    loop {
        let Err(e) = save().await else {
            return true;
        };
        failed(e);
        if *halt.borrow_and_update() {
            return false;
        }
        tokio::select! {
            () = tokio::time::sleep(SAVE_RETRY) => {}
            _ = halt.changed() => return false,
        }
    }
}

/// Sets an empty bot name to the product name (MSG req. 14); failures are logged once.
async fn profile(api: &Api) {
    let result = tokio::time::timeout(PROFILE_TIMEOUT, async {
        if api
            .call(GetMyName::new(), Kind::Read)
            .await?
            .name
            .is_empty()
        {
            api.call(SetMyName::new().name(PRODUCT), Kind::Once).await?;
        }
        Ok::<(), ApiError>(())
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log::info("Telegram bot name not set", &[("error", &e)]),
        Err(_) => log::info("Telegram bot name not set", &[("error", &"timed out")]),
    }
}

/// Whether an update was consumed, or must be retried before acknowledging it to Telegram.
enum Updated {
    Admitted((i64, i64, i64)),
    Dropped,
    Failed,
}

/// The long-poll loop.
struct Poller<T: Runtime> {
    relay: Arc<TelegramRelay>,
    shared: Arc<Shared>,
    round: Arc<Round<T>>,
    store: crate::store::Store,
    state: PollState,
}

/// Spread independent pollers after a common outage. Only local failures use this;
/// never jitter a server deadline, a conflict or the wait for queue capacity.
fn poll_retry(backoff: &mut Backoff, fraction: f64) -> Duration {
    (backoff.next_delay() + BACKOFF_FIRST.mul_f64(fraction)).min(BACKOFF_MAX)
}

impl<T: Runtime> Poller<T> {
    async fn run(mut self, mut shutdown: watch::Receiver<bool>) -> Stop {
        let mut backoff = Backoff::new(BACKOFF_FIRST, BACKOFF_MAX);
        let mut conflict_logged = false;
        let mut updates = GetUpdates::new()
            .timeout(POLL_SECONDS)
            .limit(BATCH_MAX)
            .allowed_updates([UpdateType::Message, UpdateType::EditedMessage])
            .build_request();
        loop {
            // Raising the offset acknowledges the previous poll, so only mutate
            // the SDK request after that batch's admissions and saves have finished.
            updates.data.offset = self.state.offset(now_ms());
            let api = &self.relay.api;
            let body = serde_json::to_vec(&updates.data);
            let polled = tokio::select! {
                r = api.request(updates.method_name, body, Kind::Read, Policy::poll(POLL_WAIT)) => match r {
                    Ok(resp) => self.batch(&resp, &shutdown).await,
                    Err(error) => Err(error),
                },
                _ = shutdown.changed() => return Stop::Shutdown,
            };
            let wait = match polled {
                Ok(_) if *shutdown.borrow() => return Stop::Shutdown,
                Ok(None) => {
                    backoff.reset();
                    conflict_logged = false;
                    None
                }
                Ok(wait) => wait,
                Err(e) if e.status == Some(401) => {
                    return Stop::Fatal("the bot token was refused (401)".into());
                }
                Err(e) if e.status == Some(409) => {
                    if !conflict_logged {
                        log::warn(
                            "another consumer is polling this Telegram bot",
                            &[("error", &e)],
                        );
                        conflict_logged = true;
                    }
                    self.unhealthy("another consumer is polling this bot (409)");
                    Some(CONFLICT_RETRY)
                }
                Err(e) if e.status == Some(429) => {
                    let wait = e.retry_after.unwrap_or(backoff.delay());
                    self.unhealthy(&format!("rate limited for {} s", wait.as_secs()));
                    Some(wait)
                }
                Err(e) => {
                    self.shared.set(|h| h.last_error = Some(e.to_string()));
                    Some(poll_retry(&mut backoff, crate::sys::random_fraction()))
                }
            };
            if let Some(wait) = wait {
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    _ = shutdown.changed() => return Stop::Shutdown,
                }
            }
        }
    }

    fn unhealthy(&self, why: &str) {
        self.shared.set(|h| {
            h.state = "unhealthy".into();
            h.reason = Some(why.to_string());
        });
    }

    /// Validate the whole response before admission. An unsaved arrival leaves
    /// the suffix unconsumed and returns the wait before asking for it again.
    async fn batch(
        &mut self,
        response: &http::Response,
        halt: &watch::Receiver<bool>,
    ) -> Result<Option<Duration>, ApiError> {
        let read_at = Instant::now();
        let updates: Vec<PollItem<'_>> = result(response, Kind::Read)?;
        if updates.len() > usize::from(BATCH_MAX) {
            return Err(ApiError::refused(
                "the update list is not an array of at most 100",
            ));
        }
        if updates
            .iter()
            .any(|u| !(0..=SAFE_MAX).contains(&u.update_id))
        {
            return Err(ApiError::refused(
                "an update ID is not a safe non-negative integer",
            ));
        }
        self.shared.set(|h| {
            if h.state != "connected" {
                h.state = "connected".into();
                h.connected_ms = Some(now_ms());
            }
            h.caught_up = true;
            h.reason = None;
            h.last_event_ms = Some(now_ms());
        });
        if updates.is_empty() {
            return Ok(None);
        }
        let old_guard = std::mem::take(&mut self.state.guard);
        for (index, update) in updates.iter().enumerate() {
            match self.update(update, read_at, &old_guard).await {
                Updated::Admitted(identity) => self.state.guard.push(identity),
                Updated::Dropped => {}
                Updated::Failed => {
                    if index == 0 {
                        self.state.guard = old_guard;
                    }
                    self.unhealthy("an owner message could not be queued");
                    return Ok(Some(SAVE_RETRY));
                }
            }
            self.state.offset = Some(update.update_id + 1);
            self.state.batch_ms = Some(now_ms());
            // Never poll past an unsaved position (MSG req. 5). A halt ends the batch here; the
            // next start reads again from the saved position.
            let saved = save_until_halt(
                || save(&self.store, &self.state),
                |e| {
                    log::warn("Telegram position not saved", &[("error", &e)]);
                    self.unhealthy("the position could not be saved");
                },
                halt,
            )
            .await;
            if !saved || *halt.borrow() {
                break;
            }
        }
        Ok(None)
    }

    /// One update: distinguish admission (including duplicates), policy drops and retryable failure.
    async fn update(
        &self,
        update: &PollItem<'_>,
        read_at: Instant,
        guard: &[(i64, i64, i64)],
    ) -> Updated {
        let Some(raw) = update.message.or(update.edited_message) else {
            return Updated::Dropped;
        };
        let Ok(m) = serde_json::from_str::<Incoming<'_>>(raw.get()) else {
            return Updated::Dropped;
        };
        let edit = update.message.is_none();
        let mid = m.message_id;
        let edit_date = if edit { m.edit_date.unwrap_or(0) } else { 0 };
        let identity = (m.chat.id, mid, edit_date);
        if guard.contains(&identity) {
            return Updated::Admitted(identity);
        }
        let Some((room, parent)) = gate(&m, edit, &self.relay.scope) else {
            return Updated::Dropped;
        };
        if let Some(date) = m.date.and_then(|s| s.checked_mul(1000)) {
            let lag = now_ms().saturating_sub(date);
            self.shared
                .receive_lag
                .record(Duration::from_millis(u64::try_from(lag).unwrap_or(0)));
        }
        let key = if edit {
            format!("{mid}.{edit_date}")
        } else {
            mid.to_string()
        };
        let kind = if edit { "edit" } else { "new" };
        let raw = format!(r#"{{"kind":"{kind}","message":{}}}"#, raw.get());
        let seq = update.update_id;
        match self
            .round
            .arrive(&room, &key, seq, parent.as_deref(), raw, read_at)
            .await
        {
            Ok(Arrived::Full) => {
                log::warn(
                    "Telegram queue full; message left for later",
                    &[("message", &key)],
                );
                Updated::Failed
            }
            Ok(_) => Updated::Admitted(identity),
            Err(e) => {
                log::warn("Telegram owner message not queued", &[("error", &e)]);
                Updated::Failed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn gate(value: &Value, edit: bool, scope: &Scope) -> Option<(String, Option<String>)> {
        super::gate(
            &serde_json::from_str(&value.to_string()).unwrap(),
            edit,
            scope,
        )
    }

    fn attachment(value: &Value) -> Option<String> {
        let m = msg(&json!({"id": 7, "type": "private"}), 7, value).to_string();
        serde_json::from_str::<Incoming<'_>>(&m)
            .unwrap()
            .attachment()
    }

    #[test]
    fn poll_honors_bot_api_errors_but_unconfirmed_sends_stay_uncertain() {
        let mut response = http::Response {
            status: 200,
            headers: hyper::HeaderMap::new(),
            body: r#"{"ok":false,"error_code":429,"parameters":{"retry_after":90}}"#.into(),
        };
        let poll = result::<IgnoredAny>(&response, Kind::Read).unwrap_err();
        assert_eq!(poll.status, Some(429));
        assert_eq!(poll.retry_after, Some(Duration::from_secs(90)));
        let send = result::<MessageId>(&response, Kind::Once).unwrap_err();
        assert!(send.uncertain);
        assert_ne!(send.status, Some(429));
        response.body = r#"{"ok":true,"result":{}}"#.into();
        assert!(
            result::<MessageId>(&response, Kind::Once)
                .unwrap_err()
                .uncertain
        );
    }

    #[test]
    fn poll_jitter_preserves_retry_floors_and_cap() {
        let mut backoff = Backoff::new(BACKOFF_FIRST, BACKOFF_MAX);
        for seconds in [1, 2, 4, 8, 16, 32, 60, 60] {
            let floor = Duration::from_secs(seconds);
            assert_eq!(
                poll_retry(&mut backoff, 0.5),
                (floor + Duration::from_millis(500)).min(BACKOFF_MAX)
            );
        }
    }

    fn settings() -> TelegramSettings {
        TelegramSettings {
            owner: Some(7),
            group: Some(-100),
            topic: Some(5),
            ..TelegramSettings::default()
        }
    }

    /// A failing position save is retried every minute until a halt, which ends the wait at once.
    #[tokio::test(start_paused = true)]
    async fn a_halt_ends_the_save_retries() {
        let tries = std::sync::atomic::AtomicUsize::new(0);
        let (halt, halted) = watch::channel(false);
        let started = tokio::time::Instant::now();
        let saving = tokio::time::timeout(
            SAVE_RETRY * 2 + Duration::from_secs(2),
            save_until_halt(
                || {
                    tries.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    async { Err::<(), _>("disk full".to_string()) }
                },
                drop,
                &halted,
            ),
        );
        let stop = async {
            tokio::time::sleep(SAVE_RETRY * 2 + Duration::from_secs(1)).await;
            halt.send(true).unwrap();
        };
        let (saved, ()) = tokio::join!(saving, stop);
        assert!(matches!(saved, Ok(false)), "a halt must end the retries");
        assert_eq!(tries.load(std::sync::atomic::Ordering::Relaxed), 3);
        assert_eq!(started.elapsed(), SAVE_RETRY * 2 + Duration::from_secs(1));
        let ok = save_until_halt(|| async { Ok(()) }, drop, &halted).await;
        assert!(ok);
    }

    fn msg(chat: &Value, from: i64, extra: &Value) -> Value {
        let mut m = json!({"message_id": 10, "date": 1, "chat": chat,
            "from": {"id": from, "is_bot": false}, "text": "hi"});
        if let (Some(m), Some(e)) = (m.as_object_mut(), extra.as_object()) {
            m.extend(e.clone());
        }
        m
    }

    #[test]
    fn gate_takes_the_owner_in_scope_only() {
        let mut s = Scope::of(&settings()).unwrap();
        let dm = json!({"id": 7, "type": "private"});
        assert_eq!(
            gate(&msg(&dm, 7, &json!({})), false, &s),
            Some(("7".into(), None))
        );
        assert_eq!(gate(&msg(&dm, 8, &json!({})), false, &s), None);
        let bot = json!({"from": {"id": 7, "is_bot": true}});
        assert_eq!(gate(&msg(&dm, 7, &bot), false, &s), None);
        let forum = json!({"id": -100, "type": "supergroup", "is_forum": true});
        let in_topic = json!({"is_topic_message": true, "message_thread_id": 5});
        assert_eq!(
            gate(&msg(&forum, 7, &in_topic), false, &s),
            Some(("-100:5".into(), Some("-100".into())))
        );
        // General is topic 1, and a reply's thread ID there is a reply root, not a topic.
        let general_reply = json!({"message_thread_id": 5, "reply_to_message": {"message_id": 5}});
        assert_eq!(gate(&msg(&forum, 7, &general_reply), false, &s), None);
        // A listed chat is a send destination, not another intake group.
        s.chats.push(-200);
        assert!(s.check(-200, None).is_ok());
        let other = json!({"id": -200, "type": "supergroup"});
        assert_eq!(gate(&msg(&other, 7, &json!({})), false, &s), None);
        // A live-location refresh is dropped; a text edit is not.
        let live = json!({"location": {"latitude": 1.0, "longitude": 2.0}});
        let mut m = msg(&dm, 7, &live);
        m.as_object_mut().map(|o| o.remove("text"));
        assert_eq!(gate(&m, true, &s), None);
        assert_eq!(
            gate(&msg(&dm, 7, &json!({})), true, &s),
            Some(("7".into(), None))
        );
    }

    #[test]
    fn offset_is_valid_for_24_hours_by_the_local_clock() {
        let s = PollState {
            bot: 1,
            offset: Some(42),
            batch_ms: Some(1_000),
            guard: Vec::new(),
        };
        assert_eq!(s.offset(1_000), Some(42));
        assert_eq!(s.offset(1_000 + OFFSET_VALID_MS - 1), Some(42));
        assert_eq!(s.offset(1_000 + OFFSET_VALID_MS), None, "exactly 24 hours");
        assert_eq!(s.offset(999), None, "the clock went backwards");
        assert_eq!(
            PollState {
                batch_ms: None,
                ..s
            }
            .offset(1_000),
            None
        );
    }

    #[test]
    fn sends_stay_in_scope_and_topics_are_positive() {
        let scope = Scope::of(&settings()).unwrap();
        assert!(scope.check(7, None).is_ok());
        assert!(scope.check(-100, Some(5)).is_ok());
        assert!(scope.check(-100, Some(6)).is_err());
        assert!(scope.check(-100, Some(0)).is_err());
        assert!(scope.check(99, None).is_err());
        assert_eq!(room_of("-100:5"), Some((-100, Some(5))));
        assert_eq!(message_id("12.1700"), Some(12));
        assert!(valid_token("123:abcdefghijklmnopqrstuvwxyz") && !valid_token("abc:def"));
    }

    /// A long answer's parts each stay within the limit once Telegram parses them, the code block
    /// cut between them is closed and reopened, and their tags close where they open.
    #[test]
    fn parts_render_as_balanced_html_within_the_limit() {
        let prose = "**Bold** with `a<b` and [a link](https://example.com) & 한글 😀.\n".repeat(80);
        let code = format!("```rust\n{}```\n", "let x = a < b && c > d;\n".repeat(300));
        let parts = split(&format!("{prose}{code}{prose}")).unwrap();
        assert!(parts.len() > 2, "{}", parts.len());
        let mut blocks = 0;
        for part in &parts {
            let html = text::telegram_html(part).unwrap();
            let (mut open, mut shown, mut rest) = (Vec::new(), 0, html.as_str());
            while let Some(c) = rest.chars().next() {
                let end = match c {
                    '<' => {
                        let end = rest.find('>').unwrap();
                        let tag = &rest[1..end];
                        match tag.strip_prefix('/') {
                            Some(name) => assert_eq!(open.pop(), Some(name), "{html}"),
                            None => open.push(tag.split(' ').next().unwrap()),
                        }
                        end + 1
                    }
                    '&' => {
                        let end = rest.find(';').unwrap() + 1;
                        assert!(["&amp;", "&lt;", "&gt;", "&quot;"].contains(&&rest[..end]));
                        shown += 1;
                        end
                    }
                    c => {
                        shown += c.len_utf16();
                        c.len_utf8()
                    }
                };
                rest = &rest[end..];
            }
            assert!(open.is_empty(), "{html}");
            assert!(shown <= LIMIT, "{shown}");
            blocks += usize::from(html.contains("<pre><code class=\"language-rust\">let x"));
        }
        assert!(blocks >= 2, "the block goes on as code in the next part");
    }

    #[test]
    fn normalise_labels_replies_forwards_and_edits() {
        let mut row = QueueRow {
            room: "7".into(),
            message: "10.99".into(),
            seq: 5,
            parent: None,
            position_at: 0,
            raw: String::new(),
            created_ms: 0,
        };
        let m = msg(
            &json!({"id": 7, "type": "private"}),
            7,
            &json!({"reply_to_message": {"message_id": 3, "text": "older"},
                   "photo": [{"file_id": "s", "width": 1, "height": 1}, {"file_id": "L", "width": 9, "height": 9}]}),
        );
        row.raw = json!({"kind": "edit", "message": m}).to_string();
        let i = normalise(&row, 7).unwrap();
        assert_eq!(i.reply_to.as_deref(), Some("3"));
        assert_eq!(i.text, "hi");
        assert_eq!(i.attachments, vec!["photo L".to_string()]);
        assert!(i.data.iter().any(|d| d.contains("edits")));
        assert!(!i.plain);
        assert!(i.edited, "an edit is marked, so it is never a stop word");
        assert_eq!(i.sent_ms, Some(1000));
        row.raw = json!({"kind": "new", "message": m}).to_string();
        let new = normalise(&row, 7).unwrap();
        assert!(!new.edited);
        row.raw = json!({"kind":"new","message":{
            "message_id":10, "chat":{"id":7,"type":"private"}, "from":{"id":7,"is_bot":false},
            "forward_origin":{"type":"future_origin"}, "caption":"forwarded command",
            "voice":{"file_id":"clip"}
        }})
        .to_string();
        let forwarded = normalise(&row, 7).unwrap();
        assert_eq!(forwarded.text, "");
        assert_eq!(forwarded.control_start, None);
        assert_eq!(forwarded.data, ["a forwarded message: forwarded command"]);
        assert_eq!(forwarded.attachments, ["voice clip"]);

        // A null origin still marks a forward; stripped quotes are not controls either.
        let mut quoted = json!({"message": {
            "message_id": 10, "chat": {"id": 7, "type": "private"}, "from": {"id": 7, "is_bot": false},
            "caption": "stop\n\"now\"", "caption_entities": [{"type": "expandable_blockquote"}]
        }});
        row.raw = quoted.to_string();
        let quote = normalise(&row, 7).unwrap();
        assert_eq!(quote.text, "stop\n\"now\"");
        assert_eq!(quote.control_start, None);
        quoted
            .get_mut("message")
            .and_then(Value::as_object_mut)
            .unwrap()
            .insert("forward_origin".into(), Value::Null);
        row.raw = quoted.to_string();
        let opaque = normalise(&row, 7).unwrap();
        assert_eq!(opaque.text, "");
        assert!(!opaque.plain);
        assert_eq!(opaque.data, ["a forwarded message: stop\n\"now\""]);
    }

    #[test]
    fn inline_identifiers_leave_only_the_surrounding_prose_as_evidence() {
        let evidence = |text: &str, entities: Value| {
            let raw = RawValue::from_string(entities.to_string()).unwrap();
            authored(text, Some(&raw))
        };
        let code = |offset, length| json!({"type": "code", "offset": offset, "length": length});
        let text = "\u{1d11e} DM me KEY and TOKEN";
        let key = code(9, 3);
        let token = code(17, 5);
        let Some(Authored::Citation(prose)) = evidence(text, json!([key, token])) else {
            panic!("valid UTF-16 offsets must preserve the owner's request");
        };
        assert_eq!(
            prose.split_whitespace().collect::<Vec<_>>(),
            ["\u{1d11e}", "DM", "me", "and"]
        );
        for entities in [
            json!([{"type": "code"}]),
            json!([code(1, 1)]),
            json!([code(0, 1)]),
            json!([code(9, 0)]),
            json!([code(17, 6)]),
            json!([key, code(10, 2)]),
            json!([key, {"type": "pre", "offset": 17, "length": 5}]),
            json!([{"type": "blockquote", "offset": 3, "length": 5}, token]),
        ] {
            assert_eq!(evidence(text, entities), None);
        }
        for (text, entities) in [
            ("KEY TOKEN", json!([code(0, 3), code(4, 5)])),
            ("DM me TOKEN", json!([code(0, 5)])),
            ("/superkit on", json!([code(10, 2)])),
            ("/superkit on", json!([code(0, 9)])),
        ] {
            assert_eq!(evidence(text, entities), None);
        }
    }

    #[test]
    fn captionless_sticker_is_an_attachment_not_owner_words() {
        let mut row = QueueRow {
            room: "7".into(),
            message: "10".into(),
            seq: 5,
            parent: None,
            position_at: 0,
            raw: String::new(),
            created_ms: 0,
        };
        let m = json!({
            "message_id": 10,
            "date": 1,
            "chat": {"id": 7, "type": "private"},
            "from": {"id": 7, "is_bot": false},
            "sticker": {"file_id": "sticker-id", "file_size": 123, "emoji": "👍"}
        });
        let scope = Scope::of(&settings()).unwrap();
        assert_eq!(gate(&m, false, &scope), Some(("7".into(), None)));
        row.raw = json!({"kind": "new", "message": m}).to_string();
        let i = normalise(&row, 7).unwrap();
        assert_eq!(i.text, "");
        assert!(!i.plain);
        assert_eq!(i.attachments, vec!["sticker sticker-id (123 bytes)"]);
        assert_eq!(
            crate::relay::pipeline::envelope(TelegramRelay::NAME, &i),
            "[telegram 7/10] request from the owner (authenticated), room 7\n\
             [file] sticker sticker-id (123 bytes)\nThe owner wrote:\n"
        );
    }

    #[test]
    fn sticker_follows_existing_attachment_types_and_size_is_optional() {
        let mut m = json!({
            "document": {"file_id": "document-id"},
            "photo": [{"file_id": "small", "width": 1, "height": 1},
                      {"file_id": "large", "width": 9, "height": 9}],
            "sticker": {"file_id": "sticker-id"}
        });
        assert_eq!(attachment(&m).as_deref(), Some("document document-id"));
        m.as_object_mut().unwrap().remove("document");
        assert_eq!(attachment(&m).as_deref(), Some("photo large"));
        m.as_object_mut().unwrap().remove("photo");
        assert_eq!(attachment(&m).as_deref(), Some("sticker sticker-id"));
    }
}
