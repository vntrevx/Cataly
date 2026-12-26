//! The Discord Gateway connection (DISC-IN req. 16-23; DISC-OUT req. 84): API v10 with JSON, HELLO
//! within 10 s, identify or resume, READY or RESUMED within 20 s of HELLO, a jittered heartbeat with
//! reconnect on a missed ACK, op 1, 7 and 9, the close-code table, bounded frames (1 MiB) and writes
//! (3 s), the resume URL check, and reconnect backoff (1 s doubling to 30 s, reset after 60 s of a
//! good connection, no identify sooner than 6 s after the last). One connection carries messages,
//! thread changes, button presses and presence. Dispatches go to a [`Handler`], which persists an
//! owner message before the next frame is read; heartbeats never wait for delivery work.

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message;
use twilight_model::gateway::event::EventType;
use twilight_model::gateway::payload::incoming::Hello;
use twilight_model::gateway::payload::outgoing::{
    Heartbeat, Identify, Resume, UpdatePresence, UpdateVoiceState,
    identify::{IdentifyInfo, IdentifyProperties},
    update_presence::UpdatePresencePayload,
};
use twilight_model::gateway::presence::{Activity, ActivityType, MinimalActivity, Status};
use twilight_model::gateway::{Capabilities, CloseCode, Intents, OpCode, ShardId};

use crate::relay::http::{self, Base, WebSocket as Socket};
use crate::sys::backoff::Backoff;

/// Largest incoming frame (DISC-IN req. 17).
const FRAME_MAX: usize = 1024 * 1024;
const CONNECT: Duration = Duration::from_secs(10);
const HELLO: Duration = Duration::from_secs(10);
const HANDSHAKE: Duration = Duration::from_secs(20);
const WRITE: Duration = Duration::from_secs(3);
const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A connection up this long resets the backoff (DISC-IN req. 21).
const STABLE: Duration = Duration::from_secs(60);
/// No identify sooner than this after the previous one.
const IDENTIFY_GAP: Duration = Duration::from_secs(6);
/// Close 4008 (rate limited) waits at least this long.
const RATE_LIMITED: Duration = Duration::from_secs(60);

/// Intents: guild messages, direct messages, message content, and guilds when threads are followed;
/// voice adds guilds and voice states (VOICE req. 51).
pub(crate) fn intents(follow_threads: bool, voice: bool) -> Intents {
    let mut intents = Intents::GUILD_MESSAGES | Intents::DIRECT_MESSAGES | Intents::MESSAGE_CONTENT;
    intents.set(Intents::GUILDS, follow_threads || voice);
    intents.set(Intents::GUILD_VOICE_STATES, voice);
    intents
}

/// Frames other parts of the hub send on the connection (voice's op 4), sent only once READY or
/// RESUMED arrived; one connection holds the receiver at a time.
pub(crate) type Ops = std::sync::Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<QueuedOp>>>;

pub(crate) struct QueuedOp {
    frame: UpdateVoiceState,
    /// Only subscription joins carry revocation; leaves must survive teardown.
    revoked: Option<futures_util::future::BoxFuture<'static, ()>>,
}

#[cfg(any(feature = "voice", test))]
impl QueuedOp {
    pub(crate) fn voice(
        guild: u64,
        channel: Option<u64>,
        revoked: Option<futures_util::future::BoxFuture<'static, ()>>,
    ) -> Result<Self, String> {
        use twilight_model::id::{
            Id,
            marker::{ChannelMarker, GuildMarker},
        };
        let guild = Id::<GuildMarker>::new_checked(guild).ok_or("invalid voice guild ID")?;
        let channel = channel
            .map(|id| Id::<ChannelMarker>::new_checked(id).ok_or("invalid voice channel ID"))
            .transpose()?;
        Ok(Self {
            frame: UpdateVoiceState::new(guild, channel, false, false),
            revoked,
        })
    }
}

fn gateway_endpoint(url: &Base) -> String {
    let scheme = if url.is_tls() { "wss" } else { "ws" };
    format!(
        "{scheme}://{}{}/?v=10&encoding=json",
        url.authority(),
        url.path()
    )
}

fn resume_url(first: &Base, offered: &str) -> Option<Base> {
    Base::service_socket(offered, "discord.gg", first.is_loopback())
}

/// How one connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum End {
    /// Op 7 requests an immediate reconnect, not a transport failure.
    Reconnect,
    /// Resume when a session is known (socket error, missed ACK, other closes).
    Resume(String),
    /// Forget the session and identify again.
    Identify(String),
    /// Op 9: wait a random 1 to 5 s, then resume (`true`) or identify.
    Invalid(bool),
    /// Close 4008: wait at least 60 s.
    RateLimited,
    /// Stop intake.
    Fatal(String),
    /// The hub is stopping.
    Shutdown,
}

/// The classification of a close frame (DISC-IN req. 20).
pub(crate) fn close_end(code: u16) -> End {
    match CloseCode::try_from(code) {
        Ok(c) if !c.can_reconnect() => {
            let help = match c {
                CloseCode::DisallowedIntents => {
                    ": enable Message Content Intent in the Developer Portal"
                }
                CloseCode::AuthenticationFailed => ": the bot token was refused",
                _ => "",
            };
            End::Fatal(format!("{c} ({code}){help}"))
        }
        Ok(CloseCode::RateLimited) => End::RateLimited,
        Ok(
            CloseCode::NotAuthenticated
            | CloseCode::AlreadyAuthenticated
            | CloseCode::InvalidSequence
            | CloseCode::SessionTimedOut,
        ) => End::Identify(format!("closed with {code}")),
        _ if matches!(code, 1000 | 1001) => End::Identify(format!("closed with {code}")),
        _ => End::Resume(format!("closed with {code}")),
    }
}

/// What the connection reports to its owner.
pub(crate) trait Handler: Send + Sync + 'static {
    /// READY (`resumed` false) or RESUMED: a catch-up read is owed now (DISC-IN req. 23).
    fn established(&self, resumed: bool) -> impl Future<Output = ()> + Send;
    /// One dispatch after READY or during a resume replay; `read_at` is when its frame was read.
    fn dispatch(
        &self,
        kind: &str,
        data: Value,
        read_at: std::time::Instant,
    ) -> impl Future<Output = ()> + Send;
    /// The connection went down (`Some` reason) or came up (`None`).
    fn link(&self, down: Option<&str>);
    /// A heartbeat went out (`answered` false) or its ACK came in: between the two the connection
    /// may be dead without the socket showing it.
    fn pulse(&self, _answered: bool) {}
}

/// The known session for a resume.
struct Session {
    url: Base,
    id: String,
    seq: u64,
}

// Read top-level keys only. Twilight's substring scanner can pick up nested `op`, `s`
// or `t` before the envelope; dispatch data must survive unchanged for durable admission.
#[derive(Deserialize)]
struct Frame<T = Value> {
    op: u8,
    s: Option<u64>,
    t: Option<String>,
    d: Option<T>,
}

/// The Gateway client of one bot.
pub(crate) struct Gateway {
    pub(crate) url: Base,
    pub(crate) token: String,
    pub(crate) intents: Intents,
    pub(crate) ops: Option<Ops>,
    /// The presence to show as it changes (`[discord] presence = "auto"`); `None` shows
    /// [`presence`] always.
    pub(crate) presence: Option<watch::Receiver<UpdatePresence>>,
    /// The least time between two presences one connection shows ([`PRESENCE_GAP`]).
    pub(crate) presence_gap: Duration,
}

/// Discord takes few presence updates: a connection shows at most one per this long, the newest.
pub(crate) const PRESENCE_GAP: Duration = Duration::from_secs(15);

impl Gateway {
    /// Runs until a fatal close or shutdown; returns the fatal reason (`None` on shutdown).
    pub(crate) async fn run<H: Handler>(
        &self,
        handler: &H,
        mut shutdown: watch::Receiver<bool>,
    ) -> Option<String> {
        let mut session: Option<Session> = None;
        let mut backoff = Backoff::new(BACKOFF_FIRST, BACKOFF_MAX);
        let mut last_identify: Option<Instant> = None;
        loop {
            if *shutdown.borrow() {
                return None;
            }
            if session.is_none()
                && let Some(at) = last_identify
            {
                sleep_until(at + IDENTIFY_GAP).await;
            }
            if session.is_none() {
                last_identify = Some(Instant::now());
            }
            let started = Instant::now();
            let end = tokio::select! {
                end = self.connect(handler, &mut session) => end,
                _ = shutdown.changed() => End::Shutdown,
            };
            let why = format!("{end:?}");
            handler.link(Some(&why));
            backoff.reset_after(started.elapsed(), STABLE);
            let wait = match end {
                End::Shutdown => return None,
                End::Fatal(reason) => return Some(reason),
                End::Reconnect => continue,
                End::Resume(reason) => {
                    crate::log::info("Gateway reconnecting", &[("reason", &reason)]);
                    backoff.next_delay()
                }
                End::Identify(reason) => {
                    crate::log::info("Gateway identifying again", &[("reason", &reason)]);
                    session = None;
                    backoff.next_delay()
                }
                End::Invalid(resumable) => {
                    if !resumable {
                        session = None;
                    }
                    Duration::from_secs_f64(1.0 + 4.0 * crate::sys::random_fraction())
                }
                End::RateLimited => RATE_LIMITED,
            };
            tokio::select! {
                () = sleep(wait) => {}
                _ = shutdown.changed() => return None,
            }
        }
    }

    async fn open(url: &Base) -> Result<Socket, String> {
        http::websocket(url, &gateway_endpoint(url), FRAME_MAX).await
    }

    /// Reads HELLO and sends identify (showing the newest `presence`, read once HELLO came, and
    /// kept in `shown`) or resume; the heartbeat interval, or how the connection ended.
    async fn greet(
        &self,
        ws: &mut Socket,
        session: Option<&Session>,
        presence: Option<&mut watch::Receiver<UpdatePresence>>,
        shown: &mut Option<UpdatePresencePayload>,
    ) -> Result<Duration, End> {
        let interval = match timeout(HELLO, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str::<Frame<Hello>>(&text)
                .ok()
                .filter(|f| OpCode::from(f.op) == Some(OpCode::Hello))
                .and_then(|frame| frame.d)
                .map(|hello| hello.heartbeat_interval),
            Ok(Some(Ok(Message::Close(Some(close))))) => {
                return Err(close_end(u16::from(close.code)));
            }
            Err(_) => return Err(End::Resume("no HELLO within 10 s".into())),
            _ => None,
        };
        let Some(interval) = interval.filter(|ms| (100..=120_000).contains(ms)) else {
            return Err(End::Resume("bad HELLO".into()));
        };
        if let Some(s) = session {
            send(ws, &Resume::new(s.seq, &s.id, &self.token))
                .await
                .map_err(End::Resume)?;
        } else {
            let identify = Identify::new(IdentifyInfo {
                capabilities: Capabilities::empty(),
                compress: false,
                intents: self.intents,
                large_threshold: 50,
                presence: Some(newest(presence).d),
                properties: IdentifyProperties::new("cataly", "cataly", std::env::consts::OS),
                shard: Some(ShardId::ONE),
                token: self.token.clone(),
            });
            send(ws, &identify).await.map_err(End::Resume)?;
            *shown = identify.d.presence;
        }
        Ok(Duration::from_millis(interval))
    }

    /// The session READY names, with its resume URL checked (DISC-IN req. 19).
    fn ready(&self, data: Value, seq: u64) -> Result<Session, End> {
        // Only these fields belong to session recovery; don't parse the guilds or user again.
        #[derive(Deserialize)]
        struct Ready {
            session_id: String,
            resume_gateway_url: Option<String>,
        }
        let ready = Ready::deserialize(data)
            .map_err(|_| End::Identify("READY without a session".into()))?;
        let url = ready
            .resume_gateway_url
            .as_deref()
            .and_then(|url| resume_url(&self.url, url))
            .ok_or_else(|| End::Identify("refused resume URL".into()))?;
        Ok(Session {
            url,
            id: ready.session_id,
            seq,
        })
    }

    /// One connection: returns how it ended.
    #[allow(clippy::too_many_lines)]
    async fn connect<H: Handler>(&self, handler: &H, session: &mut Option<Session>) -> End {
        let url = session.as_ref().map_or(&self.url, |s| &s.url);
        let mut ws = match timeout(CONNECT, Self::open(url)).await {
            Ok(Ok(ws)) => ws,
            Ok(Err(e)) => return End::Resume(e),
            Err(_) => return End::Resume("connect timed out".into()),
        };
        // Each presence shown is the newest, read from this connection's receiver so a change is
        // never lost between reading it and marking it seen; a change within the gap after the
        // last one shown waits for the gap's end, and then the newest goes.
        // A presence equal to the one shown last is not sent again.
        let mut presence = self.presence.clone();
        let mut owed = None;
        let mut shown_value = None;
        let interval = match self
            .greet(
                &mut ws,
                session.as_ref(),
                presence.as_mut(),
                &mut shown_value,
            )
            .await
        {
            Ok(interval) => interval,
            Err(end) => return end,
        };
        // The gap counts from the identify just sent (a resume shows its presence at RESUMED).
        let mut shown = Instant::now();
        let resuming = session.is_some();
        let mut next_beat = Instant::now() + interval.mul_f64(crate::sys::random_fraction());
        let mut awaiting_ack = false;
        let handshake = Instant::now() + HANDSHAKE;
        let mut ready = false;
        // Another connection still holding the receiver means it has not wound down yet; this one
        // then sends nothing on its behalf.
        let mut ops = self
            .ops
            .as_ref()
            .and_then(|o| std::sync::Arc::clone(o).try_lock_owned().ok());
        loop {
            tokio::select! {
                () = sleep_until(handshake), if !ready => {
                    return End::Resume("no READY or RESUMED within 20 s".into());
                }
                changed = presence_changed(presence.as_mut(), owed), if ready => {
                    if !changed {
                        presence = None;
                        continue;
                    }
                    if shown.elapsed() < self.presence_gap {
                        owed = Some(shown + self.presence_gap);
                        continue;
                    }
                    owed = None;
                    let now = newest(presence.as_mut());
                    if Some(&now.d) != shown_value.as_ref() {
                        if let Err(e) = send(&mut ws, &now).await {
                            return End::Resume(e);
                        }
                        shown_value = Some(now.d);
                        shown = Instant::now();
                    }
                }
                op = next_op(ops.as_deref_mut()), if ready => {
                    let Some(mut op) = op else {
                        ops = None;
                        continue;
                    };
                    if let Some(revoked) = &mut op.revoked {
                        if futures_util::FutureExt::now_or_never(&mut *revoked).is_some() {
                            continue;
                        }
                        tokio::select! {
                            biased;
                            () = revoked => {
                                // A cancelled sink write may have buffered a join. Drop this
                                // socket rather than flushing that frame during another send.
                                return End::Resume("voice join revoked during send".into());
                            }
                            result = send(&mut ws, &op.frame) => {
                                if let Err(e) = result { return End::Resume(e); }
                            }
                        }
                    } else if let Err(e) = send(&mut ws, &op.frame).await {
                        return End::Resume(e);
                    }
                }
                () = sleep_until(next_beat) => {
                    if awaiting_ack {
                        return End::Resume("heartbeat ACK missed".into());
                    }
                    let seq = session.as_ref().map(|s| s.seq);
                    if let Err(e) = send(&mut ws, &Heartbeat::new(seq)).await {
                        return End::Resume(e);
                    }
                    awaiting_ack = true;
                    handler.pulse(false);
                    next_beat = Instant::now() + interval;
                }
                incoming = ws.next() => {
                    let read_at = std::time::Instant::now();
                    let text = match incoming {
                        None => return End::Resume("the Gateway closed the socket".into()),
                        Some(Err(e)) => return End::Resume(format!("socket error: {e}")),
                        Some(Ok(Message::Close(Some(close)))) => return close_end(u16::from(close.code)),
                        Some(Ok(Message::Close(None))) => return End::Resume("closed".into()),
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(_)) => continue,
                    };
                    let Ok(frame) = serde_json::from_str::<Frame>(text.as_str()) else {
                        return End::Resume("unreadable frame".into());
                    };
                    match OpCode::from(frame.op) {
                        Some(OpCode::Dispatch) => {
                            if let (Some(s), Some(seq)) = (session.as_mut(), frame.s) {
                                s.seq = s.seq.max(seq);
                            }
                            let Some(kind) = frame.t.as_deref() else { continue };
                            let data = frame.d.unwrap_or_default();
                            match EventType::try_from(kind) {
                                Ok(EventType::Ready) => {
                                    match self.ready(data, frame.s.unwrap_or_default()) {
                                        Ok(s) => *session = Some(s),
                                        Err(end) => return end,
                                    }
                                    ready = true;
                                    handler.link(None);
                                    handler.established(false).await;
                                }
                                Ok(EventType::Resumed) => {
                                    ready = true;
                                    handler.link(None);
                                    // Presence is sent again after a resume (DISC-OUT req. 84), the
                                    // newest; a change owed till now goes with it.
                                    owed = None;
                                    let now = newest(presence.as_mut());
                                    if let Err(e) = send(&mut ws, &now).await {
                                        return End::Resume(e);
                                    }
                                    shown_value = Some(now.d);
                                    shown = Instant::now();
                                    handler.established(true).await;
                                }
                                _ if ready || resuming => {
                                    handler.dispatch(kind, data, read_at).await;
                                }
                                _ => {}
                            }
                        }
                        Some(OpCode::Heartbeat) => {
                            let seq = session.as_ref().map(|s| s.seq);
                            if let Err(e) = send(&mut ws, &Heartbeat::new(seq)).await {
                                return End::Resume(e);
                            }
                            awaiting_ack = true;
                            handler.pulse(false);
                        }
                        Some(OpCode::Reconnect) => return End::Reconnect,
                        Some(OpCode::InvalidSession) => return End::Invalid(frame.d == Some(Value::Bool(true))),
                        Some(OpCode::HeartbeatAck) => {
                            awaiting_ack = false;
                            handler.pulse(true);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

fn presence() -> UpdatePresence {
    // Clearing custom status uses an empty activity list, which UpdatePresence::new rejects.
    UpdatePresence {
        op: OpCode::PresenceUpdate,
        d: UpdatePresencePayload {
            status: Status::Online,
            activities: Vec::new(),
            since: None,
            afk: false,
        },
    }
}

/// The presence that shows Cataly's state (`[discord] presence = "auto"`): online while it runs,
/// idle while it starts, recovers or sleeps, do not disturb while it is held, stopped or failed,
/// with its state in the panel's words as the custom status.
pub(crate) fn presence_of(
    state: crate::jobs::ops::status::LeadState,
    lang: crate::config::Language,
) -> UpdatePresence {
    use crate::jobs::ops::status::LeadState;
    let mut update = presence();
    update.d.status = match state {
        LeadState::Off => return update,
        LeadState::Working | LeadState::Idle | LeadState::Blocked => Status::Online,
        LeadState::Starting | LeadState::Recovering | LeadState::Asleep => Status::Idle,
        LeadState::Error | LeadState::Stopped | LeadState::Held => Status::DoNotDisturb,
    };
    let activity = MinimalActivity {
        kind: ActivityType::Custom,
        name: "Custom Status".into(),
        url: None,
    };
    update.d.activities.push(Activity {
        state: Some(format!("Cataly: {}", state.word(lang))),
        ..Activity::from(activity)
    });
    update
}

/// The newest presence to show, marked seen; [`presence`] without a followed one.
fn newest(followed: Option<&mut watch::Receiver<UpdatePresence>>) -> UpdatePresence {
    followed.map_or_else(presence, |p| p.borrow_and_update().clone())
}

/// A change owed until the gap ends survives cancellation by other Gateway events.
/// Only [`newest`] reads the value, so changes during the gap coalesce.
async fn presence_changed(
    followed: Option<&mut watch::Receiver<UpdatePresence>>,
    owed: Option<Instant>,
) -> bool {
    if let Some(deadline) = owed {
        sleep_until(deadline).await;
        return true;
    }
    match followed {
        Some(p) => p.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// The next queued op, or never when there is no queue.
async fn next_op(ops: Option<&mut tokio::sync::mpsc::Receiver<QueuedOp>>) -> Option<QueuedOp> {
    match ops {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn send(ws: &mut Socket, value: &impl serde::Serialize) -> Result<(), String> {
    let text = serde_json::to_string(value).map_err(|e| format!("invalid Gateway payload: {e}"))?;
    match timeout(WRITE, ws.send(Message::text(text))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(format!("write failed: {e}")),
        Err(_) => Err("write took over 3 s".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    #[test]
    fn urls_and_close_codes() {
        let real = Base::socket("wss://gateway.discord.gg").unwrap();
        assert!(resume_url(&real, "wss://gateway-us-east1-b.discord.gg").is_some());
        assert!(resume_url(&real, "wss://evil.example").is_none());
        assert!(resume_url(&real, "wss://user@gateway.discord.gg").is_none());
        assert!(resume_url(&real, "ws://gateway.discord.gg").is_none());
        assert!(Base::socket("ws://example.com").is_err());
        let fake = Base::socket("ws://127.0.0.1:9").unwrap();
        assert!(resume_url(&fake, "wss://gateway.discord.gg").is_none());
        assert!(resume_url(&fake, "ws://127.0.0.1:10").is_some());
        assert_eq!(
            gateway_endpoint(&fake),
            "ws://127.0.0.1:9/?v=10&encoding=json"
        );
        assert!(matches!(close_end(4004), End::Fatal(_)));
        assert!(matches!(close_end(4014), End::Fatal(m) if m.contains("Message Content")));
        assert_eq!(close_end(4008), End::RateLimited);
        assert!(matches!(close_end(4009), End::Identify(_)));
        assert!(matches!(close_end(4000), End::Resume(_)));
        assert_eq!(
            intents(true, false).bits(),
            (1 << 9) | (1 << 12) | (1 << 15) | 1
        );
        assert_eq!(
            intents(false, true).bits(),
            (1 << 9) | (1 << 12) | (1 << 15) | (1 << 7) | 1
        );
    }

    /// What the fake server does after HELLO on each connection.
    #[derive(Clone, Copy)]
    enum Script {
        /// READY with a loopback resume URL, then op 7.
        ReadyThenReconnect,
        /// Expects a resume; RESUMED, then op 9 false.
        ResumedThenInvalid,
        /// Expects an identify; READY, never ACKs heartbeats.
        ReadyNoAck,
        /// Expects a resume; closes with 4004.
        Close4004,
    }

    #[derive(Default)]
    struct Seen(Mutex<Vec<String>>);

    impl Handler for Arc<Seen> {
        async fn established(&self, resumed: bool) {
            self.0
                .lock()
                .unwrap()
                .push(format!("established resumed={resumed}"));
        }
        async fn dispatch(&self, kind: &str, _data: Value, _read_at: std::time::Instant) {
            self.0.lock().unwrap().push(kind.to_string());
        }
        fn link(&self, _down: Option<&str>) {}
    }

    async fn fake(scripts: Vec<Script>, ops: Arc<Mutex<Vec<u64>>>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for script in scripts {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                ws.send(Message::text(
                    json!({"op": 10, "d": {"heartbeat_interval": 300}}).to_string(),
                ))
                .await
                .unwrap();
                let first: Value = loop {
                    let Some(Ok(Message::Text(t))) = ws.next().await else {
                        return;
                    };
                    let v: Value = serde_json::from_str(t.as_str()).unwrap();
                    if v["op"] != 1 {
                        break v;
                    }
                };
                ops.lock().unwrap().push(first["op"].as_u64().unwrap());
                let ready = json!({"op": 0, "s": 1, "t": "READY", "d": {"session_id": "s1",
                    "resume_gateway_url": format!("ws://127.0.0.1:{port}")}});
                match script {
                    Script::ReadyThenReconnect => {
                        ws.send(Message::text(ready.to_string())).await.unwrap();
                        ws.send(Message::text(
                            json!({"op": 0, "s": 2, "t": "MESSAGE_CREATE", "d": {"s": 99, "t": "GUILD_CREATE"}}).to_string(),
                        ))
                        .await
                        .unwrap();
                        ws.send(Message::text(json!({"op": 7, "d": null}).to_string()))
                            .await
                            .unwrap();
                    }
                    Script::ResumedThenInvalid => {
                        assert_eq!(first["d"]["seq"], 2);
                        assert_eq!(first["d"]["session_id"], "s1");
                        // Thread events replayed before RESUMED must reach intake before catch-up.
                        send_test(
                            &mut ws,
                            json!({"op":0,"s":3,"t":"THREAD_UPDATE","d":{"id":"11"}}),
                        )
                        .await;
                        send_test(&mut ws, json!({"op":0,"s":4,"t":"RESUMED","d":{}})).await;
                        while let Some(Ok(Message::Text(t))) = ws.next().await {
                            let event: Value = serde_json::from_str(&t).unwrap();
                            if event["op"] == 3 {
                                assert_eq!(event["d"]["status"], "online");
                                assert_eq!(event["d"]["activities"], json!([]));
                                send_test(&mut ws, json!({"op":9,"d":false})).await;
                                break;
                            }
                        }
                    }
                    Script::ReadyNoAck => {
                        ws.send(Message::text(ready.to_string())).await.unwrap();
                    }
                    Script::Close4004 => {
                        let close = tokio_tungstenite::tungstenite::protocol::CloseFrame {
                            code: 4004.into(),
                            reason: "bad".into(),
                        };
                        let _ = ws.send(Message::Close(Some(close))).await;
                    }
                }
                // Keep reading (heartbeats, presence) until the client goes.
                while let Some(Ok(_)) = ws.next().await {}
            }
        });
        port
    }

    #[tokio::test]
    async fn a_revoked_queued_join_is_not_sent_when_gateway_becomes_ready() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            send_test(
                &mut ws,
                json!({"op": 10, "d": {"heartbeat_interval": 1000}}),
            )
            .await;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let event: Value = serde_json::from_str(&text).unwrap();
                if event["op"] == 2 {
                    send_test(
                        &mut ws,
                        json!({"op":0,"s":1,"t":"READY","d":{"session_id":"s",
                        "resume_gateway_url":format!("ws://127.0.0.1:{port}")}}),
                    )
                    .await;
                } else if event["op"] == 4 {
                    return event;
                }
            }
            panic!("no leave reached the Gateway");
        });
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let (consent, mut revoked) = watch::channel(false);
        tx.send(
            QueuedOp::voice(
                10,
                Some(11),
                Some(Box::pin(async move {
                    drop(revoked.wait_for(|stop| *stop).await);
                })),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        consent.send_replace(true);
        tx.send(QueuedOp::voice(10, None, None).unwrap())
            .await
            .unwrap();
        let gateway = Gateway {
            url: Base::socket(&format!("ws://127.0.0.1:{port}")).unwrap(),
            token: "fixture".into(),
            intents: intents(false, true),
            ops: Some(Arc::new(tokio::sync::Mutex::new(rx))),
            presence: None,
            presence_gap: PRESENCE_GAP,
        };
        let (stop, shutdown) = watch::channel(false);
        let client =
            tokio::spawn(async move { gateway.run(&Arc::new(Seen::default()), shutdown).await });
        let leave = timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            leave,
            json!({"op":4,"d":{"guild_id":"10","channel_id":null,"self_mute":false,"self_deaf":false}})
        );
        stop.send_replace(true);
        let _ = client.await.unwrap();
    }

    async fn send_test(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        frame: Value,
    ) {
        ws.send(Message::text(frame.to_string())).await.unwrap();
    }

    /// Check 5 (part): op 7 resumes, op 9 false identifies again after 1-5 s, a missed ACK resumes,
    /// close 4004 stops with its meaning.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconnect_rules() {
        let ops = Arc::new(Mutex::new(Vec::new()));
        let scripts = vec![
            Script::ReadyThenReconnect,
            Script::ResumedThenInvalid,
            Script::ReadyNoAck,
            Script::Close4004,
        ];
        let port = fake(scripts, Arc::clone(&ops)).await;
        let gateway = Gateway {
            url: Base::socket(&format!("ws://127.0.0.1:{port}")).unwrap(),
            token: "t".into(),
            intents: intents(true, false),
            ops: None,
            presence: None,
            presence_gap: PRESENCE_GAP,
        };
        let seen = Arc::new(Seen::default());
        let (_tx, rx) = watch::channel(false);
        let started = Instant::now();
        let fatal = timeout(Duration::from_secs(40), gateway.run(&seen, rx))
            .await
            .unwrap();
        assert!(fatal.unwrap().contains("4004"));
        // identify, resume (after op 7), identify (op 9 false), resume (after the missed ACK).
        assert_eq!(*ops.lock().unwrap(), vec![2, 6, 2, 6]);
        let seen = seen.0.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                "established resumed=false",
                "MESSAGE_CREATE",
                "THREAD_UPDATE",
                "established resumed=true",
                "established resumed=false",
            ]
        );
        // The second identify waited at least 6 s after the first.
        assert!(started.elapsed() >= IDENTIFY_GAP);
    }

    /// A followed presence goes out with identify as it is then, and later changes as op 3, at
    /// most one per gap: two changes within the gap after identify go as one, the newest, once
    /// the gap has passed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_presence_follows_its_changes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            ws.send(Message::text(
                json!({"op": 10, "d": {"heartbeat_interval": 30_000}}).to_string(),
            ))
            .await
            .unwrap();
            let mut frames: Vec<(Value, Instant)> = Vec::new();
            let mut ready_tx = Some(ready_tx);
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                let at = Instant::now();
                if v["op"] == 2 {
                    let ready = json!({"op": 0, "s": 1, "t": "READY", "d": {"session_id": "s1",
                        "resume_gateway_url": format!("ws://127.0.0.1:{port}")}});
                    ws.send(Message::text(ready.to_string())).await.unwrap();
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(());
                    }
                }
                let presence = v["op"] == 3;
                frames.push((v, at));
                if presence {
                    break;
                }
            }
            frames
        });
        let gap = Duration::from_millis(600);
        let (tx, rx) = watch::channel(presence_of(
            crate::jobs::ops::status::LeadState::Idle,
            crate::config::Language::English,
        ));
        let gateway = Gateway {
            url: Base::socket(&format!("ws://127.0.0.1:{port}")).unwrap(),
            token: "t".into(),
            intents: intents(true, false),
            ops: None,
            presence: Some(rx),
            presence_gap: gap,
        };
        let seen = Arc::new(Seen::default());
        let (stop_tx, stop_rx) = watch::channel(false);
        let client = tokio::spawn(async move { gateway.run(&seen, stop_rx).await });
        timeout(Duration::from_secs(10), ready_rx)
            .await
            .unwrap()
            .unwrap();
        // READY has to reach the client before a change can go out as op 3.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let state = |s| presence_of(s, crate::config::Language::English);
        tx.send_replace(state(crate::jobs::ops::status::LeadState::Working));
        tx.send_replace(state(crate::jobs::ops::status::LeadState::Held));
        let frames = timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap();
        let _ = stop_tx.send(true);
        let _ = client.await;
        let (identify, identified) = &frames[0];
        assert_eq!(identify["op"], 2);
        assert_eq!(identify["d"]["presence"]["status"], "online");
        assert_eq!(
            identify["d"]["presence"]["activities"][0]["state"],
            "Cataly: idle"
        );
        let (change, changed) = frames.last().unwrap();
        assert_eq!(change["op"], 3);
        assert_eq!(change["d"]["status"], "dnd", "only the newest goes");
        assert_eq!(change["d"]["activities"][0]["state"], "Cataly: held");
        assert!(
            changed.duration_since(*identified) >= gap.saturating_sub(Duration::from_millis(50)),
            "the change waited for the gap"
        );
    }
}
