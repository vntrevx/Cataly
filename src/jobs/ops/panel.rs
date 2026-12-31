//! The ops room (`[ops]`): one live panel message and a few alerts, in the owner's language.
//!
//! Events routed to the ops destination are not posted as lines: the router hands them here. The
//! panel is the board post rule applied to a Components V2 message (created once with its banner,
//! pinned when the bot may, edited in place at most once a minute when something it shows changed
//! and at most once a quarter hour when only its moving numbers did, never recreated after an
//! uncertain create). A panel an older Cataly posted as an embed is deleted once this one is up.
//! Alerts are separate small embeds for what is worth a ping:
//! the host low on memory or disk, a usage level reached, a job failing twice in a row, a refused
//! backup, GitHub news and new mail. An alert whose condition clears is edited to
//! show it resolved. Each alert kind posts at most once an hour; the owner's mute silences new
//! alerts while the panel keeps updating. Owner-only buttons refresh the panel, show the usage
//! table and mute.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::media::{Media, Stamp};
use super::render::{Host, Issue, Level, Limit, Panel, PanelAction, Recent};
use super::status::WorkerLine;
use super::{JOB_FAILURES, PeopleFn, render, voice};
use crate::config::ops::{AlertKind, OpsSettings};
use crate::config::{Config, Destination, DiscordSettings, Language, Owner, Work, file};
use crate::jobs::owner::pressure;
use crate::jobs::{Ctx, Jobs, JobsError};
use crate::lanes::BoxFut;
use crate::lanes::board::{self, Board, EVERY_MS, Post};
use crate::lanes::docs::{self, BOARD};
use crate::log;
use crate::omp::usage::{AccountNames, Usage};
use crate::proto::JobView;
use crate::relay::discord::{Rest, RestError, Snowflake, Upload, nonce};
use crate::store::{EventRecord, Reads, Store};
use crate::sys::now_ms;

/// Coordination record kind of the ops room's state and the owner's mute.
const STATE: &str = "ops";
const MUTE_ID: &str = "mute";
/// Samples and checks this often when nothing wakes the panel earlier.
const EVERY: Duration = Duration::from_secs(30);
const HOUR_MS: i64 = 3_600_000;
const RECENT_KEEP: usize = 3;
const INBOX_MAX: usize = 256;
/// Resolved alerts are forgotten after a day.
const RESOLVED_KEEP_MS: i64 = 24 * HOUR_MS;
/// Voice uses the same Gateway facts as the call, not another connection or owner poll.
type VoiceFn = Arc<dyn Fn() -> BoxFut<'static, Option<voice::Voice>> + Send + Sync>;

/// The hand-off between the router, the buttons and the panel task.
#[derive(Default)]
pub(crate) struct Ops {
    /// Routine events have no alert or recent line, but still take a slot for FIFO eviction.
    inbox: Mutex<VecDeque<Option<Recent>>>,
    /// Only while a private Stop receipt is being prepared.
    pub(crate) stops: super::work::Stops,
    pub(super) wake: Notify,
    voice: OnceLock<VoiceFn>,
    /// The owner asked for a refresh.
    refresh: AtomicBool,
    /// The last reason the panel could not be kept, logged once.
    trouble: Mutex<Option<String>>,
    /// Whether the panel is pinned, for this hub run.
    pin: Mutex<PinTrack>,
    /// Why a configured panel image was not used, as last told: a reason is logged once, not on
    /// every pass.
    images: Mutex<Option<String>>,
    /// The owner's images as last read, kept while their files stay as they were.
    loaded: Mutex<Option<Loaded>>,
    /// Debug builds only: the panel waits for its people (fault point `people_late`).
    #[cfg(debug_assertions)]
    asked: Notify,
}

impl Ops {
    /// An event for the ops room (from the router).
    pub(in crate::jobs) fn take(&self, event: Cow<'_, EventRecord>) {
        let recent = (!routine(&event)).then(|| recent_of(event));
        {
            let mut inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
            if inbox.len() >= INBOX_MAX {
                inbox.pop_front();
            }
            inbox.push_back(recent);
        }
        self.wake.notify_one();
    }

    pub(crate) fn set_voice(&self, voice: VoiceFn) {
        let _ = self.voice.set(voice);
    }

    /// Debug builds only: waits until the panel waits for its people.
    #[cfg(debug_assertions)]
    pub(crate) async fn asked(&self) {
        self.asked.notified().await;
    }

    fn drain(&self) -> VecDeque<Option<Recent>> {
        let mut inbox = self.inbox.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *inbox)
    }

    fn trouble(&self, why: Option<String>) {
        let mut last = self.trouble.lock().unwrap_or_else(PoisonError::into_inner);
        if *last != why {
            if let Some(w) = &why {
                log::warn("ops panel not kept", &[("reason", w)]);
            }
            *last = why;
        }
    }

    /// The images the panel and its alerts upload: the owner's files from `[ops]`, else the
    /// embedded artwork. Configured files are looked at off the async runtime on every pass and
    /// read (up to two images of 8 MiB each) only when one changed on disk since the last read. A
    /// file that cannot be used is told once, not on every pass.
    async fn media(&self, settings: &OpsSettings) -> Arc<Media> {
        let (media, complaints) = if Media::configured(settings) {
            let settings = settings.clone();
            let kept = self.loaded().clone();
            let read = crate::sys::blocking(move || {
                let stamp = Stamp::of(&settings);
                match kept {
                    Some(kept) if kept.stamp == stamp => kept,
                    _ => {
                        let (media, complaints) = Media::load(&settings);
                        Loaded {
                            stamp,
                            media: Arc::new(media),
                            complaints,
                        }
                    }
                }
            });
            match read.await {
                Ok(loaded) => {
                    *self.loaded() = Some(loaded.clone());
                    (loaded.media, loaded.complaints)
                }
                Err(e) => {
                    log::warn("ops images not read", &[("error", &e.to_string())]);
                    (Arc::default(), Vec::new())
                }
            }
        } else {
            *self.loaded() = None;
            (Arc::default(), Vec::new())
        };
        let now = (!complaints.is_empty()).then(|| complaints.join("; "));
        let mut last = self.images.lock().unwrap_or_else(PoisonError::into_inner);
        if *last != now {
            if let Some(reason) = &now {
                log::warn("ops image not used", &[("reason", reason)]);
            }
            *last = now;
        }
        media
    }

    fn loaded(&self) -> std::sync::MutexGuard<'_, Option<Loaded>> {
        self.loaded.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The owner's images and what was said of them, for the files as `stamp` found them.
#[derive(Clone)]
struct Loaded {
    stamp: Stamp,
    media: Arc<Media>,
    complaints: Vec<String>,
}

/// The ops room's own record: alerts, when each kind last posted, and the recent list.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    alerts: BTreeMap<String, Alert>,
    posted: BTreeMap<String, i64>,
    recent: Vec<Recent>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Alert {
    title: String,
    detail: String,
    opened_ms: i64,
    /// The alert post, when one was made.
    message: Option<String>,
    resolved_ms: Option<i64>,
    /// The thumbnail the post was made with ([`Image::digest`]); empty for the embedded one, so a
    /// record written before the owner could set images loads as the embedded one.
    #[serde(default)]
    thumb: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Mute {
    until_ms: Option<i64>,
}

/// What an event means for the alerts.
enum Act {
    Open(String, AlertKind),
    Close(String),
    Once(AlertKind),
    Nothing,
}

fn act(e: &Recent) -> Act {
    let key = |what: &str| format!("{what}:{}", e.job);
    match e.kind.as_str() {
        // The key 0.2.10 gave its pressure alert, so a card opened before the update closes too.
        "host.low" => Act::Open("pressure".into(), AlertKind::Pressure),
        "host.cleared" => Act::Close("pressure".into()),
        "quota.level" | "quota.login_expired" | "quota.pace" => Act::Once(AlertKind::Quota),
        "backup.refused" => Act::Open(key("backup"), AlertKind::Backup),
        "backup.clean" => Act::Close(key("backup")),
        "github.pr" | "github.notification" | "pr.feedback" | "pr.check_failed" | "pr.merged" => {
            Act::Once(AlertKind::Github)
        }
        "items.new" => Act::Once(AlertKind::Mail),
        _ => Act::Nothing,
    }
}

/// These events neither trigger an alert nor appear in the recent list.
fn routine(e: &EventRecord) -> bool {
    matches!(e.kind.as_str(), "pr.baseline" | "pr.pushed" | "run.skipped")
        || (e.kind == "run.done" && e.severity == "info")
}

/// Keep just what the panel words, never the command output or its path. Only a concurrent
/// delivery to another destination needs us to copy even these fields.
fn recent_of(event: Cow<'_, EventRecord>) -> Recent {
    match event {
        Cow::Owned(e) => Recent {
            at_ms: e.at_ms,
            kind: e.kind,
            job: e.job,
            fields: e.fields,
            text: e.text,
        },
        Cow::Borrowed(e) => Recent {
            at_ms: e.at_ms,
            kind: e.kind.clone(),
            job: e.job.clone(),
            fields: e.fields.clone(),
            text: e.text.clone(),
        },
    }
}

/// One pass of the ops room for one destination, with time and messenger supplied.
pub(crate) struct Turn<'a, B: Board + ?Sized> {
    pub(crate) store: &'a Store,
    pub(crate) board: &'a B,
    pub(crate) settings: &'a OpsSettings,
    pub(crate) lang: Language,
    /// The destination name: the key of the room's state.
    pub(crate) dest: &'a str,
    pub(crate) channel: &'a str,
    pub(crate) now: i64,
    pub(crate) version: &'a str,
    /// The panel's pin state, kept for the hub run.
    pub(crate) pin: &'a Mutex<PinTrack>,
    /// The images the panel and its alerts upload.
    pub(crate) media: &'a Media,
}

impl<B: Board + ?Sized> Turn<'_, B> {
    /// Takes the events, opens and resolves alerts, then keeps the panel. Returns when the panel is
    /// due again if a change waits for its minute or quarter hour.
    pub(crate) async fn run(
        &self,
        mut panel: Panel,
        events: VecDeque<Option<Recent>>,
        jobs: &[JobView],
        force: bool,
    ) -> Option<i64> {
        let mut state = match docs::get::<State>(self.store, STATE, self.dest).await {
            Ok(s) => s.map_or_default(|(s, _)| s),
            Err(e) => {
                log::warn("ops record unreadable", &[("error", &e)]);
                State::default()
            }
        };
        let before = state.clone();
        let muted = muted_until(self.store, self.now).await;
        let excess = state.recent.len().saturating_sub(RECENT_KEEP);
        state.recent.drain(..excess);
        for recent in events.into_iter().flatten() {
            match act(&recent) {
                Act::Open(key, kind) => {
                    let (title, detail) = self.words(&recent);
                    self.open(&mut state, &key, kind, &title, &detail, muted)
                        .await;
                }
                Act::Close(key) => self.close(&mut state, &key).await,
                Act::Once(kind) => {
                    let (title, detail) = self.words(&recent);
                    self.post(
                        &mut state,
                        kind,
                        &title,
                        &detail,
                        self.now,
                        Level::Watch,
                        muted,
                    )
                    .await;
                }
                Act::Nothing => {}
            }
            if state.recent.len() == RECENT_KEEP {
                state.recent.remove(0);
            }
            state.recent.push(recent);
        }
        self.jobs(&mut state, jobs, muted).await;
        let now = self.now;
        state
            .alerts
            .retain(|_, a| a.resolved_ms.is_none_or(|r| now - r < RESOLVED_KEEP_MS));
        state.posted.retain(|_, at| now - *at < HOUR_MS);
        if state != before
            && let Err(e) = docs::put(self.store, STATE, self.dest, &state, None).await
        {
            log::warn("ops record not saved", &[("error", &e)]);
        }
        panel.recent = state.recent;
        panel.muted_until_ms = muted;
        let key = panel_key(self.channel);
        let message = self.message(&key).await;
        if let Some(m) = &message {
            panel.pin_refused = self.keep_pin(m).await;
        }
        let body = render::panel(&panel, self.lang, self.version).to_string();
        let gist = render::panel(&panel.steady(), self.lang, self.version).to_string();
        // The pin is kept below, retried while it fails.
        let due = board::publish(
            self.store,
            &NoPin(self.board),
            &key,
            self.channel,
            board::Shown {
                body: &body,
                gist: &gist,
                media: &self.media.banner.digest(),
            },
            now,
            force,
        )
        .await;
        if message.is_none()
            && let Some(m) = self.message(&key).await
        {
            self.keep_pin(&m).await;
        }
        due
    }

    /// The panel's message, once created.
    async fn message(&self, key: &str) -> Option<String> {
        match docs::get::<Post>(self.store, BOARD, key).await {
            Ok(found) => found.and_then(|(p, _)| p.message),
            Err(_) => None,
        }
    }

    /// Pins the panel while it is not known pinned: right away, then at most once an hour. Once
    /// pinned, an unpin by hand (seen at most once an hour) ends the tries for this hub run. Returns
    /// whether the panel is unpinned for lack of the permission.
    async fn keep_pin(&self, message: &str) -> bool {
        let lock = || self.pin.lock().unwrap_or_else(PoisonError::into_inner);
        let pinned = {
            let mut t = lock();
            if t.message.as_deref() != Some(message) {
                *t = PinTrack {
                    message: Some(message.to_string()),
                    refusals_logged: t.refusals_logged,
                    ..PinTrack::default()
                };
            }
            let due = t.last_ms.is_none_or(|at| self.now - at >= HOUR_MS);
            if t.stopped || !due {
                return t.refused();
            }
            t.last_ms = Some(self.now);
            t.pinned
        };
        if pinned {
            let shown = self.board.board_is_pinned(self.channel, message).await;
            let mut t = lock();
            if shown == Some(false) {
                t.stopped = true;
            }
            return t.refused();
        }
        let result = self.board.board_pin(self.channel, message).await;
        let mut t = lock();
        match result {
            Ok(()) => {
                t.pinned = true;
                t.refused_now = false;
            }
            Err((true, why)) => {
                t.refused_now = true;
                if t.refusals_logged == 0 {
                    t.refusals_logged += 1;
                    log::info(
                        "ops panel not pinned: the bot may not pin messages; tried again hourly",
                        &[("error", &why)],
                    );
                }
            }
            Err((false, why)) => log::info("ops panel not pinned", &[("error", &why)]),
        }
        t.refused()
    }
}

/// The panel's pin as this hub run knows it.
#[derive(Debug, Default)]
pub(crate) struct PinTrack {
    /// The message the rest is about.
    message: Option<String>,
    pinned: bool,
    /// Unpinned by hand after a pin: no more tries until the hub restarts.
    stopped: bool,
    /// The last try refused for lack of the permission.
    refused_now: bool,
    /// The last try or check.
    last_ms: Option<i64>,
    /// Refusals logged this run: at most one.
    refusals_logged: u32,
}

impl PinTrack {
    fn refused(&self) -> bool {
        self.refused_now && !self.pinned && !self.stopped
    }
}

/// A board whose posts are not pinned on create: the ops panel keeps its pin itself.
struct NoPin<'a, B: Board + ?Sized>(&'a B);

impl<B: Board + ?Sized> Board for NoPin<'_, B> {
    fn board_find<'a>(
        &'a self,
        channel: &'a str,
        before: Option<&'a str>,
    ) -> BoxFut<'a, Result<crate::lanes::board::Found, String>> {
        self.0.board_find(channel, before)
    }
    fn board_create<'a>(
        &'a self,
        channel: &'a str,
        text: &'a str,
        nonce: &'a str,
    ) -> BoxFut<'a, Result<String, (bool, String)>> {
        self.0.board_create(channel, text, nonce)
    }
    fn board_edit<'a>(
        &'a self,
        channel: &'a str,
        message: &'a str,
        text: &'a str,
        upload: bool,
    ) -> BoxFut<'a, Result<(), String>> {
        self.0.board_edit(channel, message, text, upload)
    }
}

/// The board destination of the panel in `channel`.
fn panel_key(channel: impl std::fmt::Display) -> String {
    format!("panel:{channel}")
}

impl<B: Board + ?Sized> Turn<'_, B> {
    fn words(&self, r: &Recent) -> (String, String) {
        (render::line(r, self.lang), render::detail(r, self.lang))
    }

    /// Opens an alert unless one is open under `key`; it is posted when allowed.
    async fn open(
        &self,
        state: &mut State,
        key: &str,
        kind: AlertKind,
        title: &str,
        detail: &str,
        muted: Option<i64>,
    ) {
        if state
            .alerts
            .get(key)
            .is_some_and(|a| a.resolved_ms.is_none())
        {
            return;
        }
        let message = self
            .post(state, kind, title, detail, self.now, Level::Act, muted)
            .await;
        state.alerts.insert(
            key.to_string(),
            Alert {
                title: title.to_string(),
                detail: detail.to_string(),
                opened_ms: self.now,
                message,
                resolved_ms: None,
                thumb: self.media.thumbnail.digest(),
            },
        );
    }

    /// Marks the alert under `key` resolved and edits its post to say so.
    async fn close(&self, state: &mut State, key: &str) {
        let Some(alert) = state.alerts.get_mut(key) else {
            return;
        };
        if alert.resolved_ms.is_some() {
            return;
        }
        alert.resolved_ms = Some(self.now);
        let Some(message) = alert.message.clone() else {
            return;
        };
        let body = render::resolved(
            &alert.title,
            &alert.detail,
            alert.opened_ms,
            self.now,
            self.lang,
            &self.media.thumbnail.name,
        );
        // Only a thumbnail that changed since the post is uploaded again; with the embedded one
        // the edit is the plain one an alert always had.
        let thumb = self.media.thumbnail.digest();
        let upload = alert.thumb != thumb;
        match self
            .board
            .board_edit(self.channel, &message, &body.to_string(), upload)
            .await
        {
            Ok(()) => alert.thumb = thumb,
            Err(e) => log::warn("ops alert not marked resolved", &[("error", &e)]),
        }
    }

    /// Posts an alert when its kind is on, nothing is muted and the kind has not posted within
    /// the hour; returns the post.
    #[allow(clippy::too_many_arguments)]
    async fn post(
        &self,
        state: &mut State,
        kind: AlertKind,
        title: &str,
        detail: &str,
        opened: i64,
        level: Level,
        muted: Option<i64>,
    ) -> Option<String> {
        let recent = state
            .posted
            .get(kind.name())
            .is_some_and(|at| self.now - at < HOUR_MS);
        if !self.settings.alerts(kind) || muted.is_some() || recent {
            return None;
        }
        state.posted.insert(kind.name().to_string(), self.now);
        let body = render::alert(
            title,
            detail,
            opened,
            level,
            self.lang,
            &self.media.thumbnail.name,
        );
        let seed = format!("alert:{}:{}:{}", self.dest, kind.name(), self.now);
        match self
            .board
            .board_create(self.channel, &body.to_string(), &seed)
            .await
        {
            Ok(id) => Some(id),
            Err((_, why)) => {
                log::warn("ops alert not posted", &[("error", &why)]);
                None
            }
        }
    }

    /// A job routed here that failed twice in a row opens its alert; one that works again
    /// resolves it.
    async fn jobs(&self, state: &mut State, jobs: &[JobView], muted: Option<i64>) {
        for j in jobs
            .iter()
            .filter(|j| j.destinations.iter().any(|d| d == self.dest))
        {
            let key = format!("job:{}", j.name);
            if j.error_streak >= JOB_FAILURES {
                let r = Recent {
                    at_ms: self.now,
                    kind: "job.failed".into(),
                    job: j.name.clone(),
                    fields: None,
                    text: String::new(),
                };
                let title = render::line(&r, self.lang);
                let detail = render::job_detail(j.error_streak, j.last_error.as_deref(), self.lang);
                self.open(state, &key, AlertKind::Jobs, &title, &detail, muted)
                    .await;
            } else if j.error_streak == 0 {
                self.close(state, &key).await;
            }
        }
        let gone: Vec<String> = state
            .alerts
            .keys()
            .filter(|k| {
                k.strip_prefix("job:")
                    .is_some_and(|name| !jobs.iter().any(|j| j.name == name))
            })
            .cloned()
            .collect();
        for key in gone {
            self.close(state, &key).await;
        }
    }
}

async fn muted_until(store: &Store, now: i64) -> Option<i64> {
    match docs::get::<Mute>(store, STATE, MUTE_ID).await {
        Ok(Some((m, _))) => m.until_ms.filter(|u| *u > now),
        _ => None,
    }
}

/// The ops room's messenger on Discord: the panel (Components V2) and the alerts (embeds), the
/// images uploaded with a create or an edit that replaces them.
pub(super) struct Messages<'a> {
    pub(super) rest: Arc<Rest>,
    /// The update time put on the panel.
    pub(super) now: i64,
    /// The banner and thumbnail a message body refers to.
    pub(super) media: &'a Media,
}

impl Messages<'_> {
    fn body(&self, text: &str) -> Result<Value, String> {
        let mut body: Value =
            serde_json::from_str(text).map_err(|e| format!("not a message body: {e}"))?;
        render::stamp(&mut body, self.now);
        Ok(body)
    }

    /// The images `text` refers to, ready to upload.
    fn uploads(&self, text: &str) -> Vec<Upload<'_>> {
        let mut files = Vec::new();
        for image in [&self.media.banner, &self.media.thumbnail] {
            if text.contains(&format!("attachment://{}", image.name)) {
                files.push(Upload {
                    name: &image.name,
                    mime: image.mime,
                    bytes: &image.bytes,
                });
            }
        }
        files
    }
}

pub(super) fn channel_id(text: &str) -> Result<Snowflake, String> {
    Snowflake::parse(text).ok_or_else(|| format!("'{text}' is not a Discord ID"))
}

/// A forbidden write does not identify a specific missing permission.
fn message_error(error: RestError, attached: bool, embedded: bool) -> String {
    if error.status != Some(403) {
        return error.why;
    }
    let mut permissions = vec![
        "View Channel",
        "Send Messages (Send Messages in Threads for a thread)",
    ];
    if attached {
        permissions.push("Attach Files");
    }
    if embedded {
        permissions.push("Embed Links");
    }
    format!(
        "{}; in Discord, check the Cataly bot's role and the destination channel's permission overrides \
         for {}; allow any that are missing",
        error.why,
        permissions.join(", ")
    )
}

impl Board for Messages<'_> {
    fn board_find<'a>(
        &'a self,
        channel: &'a str,
        before: Option<&'a str>,
    ) -> BoxFut<'a, Result<crate::lanes::board::Found, String>> {
        Box::pin(self.find_panel(channel, before))
    }
    fn board_create<'a>(
        &'a self,
        channel: &'a str,
        text: &'a str,
        seed: &'a str,
    ) -> BoxFut<'a, Result<String, (bool, String)>> {
        Box::pin(async move {
            let channel = channel_id(channel).map_err(|e| (false, e))?;
            let mut body = self.body(text).map_err(|e| (false, e))?;
            render::set(&mut body, "nonce", json!(nonce(&format!("ops:{seed}"), 0)));
            let files = self.uploads(text);
            let embedded = body.get("embeds").is_some();
            let created = self
                .rest
                .create_with(channel, body, &files)
                .await
                .map_err(|e| (e.uncertain, message_error(e, !files.is_empty(), embedded)))?;
            Ok(created.id.to_string())
        })
    }

    fn board_edit<'a>(
        &'a self,
        channel: &'a str,
        message: &'a str,
        text: &'a str,
        upload: bool,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let (channel, message) = (channel_id(channel)?, channel_id(message)?);
            let body = self.body(text)?;
            let embedded = body.get("embeds").is_some();
            if upload {
                // The edit's attachment list is the files uploaded with it: the old images go.
                let files = self.uploads(text);
                self.rest
                    .edit_with(channel, message, body, &files)
                    .await
                    .map_err(|e| message_error(e, !files.is_empty(), embedded))
            } else {
                // Without `attachments` the edit keeps the uploaded images.
                self.rest
                    .edit(channel, message, body)
                    .await
                    .map_err(|e| message_error(e, false, embedded))
            }
        })
    }

    fn board_pin<'a>(
        &'a self,
        channel: &'a str,
        message: &'a str,
    ) -> BoxFut<'a, Result<(), (bool, String)>> {
        Box::pin(async move {
            let channel = channel_id(channel).map_err(|e| (false, e))?;
            let message = channel_id(message).map_err(|e| (false, e))?;
            self.rest.pin(channel, message).await.map_err(|e| {
                // Missing Permissions (50013) or plain Forbidden.
                let refused = e.code == Some(50013) || e.status == Some(403);
                (refused, e.to_string())
            })
        })
    }

    fn board_is_pinned<'a>(
        &'a self,
        channel: &'a str,
        message: &'a str,
    ) -> BoxFut<'a, Option<bool>> {
        Box::pin(async move {
            let (Ok(channel), Ok(message)) = (channel_id(channel), channel_id(message)) else {
                return None;
            };
            let found = self.rest.message(channel, message).await.ok()?;
            found.get("pinned").and_then(Value::as_bool)
        })
    }
}

/// The panel task: a pass on every hand-off, every applied config (a room set up or changed is
/// shown at once) and every 30 s while configured. The first pass waits for the panel's people,
/// so that the first panel already shows the lead, the lanes and the workers.
pub(in crate::jobs) async fn run(ctx: Arc<Ctx>) -> Result<(), JobsError> {
    let mut shutdown = ctx.shutdown.clone();
    let mut config = ctx.config.clone();
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let configured = config.borrow_and_update().ops.destination.is_some();
        match ctx.people.get() {
            Some(people) => pass(&ctx, people).await,
            None => {
                #[cfg(debug_assertions)]
                ctx.ops.asked.notify_one();
            }
        }
        tokio::select! {
            () = ctx.ops.wake.notified() => {}
            () = tokio::time::sleep(EVERY), if configured => {}
            _ = config.changed() => {}
            _ = shutdown.changed() => {}
        }
    }
}

/// The ops room's destination and its Discord client, or why there is none.
async fn room(
    ctx: &Ctx,
    config: &Config,
    dest: &str,
) -> Result<Option<(Arc<Rest>, Snowflake)>, String> {
    let Some(Destination::Discord { channel }) = config.destination(dest) else {
        return Ok(None);
    };
    let rest = ctx.discord(config)?;
    let channel = rest.resolve(&channel).await?;
    Ok(Some((rest, channel)))
}

async fn pass(ctx: &Arc<Ctx>, people: &PeopleFn) {
    let config = ctx.config();
    let events = ctx.ops.drain();
    let Some(dest) = &config.ops.destination else {
        *ctx.ops.loaded() = None;
        return ctx.ops.trouble(None);
    };
    // Retire the old pair before waiting for Discord. A room lookup can fail
    // indefinitely; it must not pin up to 16 MiB of superseded artwork.
    ctx.ops
        .loaded()
        .take_if(|cached| !cached.stamp.matches_paths(&config.ops));
    Box::pin(active_panel(ctx, people, &config, dest, events)).await;
}

async fn active_panel(
    ctx: &Arc<Ctx>,
    people: &PeopleFn,
    config: &Config,
    dest: &str,
    events: VecDeque<Option<Recent>>,
) {
    let (rest, channel) = match room(ctx, config, dest).await {
        Ok(Some(r)) => r,
        unavailable => return ctx.ops.trouble(unavailable.err()),
    };
    ctx.ops.trouble(None);
    let now = now_ms();
    let jobs = match (Jobs {
        ctx: Arc::clone(ctx),
    })
    .list()
    .await
    {
        Ok(j) => j,
        Err(e) => {
            log::warn("ops panel: jobs unreadable", &[("error", &e)]);
            Vec::new()
        }
    };
    let media = ctx.ops.media(&config.ops).await;
    let force = ctx.ops.refresh.swap(false, Ordering::SeqCst);
    let panel = gather(ctx, config, &jobs, people, &media, force).await;
    let board = Messages {
        rest,
        now,
        media: &media,
    };
    let channel = channel.to_string();
    let turn = Turn {
        store: &ctx.store,
        board: &board,
        settings: &config.ops,
        lang: config.hub.language,
        dest,
        channel: &channel,
        now,
        version: env!("CARGO_PKG_VERSION"),
        pin: &ctx.ops.pin,
        media: &media,
    };
    turn.run(panel, events, &jobs, force).await;
}

/// The panel's facts: the host, usage, people, unanswered messages, and jobs. The host is
/// numbers only: the health job tells when it is low. Usage is read again once the cached answer
/// is five minutes old, or fifteen while the hub rests and the owner did not ask for a `refresh`.
async fn gather(
    ctx: &Ctx,
    config: &Config,
    jobs: &[JobView],
    people: &PeopleFn,
    media: &Media,
    refresh: bool,
) -> Panel {
    let limits = config
        .jobs
        .values()
        .find_map(|j| match &j.work {
            Work::Owner(Owner::Pressure(p)) => Some(p.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let sample = pressure::sample(&pressure::disk_path(&limits)).await;
    let people = people().await;
    let voice = match ctx.ops.voice.get() {
        Some(f) => f().await,
        None => None,
    };
    let host = Host {
        load: sample.load_percent,
        cpu_busy_percent: sample.cpu_busy_percent,
        memory_free: sample.memory_free_percent,
        disk_free_gb: sample.disk_free_gb,
        sessions: people.models.len(),
    };
    let max_age_ms = crate::omp::usage::periodic_age_ms(
        crate::omp::usage::CACHE_MS,
        !refresh && people.resting(),
    );
    let read = ctx
        .omp
        .usage
        .read_within(ctx.omp.path().as_deref(), Some(max_age_ms))
        .await;
    let stale_usage_ms = read
        .error
        .as_ref()
        .and(read.snapshot.as_ref())
        .map(|s| s.fetched_ms);
    let limits = read
        .snapshot
        .map(|s| worst_per_account(&s.usage, &config.ops.accounts));
    let unanswered = match ctx.store.read(Reads::owed_reply_count).await {
        Ok(count) => Some(count),
        Err(e) => {
            log::warn(
                "ops panel: unanswered messages unreadable",
                &[("error", &e)],
            );
            None
        }
    };
    let issues = jobs
        .iter()
        .filter(|j| j.error_streak > 0 || j.needs_ack)
        .map(|j| Issue {
            job: j.name.clone(),
            failures: j.error_streak,
            needs_ack: j.needs_ack,
        })
        .collect();
    Panel {
        banner: media.banner.name.clone(),
        host,
        limits,
        stale_usage_ms,
        people,
        unanswered,
        voice,
        jobs: jobs.len(),
        issues,
        recent: Vec::new(),
        muted_until_ms: None,
        mute_minutes: config.ops.mute.as_secs() / 60,
        pin_refused: false,
    }
}

fn limit_of(l: &crate::omp::usage::Limit, names: &AccountNames) -> Limit {
    Limit {
        provider: l.provider.clone(),
        account: names.of(l).map(str::to_string),
        label: l.label.clone(),
        percent: l.used_percent,
        reset_ms: l.reset_ms,
    }
}

/// Every limit of a usage answer, each with its account's name where its provider has several.
fn limits_of(usage: &Usage, aliases: &BTreeMap<String, String>) -> Vec<Limit> {
    let names = usage.account_names(aliases);
    usage.limits.iter().map(|l| limit_of(l, &names)).collect()
}

/// One line per account, in OMP's order: its most used limit. A provider with one account keeps
/// one line, shown by the provider's name alone; a named account that reports no limit shows with
/// an unknown share, so each of several accounts has its line.
fn worst_per_account(usage: &Usage, aliases: &BTreeMap<String, String>) -> Vec<Limit> {
    let names = usage.account_names(aliases);
    let used = |l: &&crate::omp::usage::Limit| l.used_percent.unwrap_or(-1.0);
    usage
        .accounts
        .iter()
        .filter_map(|a| {
            let worst = usage
                .limits
                .iter()
                .filter(|l| l.provider == a.provider && l.account == a.ordinal)
                .reduce(|w, l| if used(&w) < used(&l) { l } else { w });
            match (worst, names.of_account(a)) {
                (Some(l), _) => Some(limit_of(l, &names)),
                (None, Some(name)) => Some(Limit {
                    provider: a.provider.clone(),
                    account: Some(name.to_string()),
                    label: String::new(),
                    percent: None,
                    reset_ms: None,
                }),
                (None, None) => None,
            }
        })
        .collect()
}

impl Jobs {
    /// Prompts the panel task to gather the current state.
    pub(crate) fn wake_ops_panel(&self) {
        self.ctx.ops.wake.notify_one();
    }

    /// Answers a panel action after the relay checked the owner and the watch picker's guild.
    pub(crate) async fn ops_press(&self, action: PanelAction<'_>, channel: Snowflake) -> Value {
        let ctx = &self.ctx;
        let config = ctx.config();
        let lang = config.hub.language;
        let t = |ko: &str, en: &str| match lang {
            Language::Korean => ko.to_string(),
            Language::English => en.to_string(),
        };
        match action {
            PanelAction::Refresh => match self.request_refresh(channel).await {
                Some(wait) => render::private(&match lang {
                    Language::Korean => {
                        format!("⏳ 방금 갱신했어요. {wait}초 뒤에 다시 눌러 주세요.")
                    }
                    Language::English => {
                        format!("⏳ Just updated. Press again in {wait} s.")
                    }
                }),
                None => json!({ "type": 6 }),
            },
            PanelAction::Usage => {
                let snapshot = ctx.omp.usage.last();
                let limits: Option<Vec<Limit>> = snapshot
                    .as_ref()
                    .map(|s| limits_of(&s.usage, &config.ops.accounts));
                render::usage_table(limits.as_deref(), snapshot.map(|s| s.fetched_ms), lang)
            }
            PanelAction::Mute => {
                let muted = muted_until(&ctx.store, now_ms()).await.is_some();
                self.set_alerts(muted).await
            }
            PanelAction::Watch => render::watch_picker(&config.discord.channels, lang),
            PanelAction::Workers => {
                let workers = self.workers().await;
                if workers.is_empty() {
                    // Discord refuses a select without options.
                    return render::private(&t(
                        "설정된 워커가 없어요.",
                        "No workers are configured.",
                    ));
                }
                render::worker_picker(&workers, lang)
            }
            PanelAction::Worker(Some(name)) => self.worker_details(name).await,
            PanelAction::Worker(None) => {
                render::private(&t("고른 워커가 없어요.", "No worker was chosen."))
            }
            PanelAction::Unknown => {
                render::private(&t("알 수 없는 버튼이에요.", "Unknown button."))
            }
        }
    }

    /// Asks for a new panel in `channel`, or returns the seconds until it may be drawn again.
    async fn request_refresh(&self, channel: Snowflake) -> Option<i64> {
        let ctx = &self.ctx;
        let at = docs::get::<Post>(&ctx.store, BOARD, &panel_key(channel))
            .await
            .ok()
            .flatten()
            .map_or(0, |(p, _)| p.at_ms);
        let wait = (at + EVERY_MS - now_ms()).div_euclid(1000);
        if wait > 0 {
            return Some(wait);
        }
        ctx.ops.refresh.store(true, Ordering::SeqCst);
        ctx.ops.wake.notify_one();
        None
    }

    /// Refreshes the panel for a command, which may come from another channel than the panel's.
    pub(crate) async fn refresh_panel(&self) -> Value {
        let config = self.ctx.config();
        let lang = config.hub.language;
        let dest = config.ops.destination.as_deref().unwrap_or_default();
        let text = match room(&self.ctx, &config, dest).await {
            Ok(Some((_, channel))) => match (self.request_refresh(channel).await, lang) {
                (None, Language::Korean) => "🔄 상황판을 갱신할게요.".into(),
                (None, Language::English) => "🔄 Refreshing the panel.".into(),
                (Some(wait), Language::Korean) => {
                    format!("⏳ 방금 갱신했어요. {wait}초 뒤에 다시 시도해 주세요.")
                }
                (Some(wait), Language::English) => {
                    format!("⏳ Just updated. Try again in {wait} s.")
                }
            },
            unavailable => {
                if let Err(e) = unavailable {
                    log::warn("ops panel refresh: channel unavailable", &[("error", &e)]);
                }
                match lang {
                    Language::Korean => "상황판 채널을 확인하지 못했어요.".into(),
                    Language::English => "Could not find the panel's channel.".into(),
                }
            }
        };
        render::private(&text)
    }

    /// Turns alerts on, or off for `[ops] mute` from now.
    pub(crate) async fn set_alerts(&self, on: bool) -> Value {
        let ctx = &self.ctx;
        let config = ctx.config();
        let lang = config.hub.language;
        let until =
            (!on).then(|| now_ms() + i64::try_from(config.ops.mute.as_millis()).unwrap_or(HOUR_MS));
        if let Err(e) = docs::put(&ctx.store, STATE, MUTE_ID, &Mute { until_ms: until }, None).await
        {
            log::warn("ops mute not saved", &[("error", &e)]);
            return render::private(match lang {
                Language::Korean => "저장하지 못했어요.",
                Language::English => "Could not save that.",
            });
        }
        ctx.ops.refresh.store(true, Ordering::SeqCst);
        ctx.ops.wake.notify_one();
        render::private(&match (lang, until) {
            (Language::Korean, None) => "🔔 알림을 다시 켰어요.".into(),
            (Language::English, None) => "🔔 Alerts are on again.".into(),
            (Language::Korean, Some(u)) => format!(
                "🔕 {} 동안 알림을 끌게요 ({}까지). 상황판은 계속 갱신돼요.",
                render::minutes_words(config.ops.mute.as_secs() / 60, lang),
                render::when(u, 't')
            ),
            (Language::English, Some(u)) => format!(
                "🔕 Alerts muted for {} (until {}). The panel keeps updating.",
                render::minutes_words(config.ops.mute.as_secs() / 60, lang),
                render::when(u, 't')
            ),
        })
    }

    /// Every worker as the panel shows it, from the hub's own state.
    async fn workers(&self) -> Vec<WorkerLine> {
        match self.ctx.people.get() {
            Some(people) => people().await.workers,
            None => Vec::new(),
        }
    }

    /// One worker's details, by its name in the config, from what the hub knows now; the press also
    /// starts its light check, and the panel is drawn again once that ends.
    async fn worker_details(&self, name: &str) -> Value {
        let lang = self.ctx.config().hub.language;
        match self.workers().await.iter().find(|w| w.view.name == name) {
            Some(w) => render::worker_details(w, lang, self.check_worker(name)),
            None => render::private(match lang {
                Language::Korean => "그 워커는 이제 설정에 없어요.",
                Language::English => "That worker is no longer configured.",
            }),
        }
    }

    /// Starts `name`'s light check for the owner's press; whether one started.
    fn check_worker(&self, name: &str) -> bool {
        let Some(check) = crate::worker::link::registry().and_then(|w| w.check_now(name)) else {
            return false;
        };
        let ctx = Arc::clone(&self.ctx);
        crate::sys::spawn_detached(async move {
            let _ = check.await;
            ctx.ops.wake.notify_one();
        });
        true
    }

    /// The owner submitted the watched-channel picker (the caller checked the owner and the
    /// server). Each newly picked channel must first be readable by the bot; then the config file
    /// as it is now gets the chosen channels, then those the picker could not show, and a home
    /// that is still watched; the result is checked as
    /// `cataly config check` does and applied as `cataly config reload` does. A refused check or
    /// an invalid result writes nothing.
    pub(crate) async fn watch_channels(
        &self,
        values: &[String],
        authorized: impl Fn() -> bool,
    ) -> Value {
        let config = self.ctx.config();
        let lang = config.hub.language;
        let chosen: Vec<Snowflake> = values.iter().filter_map(|v| Snowflake::parse(v)).collect();
        if chosen.is_empty() {
            let why = match lang {
                Language::Korean => "고른 채널이 없어요.",
                Language::English => "no channel was chosen.",
            };
            return render::watch_failed(why, lang);
        }
        let fresh: Vec<Snowflake> = chosen
            .iter()
            .filter(|c| !config.discord.channels.contains(c))
            .copied()
            .collect();
        if let Err(why) = self.readable(&config, &fresh).await {
            log::info("watched channels refused", &[("error", &why)]);
            return render::watch_failed(&why, lang);
        }
        let Ok(_edit) = self.ctx.config_edit.try_lock() else {
            let why = match lang {
                Language::Korean => "다른 설정을 변경하는 중이에요. 감시 채널을 다시 열어 주세요.",
                Language::English => {
                    "a config change is in progress. Reopen Watched channels and try again."
                }
            };
            return render::watch_failed(why, lang);
        };
        // The source room or owner may have changed while Discord checked readability.
        if !authorized() {
            return render::private(watch_refusal(lang));
        }
        let mut applied = Picked::default();
        let written = file::edit(&self.ctx.config_file, "", |text| {
            let now = crate::config::parse(text)
                .map_err(|e| {
                    format!(
                        "the config file is not valid now: {}",
                        crate::config::describe(&e)
                    )
                })?
                .discord;
            let pick = picked(&now, &chosen);
            let text = file::watched_channels(text, &pick.channels, pick.home)?;
            applied = pick;
            Ok(text)
        });
        if let Err(e) = written {
            log::warn("watched channels not written", &[("error", &e)]);
            return render::watch_failed(&e, lang);
        }
        match self.reload().await {
            Ok(_) => render::watching(&applied.channels, applied.kept, lang),
            Err(e) => render::watch_failed(&e, lang),
        }
    }
}

/// The config after the picker.
#[derive(Debug, Default, PartialEq, Eq)]
struct Picked {
    /// The chosen channels, then those the picker could not show.
    channels: Vec<Snowflake>,
    /// The home to write; `None` leaves it.
    home: Option<Snowflake>,
    /// How many channels the picker could not show were kept.
    kept: usize,
}

/// The watched list after the picker. Channels the picker could not show come after the chosen
/// ones. The home stays while it is watched; else, or when it was unset and several channels are
/// now watched, it becomes the current home if still watched, else the first chosen channel.
fn picked(now: &DiscordSettings, chosen: &[Snowflake]) -> Picked {
    let mut channels: Vec<Snowflake> = Vec::with_capacity(chosen.len() + now.channels.len());
    for c in chosen {
        if !channels.contains(c) {
            channels.push(*c);
        }
    }
    let mut kept = 0;
    for c in now.channels.iter().skip(render::PICKER_MAX) {
        if !channels.contains(c) {
            channels.push(*c);
            kept += 1;
        }
    }
    let first = channels.first().copied();
    let home = match now.home {
        Some(h) if channels.contains(&h) => None,
        Some(_) => first,
        None if channels.len() > 1 => now.home().filter(|h| channels.contains(h)).or(first),
        None => None,
    };
    Picked {
        channels,
        home,
        kept,
    }
}

/// The refusal of a watched-channel change by anyone but the owner, or from another server.
pub(crate) fn watch_refusal(lang: Language) -> &'static str {
    match lang {
        Language::Korean => "감시 채널은 소유자만 바꿀 수 있어요.",
        Language::English => "Only the owner may change the watched channels.",
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
