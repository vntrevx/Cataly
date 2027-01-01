//! The owner's Bot Hub bots on Discord (`lanes::bots`): one category, a text channel in it for each
//! bot under the name he gave it, and a thread for each task, started from a message of that
//! channel. They show to whoever sees the home channel and to no one else. The owner is brought
//! into a thread when it needs him and taken out when it no longer does; he can read it from its
//! channel either way. A bot answers under its own name, so that a thread reads
//! as a conversation; what Cataly asks and reports there is its own message.

use std::collections::{HashMap, VecDeque};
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
const OUTGOING: &str = "refused by the outgoing text checks: ";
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
            || self.why.starts_with(OUTGOING)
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
    /// Highest channel ID before filtering by audience. A change of permissions is not a creation.
    pub(crate) newest: i64,
}

impl Server {
    /// A room with a different audience still exists and may have pending replies.
    pub(crate) fn contains(&self, id: &str) -> bool {
        self.channels.iter().any(|c| c["id"] == id)
    }

    /// What a category or channel is called now; `None` when gone or no longer safe.
    pub(crate) fn name(&self, id: &str) -> Option<&str> {
        self.channels
            .iter()
            .find(|c| c["id"] == id && shows_alike(c, &self.audience))?
            .get("name")?
            .as_str()
    }

    /// Only a single new match can account for an unanswered create.
    fn created(&self, after: i64, matches: impl Fn(&Value) -> bool) -> Option<Made> {
        let mut found = self.channels.iter().filter(|c| {
            matches(c)
                && id_field(c, "id").is_some_and(|id| id.seq() > after)
                && shows_alike(c, &self.audience)
        });
        let only = found.next()?;
        if found.next().is_some() {
            return None;
        }
        Made::of(only)
    }

    pub(crate) fn category(&self, after: i64, name: &str) -> Option<String> {
        self.created(after, |c| {
            channel_kind(c) == Some(ChannelType::GuildCategory) && c["name"] == name
        })
        .map(|made| made.id)
    }

    pub(crate) fn channel(
        &self,
        after: i64,
        category: &str,
        name: &str,
        topic: &str,
    ) -> Option<Made> {
        let name = name.to_lowercase().replace(' ', "-");
        self.created(after, |c| {
            channel_kind(c) == Some(ChannelType::GuildText)
                && c["parent_id"] == category
                && c["topic"] == topic
                && c["name"] == name
        })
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
    fn of(made: &Value, channel: Snowflake) -> Option<Self> {
        if id_field(made, "channel_id") != Some(channel) || made["type"] != 1 {
            return None;
        }
        let token = made
            .get("token")?
            .as_str()
            .filter(|token| !token.is_empty())?;
        secrets::learn(token);
        Some(Self {
            id: id_field(made, "id")?,
            token: token.to_string(),
        })
    }
}

/// Recorded before posting, so a rename or a replacement webhook cannot change who spoke.
/// Keep only IDs, never webhook tokens.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Delivery {
    pub(crate) name: String,
    pub(crate) hooks: Vec<String>,
    /// The last message before Cataly took over from the webhook.
    pub(crate) plain_after: Option<String>,
}

/// What a bot says in a thread.
pub(crate) struct Answer<'a> {
    /// The bot in Bot Hub.
    pub(crate) bot: &'a str,
    pub(crate) delivery: &'a Delivery,
    pub(crate) text: &'a str,
    pub(crate) file: Option<&'a File>,
    /// Search for posts from an interrupted attempt only after this message.
    pub(crate) after: &'a str,
    pub(crate) seed: &'a str,
}

impl Answer<'_> {
    /// The name on the bot's own messages.
    fn speaker(&self) -> String {
        self.delivery.name.chars().take(SPEAKER_MAX).collect()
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

fn outgoing(config: &Config, words: &str) -> Result<(), RestError> {
    text::check(words, &config.outgoing)
        .map_err(|why| RestError::refused(&format!("{OUTGOING}{why}")))
}

/// Check the whole message (including its heading) and what rendering will actually post,
/// before sending even the first part.
pub(crate) fn parts<'a>(
    config: &Config,
    text: &str,
    file: Option<&'a File>,
) -> Result<Vec<Part<'a>>, RestError> {
    outgoing(config, text)?;
    if let Some(file) = file {
        outgoing(config, &file.name)?;
    }
    let parts = text::split(&text::render_tables(text.trim()), DISCORD_LIMIT)
        .ok_or_else(|| RestError::refused("empty text"))?;
    let count = parts.len();
    let with_file = |(index, part): (usize, String)| {
        if part != text {
            outgoing(config, &part)?;
        }
        let file = file.filter(|_| index + 1 == count);
        Ok((part, file.into_iter().map(Upload::of).collect()))
    };
    parts.into_iter().enumerate().map(with_file).collect()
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
        let channels = rest.guild_channels(guild).await.map_err(|e| e.why)?;
        let newest = channels
            .iter()
            .filter_map(|c| id_field(c, "id"))
            .max()
            .map_or(0, Snowflake::seq);
        Ok(Server {
            guild,
            channels,
            audience,
            newest,
        })
    }

    /// Stored rooms can outlive a change to either channel's permissions.
    pub(crate) async fn destination(
        &self,
        room: &str,
    ) -> Result<(Arc<Rest>, Snowflake), RestError> {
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
    pub(crate) async fn category(&self, server: &Server, name: &str) -> Result<String, RestError> {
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
    ) -> Result<Made, RestError> {
        let body = json!({
            "name": name, "topic": topic, "type": ChannelType::GuildText, "parent_id": category,
        });
        self.create(server, body).await
    }

    async fn create(&self, server: &Server, mut body: Value) -> Result<Made, RestError> {
        // A channel does not follow its category's permissions, so each is given them.
        if !server.audience.is_empty() {
            put(&mut body, "permission_overwrites", json!(server.audience));
        }
        let (rest, _) = self.client()?;
        let made = rest
            .create_guild_channel(server.guild, body)
            .await
            .map_err(|mut e| {
                if e.code == Some(NO_PERMISSION) {
                    e.why =
                        "Discord refused the channel: give the bot Manage Channels in the server"
                            .into();
                }
                e
            })?;
        if !shows_alike(&made, &server.audience) {
            return Err(RestError::refused(OTHER_AUDIENCE));
        }
        Made::of(&made).ok_or_else(|| RestError::uncertain("Discord named no new channel"))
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
        let prepared = parts(&self.config.borrow(), text, file)?;
        let mut last = None;
        for (index, part) in prepared.iter().enumerate() {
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
    pub(crate) async fn answer<Fut>(
        &self,
        channel: &str,
        thread: &str,
        answer: &Answer<'_>,
        remember: impl Fn(Delivery) -> Fut,
    ) -> Result<String, RestError>
    where
        Fut: Future<Output = Result<(), String>> + Send,
    {
        let (rest, config) = self.client()?;
        let (parent, room) = (id(channel)?, id(thread)?);
        outgoing(&config, &answer.speaker())?;
        let body = parts(&config, answer.text, answer.file)?;
        let count = body.len();
        let mut pending = unsaid(&rest, &config, room, answer, body).await?;
        if answer.delivery.plain_after.is_none() && !pending.left.is_empty() {
            let mut delivery = answer.delivery.clone();
            for attempt in 0..2 {
                let spoken = match self.webhook(&rest, parent).await {
                    Ok(hook) => {
                        // A replacement speaks only for the parts not yet confirmed.
                        let sent = count - pending.left.len();
                        let id = hook.id.to_string();
                        let hooks = &mut delivery.hooks;
                        if hooks.len() != count || hooks.iter().skip(sent).any(|old| old != &id) {
                            hooks.truncate(sent);
                            hooks.resize(count, id);
                            remember(delivery.clone())
                                .await
                                .map_err(|why| RestError::refused(&why))?;
                        }
                        speak(self, &hook, thread, answer, &mut pending).await
                    }
                    Err(e) => Err(e),
                };
                let Err(e) = spoken else { return spoken };
                if e.code.is_some_and(|code| NO_WEBHOOK.contains(&code)) {
                    *self.slot(parent).lock().await = None;
                    if attempt == 0 {
                        continue;
                    }
                } else if !e.lasting() {
                    return Err(e);
                }
                log::info(
                    "a bot's answer is posted as Cataly's",
                    &[("bot", &answer.bot), ("error", &e.why)],
                );
                delivery.hooks.truncate(count - pending.left.len());
                pending.left = pending.fallback(&config, answer)?;
                // Even an earlier message from Cataly can have this exact heading and text.
                let mut latest = route!(GET, "/channels/{room}/messages", Some(room));
                latest.path.to_mut().push_str("?limit=1");
                let history = super::list(rest.get(latest).await?, "Discord sent no message list")?;
                let boundary = match history.first() {
                    Some(message) => id_field(message, "id")
                        .ok_or_else(|| RestError::refused("Discord sent no message ID"))?,
                    None => id(answer.after)?,
                };
                delivery.plain_after = Some(boundary.to_string());
                remember(delivery)
                    .await
                    .map_err(|why| RestError::refused(&why))?;
                break;
            }
        }
        let mut last = pending.last.map(|id| id.to_string());
        for (index, part) in pending.left.iter().enumerate() {
            last = Some(
                self.say_part(thread, part, answer.seed, pending.plain + index)
                    .await?,
            );
        }
        last.ok_or_else(|| RestError::refused("empty text"))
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
            .find_map(|w| Webhook::of(w, channel));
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
            Webhook::of(&made, channel)
                .ok_or_else(|| RestError::refused("Discord named no new webhook"))?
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

struct Pending<'a> {
    left: VecDeque<Part<'a>>,
    last: Option<Snowflake>,
    /// Once Cataly has started posting, keep its part boundaries and nonce numbers.
    plain: usize,
}

impl<'a> Pending<'a> {
    fn fallback(
        &self,
        config: &Config,
        answer: &Answer<'a>,
    ) -> Result<VecDeque<Part<'a>>, RestError> {
        let text = if self.last.is_some() {
            self.left
                .iter()
                .map(|(part, _)| part.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            answer.text.to_string()
        };
        let text = format!("**{}**\n{text}", answer.delivery.name);
        Ok(parts(config, &text, answer.file)?.into())
    }
}

fn matches_part(message: &Value, (text, files): &Part<'_>) -> bool {
    message["content"] == *text
        && message["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|file| file["filename"].as_str())
            .eq(files.iter().map(|file| Some(file.name)))
}

/// A webhook takes no nonce and Cataly's own nonce expires. Recover the exact prefix posted in
/// this turn, whether through our webhook or by Cataly under the bot's name.
async fn unsaid<'a>(
    rest: &Rest,
    config: &Config,
    thread: Snowflake,
    answer: &Answer<'a>,
    body: Vec<Part<'a>>,
) -> Result<Pending<'a>, RestError> {
    let mut pending = Pending {
        left: body.into(),
        last: None,
        plain: 0,
    };
    let mut hooks = answer.delivery.hooks.as_slice();
    let plain_after = answer.delivery.plain_after.as_deref().map(id).transpose()?;
    let after = match plain_after {
        Some(boundary) if hooks.is_empty() => boundary,
        None if hooks.is_empty() => return Ok(pending),
        _ => id(answer.after)?,
    };
    let name = answer.speaker();
    // Discord pages backwards. Keep only possible speakers, then match the prefix forwards,
    // including across a change of webhook or the switch to Cataly.
    let mut history = Vec::new();
    let mut before = None;
    'pages: loop {
        let page = rest.messages(thread, before, 100).await?;
        if page.is_empty() {
            rest.history_readable(thread).await?;
            break;
        }
        for message in page {
            let (id, room) = super::types::ids(&message)
                .ok_or_else(|| RestError::uncertain("Discord sent no message ID"))?;
            if room != thread || before.is_some_and(|cursor| id >= cursor) {
                return Err(RestError::uncertain("inconsistent Discord thread history"));
            }
            if id <= after {
                break 'pages;
            }
            before = Some(id);
            let author = message
                .get("author")
                .and_then(|author| id_field(author, "id"))
                .ok_or_else(|| RestError::uncertain("Discord sent no message author"))?;
            if plain_after.is_some_and(|boundary| id > boundary) {
                let bot = rest
                    .bot_id()
                    .await
                    .map_err(|why| RestError::refused(&why))?;
                if author != bot || message.get("webhook_id").is_some_and(|id| !id.is_null()) {
                    continue;
                }
            } else if id_field(&message, "webhook_id") != Some(author)
                || message.pointer("/author/username").and_then(Value::as_str)
                    != Some(name.as_str())
                || !hooks
                    .iter()
                    .any(|hook| Snowflake::parse(hook) == Some(author))
            {
                continue;
            }
            // Bound retained history to the answer and one extra page, never drop evidence.
            if history.len() >= pending.left.len() + 100 {
                return Err(RestError::uncertain(
                    "too many possible posts for one answer",
                ));
            }
            history.push((id, author, message));
        }
    }
    let mut plain = false;
    for (id, author, message) in history.into_iter().rev() {
        if !plain && plain_after.is_some_and(|boundary| id > boundary) {
            pending.left = pending.fallback(config, answer)?;
            plain = true;
        }
        let Some(part) = pending.left.front() else {
            break;
        };
        if !matches_part(&message, part) {
            continue;
        }
        if plain {
            pending.plain += 1;
        } else {
            let Some((hook, remaining)) = hooks.split_first() else {
                continue;
            };
            if Snowflake::parse(hook) != Some(author) {
                continue;
            }
            hooks = remaining;
        }
        pending.left.pop_front();
        pending.last = Some(id);
    }
    if plain_after.is_some() && !plain {
        pending.left = pending.fallback(config, answer)?;
    }
    Ok(pending)
}

/// Posts the parts of an answer that are not in the thread yet and returns the last one's ID.
async fn speak(
    rooms: &BotRooms,
    webhook: &Webhook,
    thread: &str,
    answer: &Answer<'_>,
    pending: &mut Pending<'_>,
) -> Result<String, RestError> {
    let Webhook { id: hook, token } = webhook;
    while let Some((part, files)) = pending.left.front() {
        // The webhook or a previous part may have kept us waiting.
        let (rest, thread) = rooms.destination(thread).await?;
        let mut post = route!(POST, "/webhooks/{hook}/{token}", Some(*hook));
        let _ = write!(post.path.to_mut(), "?wait=true&thread_id={thread}");
        let body = json!({
            "content": part,
            "username": answer.speaker(),
            "avatar_url": answer.picture(),
            "allowed_mentions": { "parse": [] },
        });
        let made = rest
            .call(post, Some(Body::message(body, files)), Kind::Once)
            .await?;
        pending.last = Some(Created::confirm(thread, made)?.id);
        pending.left.pop_front();
    }
    pending
        .last
        .map(|id| id.to_string())
        .ok_or_else(|| RestError::refused("empty text"))
}
