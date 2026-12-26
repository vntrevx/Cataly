//! The one HTTP client and policy (DESIGN 5.1; MSG-05, MSG-06; DISC-OUT req. 4-11): 5 s connect, a
//! per-attempt deadline, no redirects, buffered calls capped at 2 MiB, TLS through rustls with the
//! ring provider and the webpki root set. Plain `http` is accepted only for a loopback host, which
//! is how tests point a relay at a fake server.
//!
//! Every call ends as one [`Outcome`]: done (2xx), rejected (4xx other than 429; nothing happened),
//! rate limited beyond what may be waited, or uncertain (network error after the request may have
//! left, timeout, 408, 5xx). Reads and idempotent writes retry with backoff 1 s, 2 s, 4 s, at most 4
//! attempts and 60 s (DISC-OUT req. 7-8); other writes are never repeated after an uncertain outcome.
//! Except for single attempts, a 429 asking for at most 60 s is safe to wait out and retry.
//! Once an attempt may have taken effect, the call ends done or uncertain, never rejected. Errors
//! never carry the URL or headers, so tokens cannot leak into logs.

use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::TryStreamExt as _;
use http_body_util::{BodyExt, Full, Limited};
use hyper::Method;
use hyper::body::Bytes;
use hyper::client::conn::http1::{self, SendRequest};
use hyper::header::{
    CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderMap, HeaderName, HeaderValue, USER_AGENT,
};
use hyper::http::uri::Authority;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep, timeout};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest as _};

use crate::sys::ErrorClass;
use crate::sys::backoff::Backoff;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Default response body limit for [`call`].
pub(crate) const BODY_CAP: usize = 2 * 1024 * 1024;
/// Longest server-requested wait that is waited out.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
const AGENT: &str = concat!("cataly/", env!("CARGO_PKG_VERSION"));

/// Whether and how a request may be repeated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A read: retried on 429, 5xx and network errors.
    Read,
    /// A write that is safe to repeat (an enforced nonce, an absolute edit): retried like a read.
    Idempotent,
    /// A write repeated only after a 429 or a refused connection, never after an uncertain outcome.
    Once,
    /// A single delivery attempt. Return rate limits and known non-delivery to the caller.
    Single,
}

impl Kind {
    fn retry_uncertain(self) -> bool {
        matches!(self, Self::Read | Self::Idempotent)
    }
}

/// Deadlines and the retry budget of one call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Policy {
    /// Deadline of one attempt, connect included.
    pub(crate) attempt: Duration,
    /// Attempts at most.
    pub(crate) attempts: u32,
    /// Retries stop once this much time has passed since the first attempt.
    pub(crate) budget: Duration,
}

impl Policy {
    /// Discord REST: 10 s per call, 4 attempts within 60 s (DISC-OUT req. 4, 7, 8).
    pub(crate) const RELAY: Self = Self {
        attempt: Duration::from_secs(10),
        attempts: 4,
        budget: Duration::from_secs(60),
    };
    /// Telegram and Slack: 15 s per call, reads 5 attempts waiting 1 s doubling (MSG req. 9-10).
    pub(crate) const CHAT: Self = Self {
        attempt: Duration::from_secs(15),
        attempts: 5,
        budget: Duration::from_secs(120),
    };
    /// One attempt of a long poll: its wait plus 10 s (MSG req. 9); the poll loop retries.
    pub(crate) const fn poll(wait: Duration) -> Self {
        Self {
            attempt: Duration::from_secs(wait.as_secs() + 10),
            attempts: 1,
            budget: Duration::ZERO,
        }
    }
    /// Discord messages with files (EVR req. 66): 60 s per attempt, 2 attempts within 90 s.
    pub(crate) const UPLOAD: Self = Self {
        attempt: Duration::from_secs(60),
        attempts: 2,
        budget: Duration::from_secs(90),
    };
    /// File transfers: 60 s, one attempt (MSG req. 9).
    pub(crate) const TRANSFER: Self = Self {
        attempt: Duration::from_secs(60),
        attempts: 1,
        budget: Duration::ZERO,
    };
}

/// A request. `path` starts with `/` and is joined to the base URL's path.
#[derive(Debug, Clone)]
pub(crate) struct Request<'a> {
    pub(crate) method: Method,
    pub(crate) path: &'a str,
    pub(crate) headers: Vec<(HeaderName, HeaderValue)>,
    pub(crate) json: Option<Bytes>,
    pub(crate) kind: Kind,
}

/// A response of any status.
#[derive(Debug, Clone)]
pub(crate) struct Response {
    pub(crate) status: u16,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Bytes,
}

impl Response {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    fn requested_delay(&self) -> Option<f64> {
        self.header("retry-after")?.trim().parse().ok()
    }

    fn error_body(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.body).ok()
    }

    /// The header takes precedence over Discord and Telegram response fields.
    pub(crate) fn retry_after(&self) -> Option<Duration> {
        self.requested_delay()
            .or_else(|| retry_seconds(&self.error_body()?))
            .and_then(server_delay)
    }

    /// Discord can signal a global pause in either the headers or the 429 body.
    pub(super) fn rate_limit(&self) -> (Option<Duration>, bool) {
        if self.status != 429 {
            return (None, false);
        }
        let body = self.error_body();
        let global = self.header("x-ratelimit-global") == Some("true")
            || body.as_ref().and_then(|v| v.get("global")?.as_bool()) == Some(true);
        let delay = self
            .requested_delay()
            .or_else(|| retry_seconds(body.as_ref()?));
        (delay.and_then(server_delay), global)
    }
}

fn retry_seconds(body: &serde_json::Value) -> Option<f64> {
    body.get("retry_after")
        .or_else(|| body.get("parameters")?.get("retry_after"))?
        .as_f64()
}

/// A delay a server gave in seconds: finite and not negative. One too long for a `Duration` is
/// the longest `Duration`, so it still reads as longer than may be waited instead of panicking.
pub(crate) fn server_delay(secs: f64) -> Option<Duration> {
    (secs.is_finite() && secs >= 0.0)
        .then(|| Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX))
}

/// How a call ended.
#[derive(Debug, Clone)]
pub(crate) enum Outcome {
    /// A 2xx answer.
    Done(Response),
    /// Nothing happened: a 3xx or a 4xx other than 429.
    Rejected(Response),
    /// The server asked to wait longer than may be waited, or the budget ran out while limited.
    RateLimited(Duration),
    /// The effect may or may not have happened.
    Uncertain(String),
    /// Nothing was sent (bad address, refused connection, TLS setup).
    Failed(String),
}

/// The two chat APIs share the exact same transport and write-certainty rules. Their SDKs
/// interpret successful responses: an HTTP 200 need not mean a successful method call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ApiError {
    pub(crate) status: Option<u16>,
    pub(crate) why: String,
    pub(crate) retry_after: Option<Duration>,
    pub(crate) uncertain: bool,
}

impl ApiError {
    pub(super) fn refused(why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            ..Self::default()
        }
    }

    pub(super) fn unreadable(why: &str, status: Option<u16>, kind: Kind) -> Self {
        Self {
            status,
            uncertain: kind != Kind::Read,
            ..Self::refused(why)
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(status) = self.status {
            write!(f, "HTTP {status}: ")?;
        }
        f.write_str(&self.why)
    }
}

pub(super) async fn chat(
    base: &Base,
    req: &Request<'_>,
    policy: Policy,
) -> Result<Response, ApiError> {
    match call(base, req, policy, |_| {}).await {
        Outcome::Done(resp) => Ok(resp),
        Outcome::Rejected(resp) => {
            let error = resp.error_body();
            let why = error
                .as_ref()
                .and_then(|e| e.get("description")?.as_str())
                .map_or_else(
                    || "refused".into(),
                    |s| s.chars().take(300).collect::<String>(),
                );
            let retry_after = resp
                .requested_delay()
                .or_else(|| retry_seconds(error.as_ref()?))
                .and_then(server_delay);
            Err(ApiError {
                status: Some(resp.status),
                retry_after,
                ..ApiError::refused(why)
            })
        }
        Outcome::RateLimited(delay) => Err(ApiError {
            status: Some(429),
            retry_after: Some(delay),
            ..ApiError::refused(format!("rate limited for {} s", delay.as_secs()))
        }),
        Outcome::Uncertain(why) => Err(ApiError {
            uncertain: req.kind != Kind::Read,
            ..ApiError::refused(why)
        }),
        Outcome::Failed(why) => Err(ApiError::refused(why)),
    }
}

/// One attempt's failure.
#[derive(Debug)]
enum Attempt {
    /// The request never left: retry is safe for every kind.
    NotSent(String),
    /// The request may have reached the server.
    Unknown(String),
}

/// Clones of one configured endpoint share its address and at most one idle HTTP/1 socket.
#[derive(Clone, Debug)]
pub(crate) struct Base(Arc<Endpoint>);

type Sender = SendRequest<Full<Bytes>>;

#[derive(Debug)]
struct Endpoint {
    tls: bool,
    authority: Authority,
    path: String,
    idle: Mutex<Option<Sender>>,
}

impl PartialEq for Base {
    fn eq(&self, other: &Self) -> bool {
        self.same_origin(other) && self.path() == other.path()
    }
}

impl Eq for Base {}

impl Base {
    /// Parses `https://host[:port][/path]`, or `http://` for a loopback host only. User info, query
    /// and fragment are refused (DISC-OUT req. 10).
    pub(crate) fn parse(url: &str) -> Result<Self, String> {
        let (tls, rest) = if let Some(rest) = url.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = url.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err("the URL must start with https:// (or http:// for loopback)".into());
        };
        Self::from_parts(tls, rest)
    }

    /// Parse only the endpoint. The original Socket Mode URL, including its ticket, goes
    /// straight to the WebSocket handshake, never into a diagnostic or the stored base.
    pub(super) fn socket(url: &str) -> Result<Self, String> {
        let (scheme, rest) = url.split_once("://").ok_or("invalid WebSocket URL")?;
        let tls = match scheme {
            "wss" => true,
            "ws" => false,
            _ => return Err("expected a WebSocket URL".into()),
        };
        Self::from_parts(tls, rest.split(['?', '#']).next().unwrap_or_default())
    }

    /// Redirects must stay on the platform, or stay on loopback for a local transport.
    pub(super) fn service_socket(url: &str, domain: &str, local: bool) -> Option<Self> {
        let base = Self::socket(url).ok()?;
        let trusted = if local {
            base.is_loopback()
        } else {
            let host = base.host().to_ascii_lowercase();
            base.is_tls()
                && (host == domain || host.strip_suffix(domain).is_some_and(|s| s.ends_with('.')))
        };
        trusted.then_some(base)
    }

    fn from_parts(tls: bool, rest: &str) -> Result<Self, String> {
        if rest.contains(['@', '?', '#']) || rest.chars().any(char::is_whitespace) {
            return Err("the URL must not carry credentials, a query or a fragment".into());
        }
        let (raw, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let mut authority = raw.parse::<Authority>().map_err(|_| "bad host")?;
        let host = authority.host();
        if host.is_empty() {
            return Err("the URL has no host".into());
        }
        // HTTP permits opaque bracketed hosts and non-numeric ports. A TCP destination doesn't.
        if host.contains(['[', ']'])
            && (!host.starts_with('[')
                || host.trim_matches(['[', ']']).parse::<Ipv6Addr>().is_err())
        {
            return Err("bad IPv6 host".into());
        }
        let default = if tls { 443 } else { 80 };
        if raw != host {
            let suffix = raw
                .strip_prefix(host)
                .and_then(|s| s.strip_prefix(':'))
                .ok_or("bad port")?;
            let port = authority
                .port_u16()
                .filter(|p| *p != 0 && !suffix.starts_with('+'))
                .ok_or("bad port")?;
            if port == default {
                authority = host.parse().map_err(|_| "bad host")?;
            } else if suffix.starts_with('0') {
                authority = format!("{host}:{port}").parse().map_err(|_| "bad port")?;
            }
        }
        let base = Self(Arc::new(Endpoint {
            tls,
            authority,
            path: path.trim_end_matches('/').to_string(),
            idle: Mutex::default(),
        }));
        if !tls && !base.is_loopback() {
            return Err("plain http is allowed only for localhost or a loopback address".into());
        }
        Ok(base)
    }

    pub(crate) fn is_loopback(&self) -> bool {
        loopback(self.host())
    }

    pub(crate) fn authority(&self) -> &str {
        self.0.authority.as_str()
    }

    pub(crate) fn host(&self) -> &str {
        self.0.authority.host().trim_matches(['[', ']'])
    }

    pub(crate) fn is_tls(&self) -> bool {
        self.0.tls
    }

    pub(crate) fn port(&self) -> u16 {
        self.0
            .authority
            .port_u16()
            .unwrap_or(if self.0.tls { 443 } else { 80 })
    }

    /// The path the base URL carries, without a trailing `/`.
    pub(crate) fn path(&self) -> &str {
        &self.0.path
    }

    /// `Authority` compares hosts case-insensitively. Default ports are canonicalized above.
    pub(crate) fn same_origin(&self, other: &Self) -> bool {
        self.0.tls == other.0.tls && self.0.authority == other.0.authority
    }

    fn idle(&self) -> MutexGuard<'_, Option<Sender>> {
        self.0.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn sender(&self, ip: Option<IpAddr>) -> Result<Sender, Attempt> {
        // Take, don't borrow: a long poll must never block a concurrent reply.
        let idle = self.idle().take();
        if let Some(mut sender) = idle
            && sender.ready().await.is_ok()
        {
            return Ok(sender);
        }
        let io = dial(self.is_tls(), self.host(), self.port(), ip)
            .await
            .map_err(Attempt::NotSent)?;
        let (sender, conn) = http1::handshake(TokioIo::new(io))
            .await
            .map_err(|e| Attempt::NotSent(format!("HTTP handshake failed: {e}")))?;
        tokio::spawn(conn);
        Ok(sender)
    }
}

/// The client TLS setup, built once: ring provider, safe protocol defaults, webpki roots. `None` only
/// if the provider could not offer those defaults; then every TLS request fails unsent.
static TLS: LazyLock<Option<Arc<ClientConfig>>> = LazyLock::new(|| {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .ok()
        .map(|b| Arc::new(b.with_root_certificates(roots).with_no_client_auth()))
});

fn loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// A connected byte stream, plain (loopback only) or TLS. A voice build can hand
/// the same stream directly to the voice SDK without a second allocation.
#[cfg(feature = "voice")]
pub(crate) trait Io: cataly_voice::Io {}
#[cfg(not(feature = "voice"))]
pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// Opens a TCP connection (5 s) and, for `tls`, a TLS session (5 s) under the shared client setup.
/// Plain connections are refused for a host that is not loopback (DISC-OUT req. 10).
pub(crate) async fn connect(tls: bool, host: &str, port: u16) -> Result<Box<dyn Io>, String> {
    dial(tls, host, port, None).await
}

async fn dial(
    tls: bool,
    host: &str,
    port: u16,
    address: Option<IpAddr>,
) -> Result<Box<dyn Io>, String> {
    if !tls && !loopback(host) {
        return Err("plain connections are allowed only to a loopback host".into());
    }
    let tcp = timeout(CONNECT_TIMEOUT, async {
        match address {
            Some(ip) => TcpStream::connect((ip, port)).await,
            None => TcpStream::connect((host, port)).await,
        }
    })
    .await
    .map_err(|_| "connect timed out".to_string())?
    .map_err(|e| format!("connect failed: {}", e.kind()))?;
    let _ = tcp.set_nodelay(true);
    if !tls {
        return Ok(Box::new(tcp));
    }
    let name =
        ServerName::try_from(host.to_string()).map_err(|_| "invalid server name".to_string())?;
    let config = TLS
        .clone()
        .ok_or_else(|| "TLS setup unavailable".to_string())?;
    let stream = timeout(
        CONNECT_TIMEOUT,
        TlsConnector::from(config).connect(name, tcp),
    )
    .await
    .map_err(|_| "TLS handshake timed out".to_string())?
    .map_err(|e| format!("TLS handshake failed: {e}"))?;
    Ok(Box::new(stream))
}

/// A WebSocket client stream over [`connect`].
pub(crate) type WebSocket = tokio_tungstenite::WebSocketStream<Box<dyn Io>>;

/// Open a socket on an already checked endpoint.
pub(super) async fn websocket(
    endpoint: &Base,
    url: &str,
    frame_max: usize,
) -> Result<WebSocket, String> {
    let request = url
        .into_client_request()
        .map_err(|_| "invalid WebSocket URL")?;
    upgrade(endpoint, request, frame_max, |e| {
        format!("WebSocket handshake failed: {e}")
    })
    .await
}

/// Upgrade the same bounded transport for relay, carrier and model sockets. Only the
/// carrier knows how to interpret its own rejection headers.
pub(crate) async fn upgrade(
    endpoint: &Base,
    request: tungstenite::handshake::client::Request,
    frame_max: usize,
    failure: fn(tungstenite::Error) -> String,
) -> Result<WebSocket, String> {
    let io = connect(endpoint.is_tls(), endpoint.host(), endpoint.port()).await?;
    let config = tungstenite::protocol::WebSocketConfig::default()
        .read_buffer_size(16 * 1024)
        .max_message_size(Some(frame_max))
        .max_frame_size(Some(frame_max));
    let (ws, _) = timeout(
        Duration::from_secs(10),
        tokio_tungstenite::client_async_with_config(request, io, Some(config)),
    )
    .await
    .map_err(|_| "WebSocket handshake timed out")?
    .map_err(failure)?;
    Ok(ws)
}

/// Sends `req` to `base` under `policy`, calling `observe` with every response (rate-limit headers).
pub(crate) async fn call(
    base: &Base,
    req: &Request<'_>,
    policy: Policy,
    mut observe: impl FnMut(&Response) + Send,
) -> Outcome {
    send_with_retries(base, req, policy, &mut observe).await
}

// Keep one retry state machine for all observers, including Discord's rate-limit tracker.
async fn send_with_retries(
    base: &Base,
    req: &Request<'_>,
    policy: Policy,
    observe: &mut (dyn FnMut(&Response) + Send),
) -> Outcome {
    let started = Instant::now();
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::MAX);
    let mut attempt = 0;
    // Once an attempt may have reached the server, no later answer can prove nothing happened.
    let mut maybe_sent: Option<String> = None;
    loop {
        attempt += 1;
        let result = timeout(policy.attempt, once(base, req, BODY_CAP, None))
            .await
            .unwrap_or_else(|_| Err(Attempt::Unknown("no complete answer in time".into())));
        if let Ok(resp) = &result {
            observe(resp);
        }
        let elapsed = started.elapsed();
        let retry_allowed = |wait: Duration| {
            req.kind != Kind::Single
                && attempt < policy.attempts
                && elapsed.saturating_add(wait) <= policy.budget
        };
        let default_delay = backoff.next_delay();
        let (wait, last) = match result {
            Ok(resp) if (200..300).contains(&resp.status) => {
                return Outcome::Done(resp);
            }
            Ok(resp) if resp.status == 429 => {
                let delay = resp.retry_after().unwrap_or(default_delay);
                if delay > MAX_RETRY_AFTER {
                    return after_doubt(maybe_sent, Outcome::RateLimited(delay));
                }
                (delay, Outcome::RateLimited(delay))
            }
            Ok(resp) if status_class(resp.status) == ErrorClass::Transient => {
                let what = format!("HTTP {}", resp.status);
                if !req.kind.retry_uncertain() {
                    return Outcome::Uncertain(what);
                }
                maybe_sent = Some(what.clone());
                (default_delay, Outcome::Uncertain(what))
            }
            Ok(resp) => {
                return after_doubt(maybe_sent, Outcome::Rejected(resp));
            }
            Err(Attempt::NotSent(why)) => (default_delay, Outcome::Failed(why)),
            Err(Attempt::Unknown(why)) => {
                if !req.kind.retry_uncertain() {
                    return Outcome::Uncertain(why);
                }
                maybe_sent = Some(why.clone());
                (default_delay, Outcome::Uncertain(why))
            }
        };
        if !retry_allowed(wait) {
            return after_doubt(maybe_sent, last);
        }
        sleep(wait).await;
    }
}

/// `GET path` from `host` over TLS on port 443 at the address `ip`, past the system resolver (a
/// name it has not learnt yet); the answer's status. Bounded by the connect and attempt deadlines.
#[cfg(feature = "phone")]
pub(crate) async fn status_at(ip: IpAddr, host: &str, path: &str) -> Result<u16, String> {
    // A fresh endpoint never shares a connection with the system-resolved host.
    // Pin only the TCP address; TLS still authenticates the original hostname.
    let base = Base::parse(&format!("https://{host}"))?;
    let req = Request {
        method: Method::GET,
        path,
        headers: Vec::new(),
        json: None,
        kind: Kind::Read,
    };
    let status = async {
        let (_sender, response) = start(&base, &req, Some(ip)).await?;
        read_response(response, 4096, None).await
    };
    match timeout(CONNECT_TIMEOUT * 3, status).await {
        Ok(Ok(r)) => Ok(r.status),
        Ok(Err(Attempt::NotSent(e) | Attempt::Unknown(e))) => Err(e),
        Err(_) => Err("no answer in time".into()),
    }
}

/// The decision class of an answer's status (DESIGN 9.5): a timeout (408), a rate limit (429) or a
/// server error (5xx) is worth another try; anything else is the server's answer.
pub(crate) fn status_class(status: u16) -> ErrorClass {
    if status == 408 || status == 429 || status >= 500 {
        ErrorClass::Transient
    } else {
        ErrorClass::Rejected
    }
}

/// A call whose earlier attempt may have taken effect ends uncertain unless it ended done.
fn after_doubt(maybe_sent: Option<String>, last: Outcome) -> Outcome {
    match (maybe_sent, last) {
        (_, done @ Outcome::Done(_)) => done,
        (Some(why), Outcome::Rejected(resp)) => {
            Outcome::Uncertain(format!("{why}, then HTTP {}", resp.status))
        }
        (Some(why), Outcome::RateLimited(d)) => {
            Outcome::Uncertain(format!("{why}, then rate limited for {} s", d.as_secs()))
        }
        (Some(why), Outcome::Failed(then)) => Outcome::Uncertain(format!("{why}, then {then}")),
        (_, last) => last,
    }
}

/// Most redirects a download follows.
const REDIRECTS_MAX: usize = 5;

/// Downloads `url` with GET, following at most 5 redirects, each to `https` (or `http` on a
/// loopback host, as for every request here), and reading at most `cap` bytes (IR req. 9). The
/// caller bounds the whole transfer. Errors never carry the URL.
pub(crate) async fn download(url: &str, cap: usize) -> Result<Vec<u8>, String> {
    download_from(url, cap, |_| true).await
}

/// [`download`] that asks `allowed` about every address before connecting to it: the first one and
/// each redirect's. An address it refuses ends the download without a request to it.
pub(crate) async fn download_from(
    url: &str,
    cap: usize,
    allowed: impl Fn(&Base) -> bool + Sync,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    download_into(url, cap, &allowed, &mut |chunk| {
        bytes.extend_from_slice(chunk);
        Ok(())
    })
    .await?;
    Ok(bytes)
}

type ChunkSink<'a> = dyn FnMut(&[u8]) -> Result<(), String> + Send + 'a;

/// Like [`download_from`], delivering only successful response data, one bounded frame at a
/// time. The caller discards any partial output on failure or cancellation.
pub(crate) async fn download_into(
    url: &str,
    cap: usize,
    allowed: &(dyn Fn(&Base) -> bool + Sync),
    sink: &mut ChunkSink<'_>,
) -> Result<(), String> {
    let mut url = std::borrow::Cow::Borrowed(url);
    for _ in 0..=REDIRECTS_MAX {
        let (base, path) = split_url(&url)?;
        if !allowed(&base) {
            return Err("the address is not one this download may reach".into());
        }
        let req = Request {
            method: Method::GET,
            path: &path,
            headers: Vec::new(),
            json: None,
            kind: Kind::Read,
        };
        let resp = once(&base, &req, cap, Some(sink))
            .await
            .map_err(|e| match e {
                Attempt::NotSent(why) | Attempt::Unknown(why) => why,
            })?;
        match resp.status {
            200..=299 => return Ok(()),
            301 | 302 | 303 | 307 | 308 => {
                url = std::borrow::Cow::Owned(
                    resp.header("location")
                        .ok_or("a redirect named no location")?
                        .to_string(),
                );
            }
            status => return Err(format!("HTTP {status}")),
        }
    }
    Err("too many redirects".into())
}

/// Splits an absolute URL into its base (scheme and authority, checked by [`Base::parse`]) and the
/// path with its query. A fragment is refused.
pub(crate) fn split_url(url: &str) -> Result<(Base, std::borrow::Cow<'_, str>), String> {
    let scheme_end = url.find("://").map_or(0, |i| i + 3);
    let rest = url.get(scheme_end..).unwrap_or_default();
    let cut = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = url.split_at(scheme_end + cut);
    if path.contains('#') {
        return Err("the URL must not carry a fragment".into());
    }
    let path = if path.starts_with('/') {
        std::borrow::Cow::Borrowed(path)
    } else {
        std::borrow::Cow::Owned(format!("/{path}"))
    };
    Ok((Base::parse(authority)?, path))
}

async fn once(
    base: &Base,
    req: &Request<'_>,
    cap: usize,
    sink: Option<&mut ChunkSink<'_>>,
) -> Result<Response, Attempt> {
    let (sender, response) = start(base, req, None).await?;
    let result = read_response(response, cap, sink).await?;
    // Hyper closes cancelled requests. Only a fully drained response can be reused.
    *base.idle() = Some(sender);
    Ok(result)
}

/// A single request with backpressure from a streaming parser. Successful
/// bodies go only to the receiver; error replies retain the usual byte cap.
/// The caller bounds the whole operation and discards partial results on error.
pub(crate) async fn stream_once(
    base: &Base,
    req: &Request<'_>,
    frames: tokio::sync::mpsc::Sender<Bytes>,
) -> Result<Response, String> {
    let message = |e| match e {
        Attempt::NotSent(why) | Attempt::Unknown(why) => why,
    };
    let (_sender, response) = start(base, req, None).await.map_err(message)?;
    if !response.status().is_success() {
        return read_response(response, BODY_CAP, None)
            .await
            .map_err(message);
    }
    let (parts, body) = response.into_parts();
    let mut data = body.into_data_stream();
    while let Some(data) = data
        .try_next()
        .await
        .map_err(|_| "response body unreadable")?
    {
        if !data.is_empty() && frames.send(data).await.is_err() {
            // The parser already rejected the document. Return its error.
            break;
        }
    }
    Ok(Response {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body: Bytes::new(),
    })
}

async fn start(
    base: &Base,
    req: &Request<'_>,
    ip: Option<IpAddr>,
) -> Result<(Sender, hyper::Response<hyper::body::Incoming>), Attempt> {
    let body = req.json.clone().unwrap_or_default();
    let mut builder = hyper::Request::builder()
        .method(req.method.clone())
        .uri(format!("{}{}", base.path(), req.path))
        .header(HOST, base.authority())
        .header(USER_AGENT, AGENT)
        .header(CONTENT_LENGTH, body.len());
    if req.json.is_some() && !req.headers.iter().any(|(name, _)| *name == CONTENT_TYPE) {
        builder = builder.header(CONTENT_TYPE, "application/json");
    }
    for (name, value) in &req.headers {
        builder = builder.header(name, value);
    }
    let request = builder
        .body(Full::new(body))
        .map_err(|_| Attempt::NotSent("the request could not be built".into()))?;
    let mut sender = base.sender(ip).await?;
    let response = sender.try_send_request(request).await.map_err(|e| {
        let why = format!("request failed: {}", e.error());
        // Hyper returns the original message only if it never started writing it.
        if e.message().is_some() {
            Attempt::NotSent(why)
        } else {
            Attempt::Unknown(why)
        }
    })?;
    Ok((sender, response))
}

async fn read_response<B>(
    response: hyper::Response<B>,
    cap: usize,
    mut sink: Option<&mut ChunkSink<'_>>,
) -> Result<Response, Attempt>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (parts, body) = response.into_parts();
    let headers = parts.headers;
    let declared = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > cap) {
        return Err(Attempt::Unknown(format!("declared body over {cap} bytes")));
    }
    let mut data = Limited::new(body, cap)
        .into_data_stream()
        .map_err(|_| Attempt::Unknown(format!("response body unreadable or over {cap} bytes")));
    // Keep a one-frame reply zero-copy. Merge fragmented replies as they arrive: the
    // byte limit alone doesn't bound the number of backing allocations or chunk headers.
    let mut first = Bytes::new();
    let mut joined = Vec::new();
    while let Some(chunk) = data.try_next().await? {
        if let Some(sink) = sink.as_mut() {
            if parts.status.is_success() {
                sink(&chunk).map_err(Attempt::Unknown)?;
            }
        } else if first.is_empty() && joined.is_empty() {
            first = chunk;
        } else {
            if !first.is_empty() {
                joined.reserve_exact(first.len() + chunk.len());
                joined.extend_from_slice(&first);
                first = Bytes::new();
            }
            joined.extend_from_slice(&chunk);
        }
    }
    let body = if joined.is_empty() {
        first
    } else {
        joined.into()
    };
    Ok(Response {
        status: parts.status.as_u16(),
        headers,
        body,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn websocket_reads_large_frames_and_rejects_an_oversize_header() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::{Error, Message};

        const MAX: u16 = 32 * 1024;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("ws://127.0.0.1:{port}/");
        let frame = Message::text("x".repeat(usize::from(MAX)));
        let server = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(tcp).await.unwrap();
            peer.send(frame.clone()).await.unwrap();
            // Unmasked text frame: refuse its declared length even without a payload.
            let [hi, lo] = (MAX + 1).to_be_bytes();
            peer.get_mut()
                .write_all(&[0x81, 126, hi, lo])
                .await
                .unwrap();
        };
        let client = async {
            let endpoint = Base::socket(&url).unwrap();
            let mut ws = websocket(&endpoint, &url, usize::from(MAX)).await.unwrap();
            assert_eq!(ws.next().await.unwrap().unwrap(), frame);
            assert!(matches!(ws.next().await, Some(Err(Error::Capacity(_)))));
        };
        tokio::join!(server, client);
    }

    /// The requests a [`canned`] server received, each as its full text (head and body).
    pub(crate) type Seen = Arc<Mutex<Vec<String>>>;

    /// A loopback server answering each connection with the next canned response.
    pub(crate) async fn canned<S>(responses: Vec<S>) -> (Base, Seen)
    where
        S: AsRef<str> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Seen::default();
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            for raw in responses {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let n = s.read(&mut chunk).await.unwrap_or(0);
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    let whole = text.find("\r\n\r\n").is_some_and(|end| {
                        let len = text[..end]
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        buf.len() >= end + 4 + len
                    });
                    if whole || n == 0 {
                        break;
                    }
                }
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf).into_owned());
                let raw = raw.as_ref();
                if raw.is_empty() {
                    continue; // drop the connection without an answer
                }
                let _ = s.write_all(raw.as_bytes()).await;
            }
        });
        (
            Base::parse(&format!("http://127.0.0.1:{port}/api")).unwrap(),
            seen,
        )
    }

    fn req(kind: Kind) -> Request<'static> {
        Request {
            method: Method::POST,
            path: "/x",
            headers: Vec::new(),
            json: Some(Bytes::from_static(b"{}")),
            kind,
        }
    }

    const FAST: Policy = Policy {
        attempt: Duration::from_secs(2),
        attempts: 4,
        budget: Duration::from_secs(10),
    };
    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
    const LIMIT: &str = "HTTP/1.1 429 Too Many\r\nretry-after: 0.05\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    const FIVE: &str = "HTTP/1.1 502 Bad\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    const FOUR: &str =
        "HTTP/1.1 403 No\r\ncontent-length: 9\r\nconnection: close\r\n\r\n{\"a\":\"b\"}";

    async fn read_post(stream: &mut BufReader<TcpStream>) -> String {
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(stream.read_line(&mut head).await.unwrap(), 0);
        }
        let mut body = [0; 2];
        stream.read_exact(&mut body).await.unwrap();
        assert_eq!(&body, b"{}");
        head
    }

    #[tokio::test]
    async fn a_pending_poll_does_not_block_delivery_and_closes_on_cancellation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Base::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let endpoint = base.clone();
        let poll =
            tokio::spawn(async move { once(&endpoint, &req(Kind::Read), BODY_CAP, None).await });
        timeout(FAST.attempt, async {
            let mut held = BufReader::new(listener.accept().await.unwrap().0);
            read_post(&mut held).await;
            let server = async {
                let mut peer = BufReader::new(listener.accept().await.unwrap().0);
                read_post(&mut peer).await;
                peer.get_mut().write_all(OK.as_bytes()).await.unwrap();
            };
            let send = req(Kind::Single);
            let ((), result) = tokio::join!(server, call(&base, &send, FAST, |_| {}));
            assert!(matches!(result, Outcome::Done(_)));
            poll.abort();
            assert_eq!(held.read(&mut [0; 1]).await.unwrap(), 0);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pooled_calls_do_not_reuse_auth_or_replay_an_uncertain_write() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Base::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            for first in [true, false] {
                assert_eq!(
                    read_post(&mut stream).await.contains("Bearer ticket"),
                    first
                );
                if first {
                    stream
                        .get_mut()
                        .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                        .await
                        .unwrap();
                }
            }
            // The second write reached the peer. Drop its reply and keep the listener
            // alive until the client returns, so an automatic replay can be detected.
            listener
        });
        let mut signed = req(Kind::Once);
        signed.headers.push((
            hyper::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer ticket"),
        ));
        assert!(matches!(
            call(&base, &signed, FAST, |_| {}).await,
            Outcome::Done(_)
        ));
        assert!(matches!(
            call(&base, &req(Kind::Once), FAST, |_| {}).await,
            Outcome::Uncertain(_)
        ));
        let listener = timeout(FAST.attempt, server).await.unwrap().unwrap();
        assert_eq!(
            listener.into_std().unwrap().accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "a second connection replayed the write"
        );
    }

    #[test]
    fn normalized_ports_preserve_origins_and_signed_download_paths() {
        let a = Base::parse("https://Example.org:443/api").unwrap();
        let b = Base::parse("https://example.org/").unwrap();
        assert!(a.same_origin(&b));
        assert!(!a.same_origin(&Base::parse("https://example.org:8443").unwrap()));
        let (local, path) = split_url("http://[::1]:9000/a%2Fb?sig=A+B%2F").unwrap();
        assert_eq!(local.host(), "::1");
        assert_eq!(local.authority(), "[::1]:9000");
        assert_eq!(path, "/a%2Fb?sig=A+B%2F");
        for bad in [
            "https://x:",
            "https://x:+443",
            "https://x:65536",
            "https://[::1]x:80",
            "https://x[::1]",
        ] {
            assert!(Base::parse(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn request_body_and_content_headers_survive_retry() {
        for (body, content_type) in [
            (None, None),
            (Some(Bytes::new()), Some("application/json")),
            (Some(Bytes::from(b"{}".to_vec())), Some("application/json")),
            (
                Some(Bytes::from_static(b"\0\x01\r\n\x7f")),
                Some("application/octet-stream"),
            ),
        ] {
            let (base, seen) = canned(vec![LIMIT, OK]).await;
            let mut request = req(Kind::Once);
            request.json = body.clone();
            if content_type == Some("application/octet-stream") {
                request.headers.push((
                    CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                ));
            }
            match call(&base, &request, FAST, |_| {}).await {
                Outcome::Done(response) => {
                    assert_eq!(response.header("content-length"), Some("2"));
                    assert_eq!(response.body.as_ref(), b"{}");
                }
                other => panic!("{other:?}"),
            }
            let expected = body.unwrap_or_default();
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            for sent in seen.iter() {
                let (head, sent_body) = sent.split_once("\r\n\r\n").unwrap();
                let lines: Vec<&str> = head.split("\r\n").collect();
                assert_eq!(lines[0], "POST /api/x HTTP/1.1");
                assert!(lines.contains(&format!("content-length: {}", expected.len()).as_str()));
                match content_type {
                    Some(kind) => {
                        assert!(lines.contains(&format!("content-type: {kind}").as_str()));
                    }
                    None => assert!(!head.contains("content-type:")),
                }
                assert_eq!(sent_body.as_bytes(), expected.as_ref());
            }
        }
    }

    #[tokio::test]
    async fn response_cap_applies_to_declared_and_chunked_bodies() {
        let (base, _) = canned(vec![OK]).await;
        let response = once(&base, &req(Kind::Read), 2, None).await.unwrap();
        assert_eq!(response.body.as_ref(), b"{}");
        let (base, _) = canned(vec![OK]).await;
        assert!(matches!(
            once(&base, &req(Kind::Read), 1, None).await,
            Err(Attempt::Unknown(why)) if why == "declared body over 1 bytes"
        ));
        let (base, _) = canned(vec![
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        ])
        .await;
        assert!(matches!(
            once(&base, &req(Kind::Read), 2, None).await,
            Err(Attempt::Unknown(why)) if why == "response body unreadable or over 2 bytes"
        ));
    }

    #[tokio::test]
    async fn buffered_responses_keep_all_data_and_require_a_complete_body() {
        let text = "0123456789".repeat(55_000);
        let (base, _) = canned(vec![format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{text}",
            text.len()
        )])
        .await;
        let response = once(&base, &req(Kind::Single), text.len(), None)
            .await
            .unwrap();
        assert_eq!(response.body.as_ref(), text.as_bytes());

        let chunks = format!(
            "HTTP/1.1 429 Limited\r\ntransfer-encoding: chunked\r\n\r\n{}",
            "1\r\nx\r\n".repeat(600)
        );
        let prefix = "x".repeat(600);
        let (base, _) = canned(vec![
            format!("{chunks}2\r\nyz\r\n0\r\nx-end: ok\r\n\r\n"),
            format!("{chunks}3\r\nxyz\r\n0\r\n\r\n"),
            format!("{chunks}2\r\nyz\r\n"),
            "HTTP/1.1 200 OK\r\ncontent-length: 602\r\n\r\npartial".to_string(),
            format!("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{prefix}xyz"),
        ])
        .await;
        let response = once(&base, &req(Kind::Single), 602, None).await.unwrap();
        assert_eq!(response.status, 429);
        assert_eq!(response.body.as_ref(), format!("{prefix}yz").as_bytes());
        for _ in 0..4 {
            assert!(matches!(
                once(&base, &req(Kind::Single), 602, None).await,
                Err(Attempt::Unknown(why)) if why == "response body unreadable or over 602 bytes"
            ));
        }
    }

    #[tokio::test]
    async fn large_undeclared_response_releases_frames_before_eof() {
        let first = Bytes::from(vec![b'a'; 512 * 1024]);
        let second = Bytes::from(vec![b'b'; 512 * 1024]);
        let frames = [first.clone(), second.clone(), Bytes::from_static(b"!")];
        let frames = frames.into_iter().enumerate().map(|(i, data)| {
            if i == 2 {
                assert!(first.is_unique() && second.is_unique());
            }
            Ok::<_, std::convert::Infallible>(hyper::body::Frame::data(data))
        });
        let stream = futures_util::stream::iter(frames);
        let response = hyper::Response::new(http_body_util::StreamBody::new(stream));
        let end = first.len() + second.len();
        let response = read_response(response, end + 1, None).await.unwrap();
        assert_eq!(&response.body[..first.len()], first.as_ref());
        assert_eq!(&response.body[first.len()..end], second.as_ref());
        assert_eq!(&response.body[end..], b"!");
    }

    #[tokio::test]
    async fn download_stream_excludes_redirect_bodies_and_stops_at_the_cap() {
        let (asset, _) = canned(vec![OK]).await;
        let (redirect, _) = canned(vec![format!(
            "HTTP/1.1 302 Found\r\nlocation: http://{}/file\r\ncontent-length: 2\r\n\r\nno",
            asset.authority()
        )])
        .await;
        let url = format!("http://{}/start", redirect.authority());
        let bytes = download_from(&url, 2, Base::is_loopback).await.unwrap();
        assert_eq!(bytes, b"{}");

        let (asset, _) = canned(vec![
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n2\r\nab\r\n1\r\nc\r\n0\r\n\r\n",
        ])
        .await;
        let url = format!("http://{}/large", asset.authority());
        let mut saved = Vec::new();
        let result = download_into(&url, 2, &Base::is_loopback, &mut |chunk| {
            saved.extend_from_slice(chunk);
            Ok(())
        })
        .await;
        assert!(result.unwrap_err().contains("over 2 bytes"));
        assert_eq!(saved, b"ab");
    }

    #[test]
    fn base_urls_are_checked() {
        assert!(Base::parse("https://discord.com/api/v10").is_ok());
        assert!(Base::parse("http://127.0.0.1:9/x").unwrap().is_loopback());
        assert!(Base::parse("http://[::1]:9").is_ok());
        assert!(Base::parse("http://localhost:9").is_ok());
        for bad in [
            "http://example.com/api",
            "https://u:p@discord.com",
            "https://discord.com/?q=1",
            "https://discord.com/#f",
            "ftp://x",
            "https://:80",
            "http://[::1]evil.com/x",
            "https://[::1]extra",
            "https://[localhost]:443",
            "https://bad]host/path",
            "https://::1/path",
            "http://::1:8080/path",
            "https://discord.com:0/api",
        ] {
            assert!(Base::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(
            Base::parse("https://h:8443/a/").unwrap().authority(),
            "h:8443"
        );
    }

    #[tokio::test]
    async fn rate_limit_is_waited_out_and_writes_are_not_repeated_after_5xx() {
        let (base, hits) = canned(vec![LIMIT, OK]).await;
        assert!(matches!(
            call(&base, &req(Kind::Once), FAST, |_| {}).await,
            Outcome::Done(_)
        ));
        assert_eq!(hits.lock().unwrap().len(), 2);
        let (base, hits) = canned(vec![FIVE, OK]).await;
        assert!(matches!(
            call(&base, &req(Kind::Once), FAST, |_| {}).await,
            Outcome::Uncertain(_)
        ));
        assert_eq!(hits.lock().unwrap().len(), 1);
        let (base, _) = canned(vec![FIVE, OK]).await;
        assert!(matches!(
            call(&base, &req(Kind::Idempotent), FAST, |_| {}).await,
            Outcome::Done(_)
        ));
        let (base, _) = canned(vec![FOUR]).await;
        match call(&base, &req(Kind::Read), FAST, |_| {}).await {
            Outcome::Rejected(r) => assert_eq!(r.status, 403),
            other => panic!("{other:?}"),
        }
        // A retried write whose first attempt may have landed is never reported as rejected.
        let (base, hits) = canned(vec![FIVE, FOUR]).await;
        assert!(matches!(
            call(&base, &req(Kind::Idempotent), FAST, |_| {}).await,
            Outcome::Uncertain(_)
        ));
        assert_eq!(hits.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn dropped_connection_is_uncertain_and_long_limits_are_reported() {
        let (base, _) = canned(vec![""]).await;
        assert!(matches!(
            call(&base, &req(Kind::Once), FAST, |_| {}).await,
            Outcome::Uncertain(_)
        ));
        let (base, _) = canned(vec![
            "HTTP/1.1 429 X\r\ncontent-length: 18\r\nconnection: close\r\n\r\n{\"retry_after\":90}",
        ])
        .await;
        match call(&base, &req(Kind::Once), FAST, |_| {}).await {
            Outcome::RateLimited(d) => assert_eq!(d, Duration::from_secs(90)),
            other => panic!("{other:?}"),
        }
        // A delay too long for a `Duration`, in the header or the body, is reported, not a panic.
        let (base, _) = canned(vec![
            "HTTP/1.1 429 X\r\nretry-after: 1e20\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            "HTTP/1.1 429 X\r\ncontent-length: 20\r\nconnection: close\r\n\r\n{\"retry_after\":1e20}",
        ])
        .await;
        for _ in 0..2 {
            match call(&base, &req(Kind::Once), FAST, |_| {}).await {
                Outcome::RateLimited(d) => assert!(d > MAX_RETRY_AFTER, "{d:?}"),
                other => panic!("{other:?}"),
            }
        }
        // Keep an ephemeral port bound but not listening. A refused loopback connection can
        // take longer than FAST's deadline on Windows, so let the connect deadline fire first.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed = Base::parse(&format!("http://{}", socket.local_addr().unwrap())).unwrap();
        let policy = Policy {
            attempt: CONNECT_TIMEOUT + FAST.attempt,
            attempts: 1,
            ..FAST
        };
        let outcome = call(&closed, &req(Kind::Once), policy, |_| {}).await;
        assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
    }
}
