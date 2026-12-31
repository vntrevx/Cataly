//! The owner's Bot Hub bots on Discord (`lanes::bots`): one category, a text channel in it for each
//! bot under the name he gave it, and a thread for each task, started from a message of that
//! channel. They show to whoever sees the home channel and to no one else. The owner is brought
//! into a thread when it needs him and taken out when it no longer does; he can read it from its
//! channel either way. A bot answers under its own name, so that a thread reads
//! as a conversation; what Cataly asks and reports there is its own message.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, watch};
use twilight_model::channel::{ChannelType, thread::AutoArchiveDuration};
use twilight_model::guild::Permissions;

use super::{
    Body, Created, DONE, FAILED, Rest, RestError, Route, SEEN, Snowflake, Upload, channel_kind,
    nonce, put,
};
use crate::config::session::Bothub;
use crate::config::{Config, DiscordSettings};
use crate::lanes::attach::File;
use crate::log;
use crate::relay::http::Kind;
use crate::relay::text::{self, DISCORD_LIMIT};
use crate::sys::secrets;

/// Discord's error code for a message that already started a thread.
const HAS_THREAD: u64 = 160_004;
/// Discord's error code for a permission the bot lacks.
const NO_PERMISSION: u64 = 50_013;
/// Discord's error codes for a webhook that is gone or whose token no longer counts.
const NO_WEBHOOK: [u64; 2] = [10_015, 50_027];
/// What a channel's settings call the webhook the bots speak through.
const WEBHOOK: &str = "Cataly bots";
const OTHER_AUDIENCE: &str = "the bot's channel no longer shares the audience of [discord] home";
/// The longest name Discord puts on a webhook's message, in characters.
const SPEAKER_MAX: usize = 80;
/// Discord's own default pictures; a bot always has the one its Bot Hub name gives it.
const PICTURES: u32 = 6;
/// The longest name Discord takes for a category, channel or thread, in characters.
pub(crate) const NAME_MAX: usize = 100;
/// What the bots' channels take over from the home channel's permissions: who sees them and may
/// take part. Discord lets a bot set only permissions it has, and `cataly setup` invites it with
/// these.
const SHARED: Permissions = Permissions::VIEW_CHANNEL
    .union(Permissions::SEND_MESSAGES)
    .union(Permissions::SEND_MESSAGES_IN_THREADS)
    .union(Permissions::CREATE_PUBLIC_THREADS)
    .union(Permissions::READ_MESSAGE_HISTORY)
    .union(Permissions::ADD_REACTIONS)
    .union(Permissions::ATTACH_FILES)
    .union(Permissions::EMBED_LINKS);

/// Where a request stands, shown as a reaction on the message that asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mark {
    Working,
    Done,
    Blocked,
}

impl Mark {
    fn emoji(self) -> &'static str {
        match self {
            Self::Working => SEEN,
            Self::Done => DONE,
            Self::Blocked => FAILED,
        }
    }
}

impl RestError {
    /// Neither a refusal nor a change of audience is a reason to retry a post.
    pub(crate) fn lasting(&self) -> bool {
        self.why == OTHER_AUDIENCE
            || self
                .status
                .is_some_and(|s| (400..500).contains(&s) && s != 429)
    }
}

fn id(text: &str) -> Result<Snowflake, RestError> {
    Snowflake::parse(text).ok_or_else(|| RestError::refused("not a Discord ID"))
}

fn id_field(channel: &Value, key: &str) -> Option<Snowflake> {
    channel
        .get(key)
        .and_then(Value::as_str)
        .and_then(Snowflake::parse)
}

/// Who sees a channel and may take part in it. Never treat an unreadable deny as zero.
fn audience(channel: &Value) -> Option<Vec<Value>> {
    let mut shared = Vec::new();
    if let Some(overwrites) = channel.get("permission_overwrites") {
        for entry in overwrites.as_array()? {
            let bits = |key: &str| entry.get(key)?.as_str()?.parse::<u64>().ok();
            let allow = bits("allow")? & SHARED.bits();
            let deny = bits("deny")? & SHARED.bits();
            if allow | deny != 0 {
                let id = id_field(entry, "id")?;
                let kind = entry.get("type")?.as_u64()?;
                shared.push(json!({ "id": id.to_string(), "type": kind,
                    "allow": allow.to_string(), "deny": deny.to_string() }));
            }
        }
    }
    Some(shared)
}

fn shows_alike(channel: &Value, home: &[Value]) -> bool {
    audience(channel)
        .is_some_and(|there| there.len() == home.len() && home.iter().all(|o| there.contains(o)))
}

/// The server's channels as one listing shows them, and who sees the home channel.
pub(crate) struct Server {
    guild: Snowflake,
    channels: Vec<Value>,
    audience: Vec<Value>,
}

impl Server {
    /// What a category or channel is called now; `None` when gone or no longer safe.
    pub(crate) fn name(&self, id: &str) -> Option<&str> {
        self.channels
            .iter()
            .find(|c| c["id"] == id)?
            .get("name")?
            .as_str()
    }

    /// The categories of this name.
    pub(crate) fn categories(&self, name: &str) -> Vec<String> {
        let all = self
            .channels
            .iter()
            .filter(|c| channel_kind(c) == Some(ChannelType::GuildCategory) && c["name"] == name);
        all.filter_map(|c| Some(id_field(c, "id")?.to_string()))
            .collect()
    }

    /// The text channel of `category` with this topic whose ID and name are `wanted`. One that shows
    /// to other people than the ones made here is not ours, whatever it is called.
    pub(crate) fn channel(
        &self,
        category: &str,
        topic: &str,
        wanted: impl Fn(&str, &str) -> bool,
    ) -> Option<Made> {
        self.channels
            .iter()
            .filter(|c| c["parent_id"] == category && c["topic"] == topic)
            .filter(|c| channel_kind(c) == Some(ChannelType::GuildText))
            .filter_map(Made::of)
            .find(|made| wanted(&made.id, &made.name))
    }
}

/// A channel as Discord made it, which writes a name its own way ("REM17" is `rem17` there).
pub(crate) struct Made {
    pub(crate) id: String,
    pub(crate) name: String,
    /// Its messages count from this instant on.
    pub(crate) since_ms: i64,
}

impl Made {
    fn of(channel: &Value) -> Option<Self> {
        let id = id_field(channel, "id")?;
        Some(Self {
            id: id.to_string(),
            name: written(channel).ok()?,
            since_ms: id.sent_ms(),
        })
    }
}

/// The name Discord gave a channel.
fn written(channel: &Value) -> Result<String, RestError> {
    let name = channel.get("name").and_then(Value::as_str);
    name.map(str::to_string)
        .ok_or_else(|| RestError::refused("Discord named no channel"))
}

/// A bot channel's webhook. Discord tells its token only to the bot that made it.
#[derive(Clone)]
struct Webhook {
    id: Snowflake,
    token: String,
}

impl Webhook {
    fn of(made: &Value) -> Option<Self> {
        let token = made.get("token")?.as_str()?;
        secrets::learn(token);
        Some(Self {
            id: id_field(made, "id")?,
            token: token.to_string(),
        })
    }
}

/// What a bot says in a thread.
pub(crate) struct Answer<'a> {
    /// The bot in Bot Hub.
    pub(crate) bot: &'a str,
    /// Its name for the owner.
    pub(crate) name: &'a str,
    pub(crate) text: &'a str,
    pub(crate) file: Option<&'a File>,
    /// The last message known before it. The same words after that one are this answer, posted by
    /// an attempt that was cut short.
    pub(crate) after: &'a str,
    pub(crate) seed: &'a str,
}

impl Answer<'_> {
    /// The name on the bot's own messages.
    fn speaker(&self) -> String {
        self.name.chars().take(SPEAKER_MAX).collect()
    }

    fn picture(&self) -> String {
        // These numbers give the usual bots of a Bot Hub different pictures.
        let of = self
            .bot
            .bytes()
            .fold(0_u32, |h, b| h.wrapping_mul(55).wrapping_add(b.into()));
        format!(
            "https://cdn.discordapp.com/embed/avatars/{}.png",
            (of >> 9) % PICTURES
        )
    }
}

/// One message's text and files.
type Part<'a> = (String, Vec<Upload<'a>>);

/// `text` in parts Discord takes, with `file` on the last one.
pub(crate) fn parts<'a>(text: &str, file: Option<&'a File>) -> Result<Vec<Part<'a>>, RestError> {
    let parts = text::split(&text::render_tables(text.trim()), DISCORD_LIMIT)
        .ok_or_else(|| RestError::refused("empty text"))?;
    let count = parts.len();
    let with_file = |(index, part)| {
        let file = file.filter(|_| index + 1 == count);
        (part, file.into_iter().map(Upload::of).collect())
    };
    Ok(parts.into_iter().enumerate().map(with_file).collect())
}

pub(crate) struct BotRooms {
    config: watch::Receiver<Arc<Config>>,
    bound: Mutex<Option<Arc<Binding>>>,
    /// By channel. Each is locked while it is made, so that its channel does not get two and no
    /// other channel waits.
    webhooks: Mutex<HashMap<Snowflake, Arc<AsyncMutex<Option<Webhook>>>>>,
}

/// Use the very client whose account intake checked, not a fresh read of the token file.
pub(crate) struct Binding {
    rest: Arc<Rest>,
    discord: DiscordSettings,
    pub(crate) bothub: Bothub,
    pub(crate) writer: watch::Receiver<()>,
}

pub(crate) struct Active<'a>(&'a BotRooms);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        *self.0.bound.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

impl BotRooms {
    pub(crate) fn new(config: watch::Receiver<Arc<Config>>) -> Self {
        Self {
            config,
            bound: Mutex::default(),
            webhooks: Mutex::default(),
        }
    }

    pub(crate) fn bind(
        &self,
        discord: &DiscordSettings,
        bothub: &Bothub,
        rest: Arc<Rest>,
        writer: watch::Receiver<()>,
    ) -> Active<'_> {
        self.webhooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        *self.bound.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(Binding {
            rest,
            discord: discord.clone(),
            bothub: bothub.clone(),
            writer,
        }));
        Active(self)
    }

    pub(crate) fn binding(&self, config: &Config) -> Option<Arc<Binding>> {
        let bound = self
            .bound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        (config.discord.intake()
            && super::intake::rooms_only(&bound.discord, &config.discord)
            && config.lead.as_ref()?.bothub.as_ref() == Some(&bound.bothub))
        .then_some(bound)
    }

    fn client(&self) -> Result<(Arc<Rest>, Arc<Config>), RestError> {
        let config = Arc::clone(&self.config.borrow());
        let bound = self
            .binding(&config)
            .ok_or_else(|| RestError::refused("bot intake stopped"))?;
        Ok((Arc::clone(&bound.rest), config))
    }

    async fn home(rest: &Rest, config: &Config) -> Result<(Snowflake, Vec<Value>), RestError> {
        let home = config
            .discord
            .home()
            .ok_or_else(|| RestError::refused("set [discord] home for the bots' channels"))?;
        let room = rest.channel(home).await?;
        if channel_kind(&room) == Some(ChannelType::PrivateThread) {
            return Err(RestError::refused(
                "[discord] home is a private thread: set a channel as home for the bots",
            ));
        }
        // A public thread is seen by whoever sees its channel.
        let room = Self::parent(rest, room).await?;
        let guild = id_field(&room, "guild_id")
            .ok_or_else(|| RestError::refused("[discord] home must be a channel of a server"))?;
        let shared = audience(&room)
            .ok_or_else(|| RestError::refused("cannot read [discord] home permissions"))?;
        Ok((guild, shared))
    }

    async fn parent(rest: &Rest, room: Value) -> Result<Value, RestError> {
        if channel_kind(&room).is_some_and(ChannelType::is_thread) {
            let parent = id_field(&room, "parent_id")
                .ok_or_else(|| RestError::refused("Discord named no parent for the thread"))?;
            rest.channel(parent).await
        } else {
            Ok(room)
        }
    }

    pub(crate) async fn server(&self) -> Result<Server, String> {
        let (rest, config) = self.client().map_err(|e| e.why)?;
        let (guild, audience) = Self::home(&rest, &config).await.map_err(|e| e.why)?;
        let mut channels = rest.guild_channels(guild).await.map_err(|e| e.why)?;
        channels.retain(|c| shows_alike(c, &audience));
        Ok(Server {
            guild,
            channels,
            audience,
        })
    }

    /// Stored rooms can outlive a change to either channel's permissions.
    async fn destination(&self, room: &str) -> Result<(Arc<Rest>, Snowflake), RestError> {
        let (rest, config) = self.client()?;
        let room = id(room)?;
        Self::check(&rest, &config, room).await?;
        Ok((rest, room))
    }

    async fn check(rest: &Rest, config: &Config, room: Snowflake) -> Result<(), RestError> {
        let (guild, home) = Self::home(rest, config).await?;
        let channel = Self::parent(rest, rest.channel(room).await?).await?;
        if id_field(&channel, "guild_id") != Some(guild)
            || channel_kind(&channel) != Some(ChannelType::GuildText)
            || !shows_alike(&channel, &home)
        {
            return Err(RestError::refused(OTHER_AUDIENCE));
        }
        Ok(())
    }

    /// Only stored IDs identify our rooms. Unrelated rooms can have the same name.
    pub(crate) async fn category(&self, server: &Server, name: &str) -> Result<String, String> {
        let body = json!({ "name": name, "type": ChannelType::GuildCategory });
        Ok(self.create(server, body).await?.id)
    }

    /// A new channel for a bot.
    pub(crate) async fn channel(
        &self,
        server: &Server,
        category: &str,
        name: &str,
        topic: &str,
    ) -> Result<Made, String> {
        let body = json!({
            "name": name, "topic": topic, "type": ChannelType::GuildText, "parent_id": category,
        });
        self.create(server, body).await
    }

    async fn create(&self, server: &Server, mut body: Value) -> Result<Made, String> {
        // A channel does not follow its category's permissions, so each is given them.
        if !server.audience.is_empty() {
            put(&mut body, "permission_overwrites", json!(server.audience));
        }
        let (rest, _) = self.client().map_err(|e| e.why)?;
        let made = rest
            .create_guild_channel(server.guild, body)
            .await
            .map_err(|e| {
                if e.code == Some(NO_PERMISSION) {
                    "Discord refused the channel: give the bot Manage Channels in the server".into()
                } else {
                    e.why
                }
            })?;
        if !shows_alike(&made, &server.audience) {
            return Err(OTHER_AUDIENCE.into());
        }
        Made::of(&made).ok_or_else(|| "Discord named no new channel".into())
    }

    /// Renames a channel; returns the name as Discord writes it.
    pub(crate) async fn rename(&self, channel: &str, name: &str) -> Result<String, RestError> {
        let (rest, channel) = self.destination(channel).await?;
        let renamed = rest
            .call(
                route!(PATCH, "/channels/{channel}", Some(channel)),
                Some(Body::Json(json!({ "name": name }))),
                Kind::Idempotent,
            )
            .await?;
        written(&renamed)
    }

    /// Starts the thread of `message`, which takes that message's ID. Asking again changes nothing.
    pub(crate) async fn thread(
        &self,
        channel: &str,
        message: &str,
        title: &str,
    ) -> Result<(), RestError> {
        let (rest, channel) = self.destination(channel).await?;
        let message = id(message)?;
        let name: String = title.chars().take(NAME_MAX).collect();
        let started = rest
            .call(
                route!(
                    POST,
                    "/channels/{channel}/messages/{message}/threads",
                    Some(channel)
                ),
                Some(Body::Json(
                    json!({ "name": name, "auto_archive_duration": AutoArchiveDuration::Week }),
                )),
                Kind::Idempotent,
            )
            .await;
        match started {
            Err(e) if e.code == Some(HAS_THREAD) => Ok(()),
            other => other.map(drop),
        }
    }

    /// Posts `text` once (the seed makes the nonce), with `file` on its last part; returns that
    /// part's ID.
    pub(crate) async fn say(
        &self,
        room: &str,
        text: &str,
        seed: &str,
        file: Option<&File>,
    ) -> Result<String, RestError> {
        let mut last = None;
        for (index, part) in parts(text, file)?.iter().enumerate() {
            last = Some(self.say_part(room, part, seed, index).await?);
        }
        last.ok_or_else(|| RestError::refused("empty text"))
    }

    /// A request records progress after each part, before sending the next one.
    pub(crate) async fn say_part(
        &self,
        room: &str,
        (part, files): &Part<'_>,
        seed: &str,
        index: usize,
    ) -> Result<String, RestError> {
        let (rest, room) = self.destination(room).await?;
        let post = || {
            rest.create_with(
                room,
                json!({ "content": part, "nonce": nonce(seed, index) }),
                files,
            )
        };
        let sent = match post().await {
            Err(e) if e.archived() => {
                rest.unarchive(room).await?;
                post().await?
            }
            result => result?,
        };
        Ok(sent.id.to_string())
    }

    /// Posts a bot's answer under the bot's name and returns its last part's ID. Where Cataly may
    /// not manage webhooks, or Discord takes no such name, Cataly posts it with the name on top, or
    /// what is missing of it.
    pub(crate) async fn answer(
        &self,
        channel: &str,
        thread: &str,
        answer: &Answer<'_>,
    ) -> Result<String, RestError> {
        let (rest, config) = self.client()?;
        let (parent, room) = (id(channel)?, id(thread)?);
        let mut refused = String::new();
        // Someone can have deleted the webhook; the second time it is a new one.
        for _ in 0..2 {
            let spoken = match self.webhook(&rest, parent).await {
                Ok(webhook) => speak(&rest, &config, &webhook, room, answer).await,
                Err(e) => Err(e),
            };
            match spoken {
                Err(e) if e.code.is_some_and(|code| NO_WEBHOOK.contains(&code)) => {
                    *self.slot(parent).lock().await = None;
                    refused = e.why;
                }
                Err(e) if e.lasting() => {
                    refused = e.why;
                    break;
                }
                other => return other,
            }
        }
        log::info(
            "a bot's answer is posted as Cataly's",
            &[("bot", &answer.bot), ("error", &refused)],
        );
        let text = match unsaid(&rest, room, answer, None).await {
            Ok((left, Some(last))) if left.is_empty() => return Ok(last.to_string()),
            Ok((left, Some(_))) => {
                let left: Vec<String> = left.into_iter().map(|(part, _)| part).collect();
                left.join("\n")
            }
            Err(e) if !e.lasting() => return Err(e),
            _ => answer.text.to_string(),
        };
        let text = format!("**{}**\n{text}", answer.name);
        self.say(thread, &text, answer.seed, answer.file).await
    }

    fn slot(&self, channel: Snowflake) -> Arc<AsyncMutex<Option<Webhook>>> {
        let mut all = self.webhooks.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(all.entry(channel).or_default())
    }

    /// The webhook the bots speak through in `channel`, made when it has none.
    async fn webhook(&self, rest: &Rest, channel: Snowflake) -> Result<Webhook, RestError> {
        let slot = self.slot(channel);
        let mut known = slot.lock().await;
        if let Some(webhook) = &*known {
            return Ok(webhook.clone());
        }
        let all = rest
            .get(route!(GET, "/channels/{channel}/webhooks", Some(channel)))
            .await?;
        let ours = all
            .as_array()
            .into_iter()
            .flatten()
            .filter(|w| w["name"] == WEBHOOK)
            .find_map(Webhook::of);
        let webhook = if let Some(ours) = ours {
            ours
        } else {
            let made = rest
                .call(
                    route!(POST, "/channels/{channel}/webhooks", Some(channel)),
                    Some(Body::Json(json!({ "name": WEBHOOK }))),
                    Kind::Once,
                )
                .await?;
            Webhook::of(&made).ok_or_else(|| RestError::refused("Discord named no new webhook"))?
        };
        *known = Some(webhook.clone());
        Ok(webhook)
    }

    /// Shows `mark` on a message, then takes off the one before, so it never shows none.
    pub(crate) async fn mark(
        &self,
        room: &str,
        message: &str,
        mark: Option<Mark>,
        was: Option<Mark>,
    ) -> Result<(), RestError> {
        let (rest, _) = self.client()?;
        let room = id(room)?;
        let message = id(message)?;
        if let Some(mark) = mark {
            rest.react(room, message, mark.emoji()).await?;
        }
        match was.filter(|was| Some(*was) != mark) {
            Some(was) => rest.unreact(room, message, was.emoji()).await,
            None => Ok(()),
        }
    }

    /// Brings the owner into the thread: Discord lists it for him and notifies him of what is posted
    /// there from then on.
    pub(crate) async fn invite(&self, thread: &str) -> Result<(), RestError> {
        let (rest, config) = self.client()?;
        let thread = id(thread)?;
        Self::check(&rest, &config, thread).await?;
        let owner = config
            .discord
            .owner
            .ok_or_else(|| RestError::refused("no [discord] owner"))?;
        let add = || {
            rest.call(
                route!(
                    PUT,
                    "/channels/{thread}/thread-members/{owner}",
                    Some(thread)
                ),
                None,
                Kind::Idempotent,
            )
        };
        match add().await {
            Err(e) if e.archived() => {
                rest.unarchive(thread).await?;
                add().await.map(drop)
            }
            other => other.map(drop),
        }
    }

    /// Takes the owner out of the thread, whichever of his accounts is in it.
    pub(crate) async fn dismiss(&self, thread: &str) -> Result<(), RestError> {
        let (rest, config) = self.client()?;
        let thread = id(thread)?;
        for user in config.discord.owners() {
            let left = rest
                .call(
                    route!(
                        DELETE,
                        "/channels/{thread}/thread-members/{user}",
                        Some(thread)
                    ),
                    None,
                    Kind::Idempotent,
                )
                .await;
            match left {
                // He was not in it, or it is archived and off his list already.
                Err(e) if e.status == Some(404) || e.archived() => {}
                other => drop(other?),
            }
        }
        Ok(())
    }
}

/// The parts of an answer that the thread does not show yet, and the last message that shows one. A
/// webhook takes no nonce, so an attempt that was cut short is told by what `hook` left there, or one
/// before it under the bot's name.
async fn unsaid<'a>(
    rest: &Rest,
    thread: Snowflake,
    answer: &Answer<'a>,
    hook: Option<Snowflake>,
) -> Result<(Vec<Part<'a>>, Option<Snowflake>), RestError> {
    let mut since = route!(GET, "/channels/{thread}/messages", Some(thread));
    let _ = write!(since.path.to_mut(), "?limit=100&after={}", answer.after);
    let since = rest.get(since).await?;
    let name = answer.speaker();
    let mut there: Vec<(Snowflake, &str)> = since
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| {
            let by = id_field(m, "webhook_id");
            let speaker = m.pointer("/author/username").and_then(Value::as_str);
            by.is_some() && (by == hook || speaker == Some(name.as_str()))
        })
        .filter_map(|m| Some((id_field(m, "id")?, m.get("content")?.as_str()?.trim())))
        .collect();
    let mut last = None;
    let mut left = parts(answer.text, answer.file)?;
    left.retain(|(part, _)| {
        let Some(at) = there.iter().position(|(_, said)| *said == part.trim()) else {
            return true;
        };
        last = Some(there.swap_remove(at).0);
        false
    });
    Ok((left, last))
}

/// Posts the parts of an answer that are not in the thread yet and returns the last one's ID.
async fn speak(
    rest: &Rest,
    config: &Config,
    webhook: &Webhook,
    thread: Snowflake,
    answer: &Answer<'_>,
) -> Result<String, RestError> {
    let Webhook { id: hook, token } = webhook;
    let (left, mut last) = unsaid(rest, thread, answer, Some(*hook)).await?;
    for (part, files) in left {
        // The webhook or a previous part may have kept us waiting.
        BotRooms::check(rest, config, thread).await?;
        let mut post = route!(POST, "/webhooks/{hook}/{token}", Some(*hook));
        let _ = write!(post.path.to_mut(), "?wait=true&thread_id={thread}");
        let body = json!({
            "content": part,
            "username": answer.speaker(),
            "avatar_url": answer.picture(),
            "allowed_mentions": { "parse": [] },
        });
        let made = rest
            .call(post, Some(Body::message(body, &files)), Kind::Once)
            .await?;
        last = Some(Created::confirm(thread, made)?.id);
    }
    last.map(|id| id.to_string())
        .ok_or_else(|| RestError::refused("empty text"))
}
