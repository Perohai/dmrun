//! Embedded loopback HTTP + WebSocket bridge server (`feature = "loopback"`).
//!
//! Designed for embedding inside `dmrun-client` without pulling in axum, tower,
//! hyper, SQLite, Cranelift, or VM dependencies.
//!
//! Security model:
//! - Binds strictly to `127.0.0.1:0` (ephemeral OS-assigned loopback port).
//! - Generates a cryptographically random 32-hex-char per-session `auth_token`.
//! - Requires `?token=<auth_token>`, `Authorization: Bearer <auth_token>`,
//!   `X-DMRun-Token: <auth_token>`, or session `HttpOnly` cookie on every
//!   HTTP API and WebSocket upgrade; unauthorized requests receive `401`.
//! - Never places BYOND passwords or hashes in URLs, CLI args, or logs.
//! - Exposes `ad_active: Arc<AtomicBool>` synchronized with [`ReadyGate`] so
//!   the native WebView can scope HTTPS subframe allowance strictly to when the
//!   BYOND ad gate is active.

use std::collections::VecDeque;
use std::fmt;
use std::io::Read as _;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dmrun_dmi::icon_frame::{self, FrameCache};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc as tokio_mpsc, watch, Notify};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::WebSocketStream;

use crate::ad_gate::{AdCooldownTracker, AdPolicy};
use crate::http_preload::Packages;
use crate::profiles::{Credentials, Lease};
use crate::static_cache::StaticCache;
use crate::transport::{BridgeCacheEntry, BridgeOut, BridgeSink, BridgeWireCaps, CLOSE};
use crate::{run_session, CacheSessions, InputCmd, SessionCache, SessionOptions, EMPTY_SKIN};

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const AUTH_COOKIE_NAME: &str = "dmrun_bridge_token";
const MAX_KEEPALIVE_REQUESTS: usize = 256;
const KEEPALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BATCH_QUERY: usize = 7000;
const MAX_META_BATCH_PATHS: usize = 256;
const MAX_ATLAS_BATCH_PATHS: usize = 48;
const MAX_ATLAS_BATCH_BYTES: usize = 8 * 1024 * 1024;
const MAX_META_BATCH_BYTES: usize = 4 * 1024 * 1024;
const ATLAS_BATCH_MIME: &str = "application/vnd.dmrun.atlas-batch";
const MAX_QUEUED_VIEWS: usize = 4;
const MAX_UI_BULK_MSGS: usize = 2048;
const MAX_UI_BULK_BYTES: usize = 16 * 1024 * 1024;
const WS_BATCH_MAX_FRAMES: usize = 32;
const WS_BATCH_MAX_BYTES: usize = 128 * 1024;
const WS_BULK_SLICE_MSGS: usize = 16;
const WS_BULK_SLICE_BYTES: usize = 64 * 1024;

/// In-memory BYOND credentials for [`LoopbackBridge`].
///
/// Secrets (`password`, `password_hash`) are never placed on command lines,
/// URLs, or debug logs.
#[derive(Clone)]
pub enum LoopbackAuth {
    /// Ephemeral BYOND Guest connection.
    Guest,
    /// Named connection without Hub certificate credentials (e.g. local/private servers).
    Named {
        key: String,
        cid: String,
        is_member: Option<bool>,
    },
    /// Authenticated BYOND account with precomputed `key_id`, optional Hub session
    /// `key_secret` (`KeyBlob+0x18`), and `PwordCrypt` Level 2 hash.
    ByondAccount {
        key: String,
        key_id: u32,
        key_secret: Option<u32>,
        password_hash: String,
        is_member: Option<bool>,
    },
    /// Raw BYOND account credentials held in memory; logs in via Hub `0x0088`
    /// if `key_id` is omitted, or computes `pword_crypt_level2` directly.
    ByondPassword {
        key: String,
        password: String,
        key_id: Option<u32>,
        is_member: Option<bool>,
    },
}

impl fmt::Debug for LoopbackAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Guest => write!(f, "LoopbackAuth::Guest"),
            Self::Named { key, is_member, .. } => f
                .debug_struct("LoopbackAuth::Named")
                .field("key", key)
                .field("is_member", is_member)
                .finish(),
            Self::ByondAccount {
                key,
                key_id,
                key_secret,
                is_member,
                ..
            } => f
                .debug_struct("LoopbackAuth::ByondAccount")
                .field("key", key)
                .field("key_id", key_id)
                .field(
                    "key_secret",
                    if key_secret.is_some() {
                        &"<redacted>"
                    } else {
                        &"None"
                    },
                )
                .field("password_hash", &"<redacted>")
                .field("is_member", is_member)
                .finish(),
            Self::ByondPassword {
                key,
                key_id,
                is_member,
                ..
            } => f
                .debug_struct("LoopbackAuth::ByondPassword")
                .field("key", key)
                .field("password", &"<redacted>")
                .field("key_id", key_id)
                .field("is_member", is_member)
                .finish(),
        }
    }
}

impl LoopbackAuth {
    fn build_lease(&self) -> anyhow::Result<Lease> {
        match self {
            Self::Guest => Ok(Credentials::claim_guest()),
            Self::Named {
                key,
                cid,
                is_member,
            } => Ok(Credentials::claim_named_with_member(key, cid, *is_member)),
            Self::ByondAccount {
                key,
                key_id,
                key_secret,
                password_hash,
                is_member,
            } => Lease::byond_account_with_secret(
                key,
                *key_id,
                *key_secret,
                password_hash.clone(),
                *is_member,
            ),
            Self::ByondPassword {
                key,
                password,
                key_id,
                is_member,
            } => {
                if let Some(id) = key_id {
                    let hash = dmrun_protocol::byond_auth::pword_crypt_level2(password);
                    Lease::byond_account(key, *id, hash, *is_member)
                } else {
                    let login = dmrun_protocol::byond_auth::login_byond_account_default(
                        key,
                        password,
                        Duration::from_secs(10),
                    )
                    .map_err(anyhow::Error::msg)?;
                    let id = login.key_id.unwrap_or(0);
                    let member = is_member.or(login.is_member);
                    Lease::byond_account_with_secret(
                        &login.key,
                        id,
                        login.key_secret,
                        login.password_hash,
                        member,
                    )
                }
            }
        }
    }
}

/// Configuration for an embedded [`LoopbackBridge`] instance.
#[derive(Clone)]
pub struct LoopbackConfig {
    /// Target BYOND server (`host:port`, `byond://host:port`, or `byond://BYOND.world.<id>`).
    pub upstream: String,
    /// In-memory authentication credentials.
    pub auth: LoopbackAuth,
    /// Optional explicit HTTP `preload_rsc` URL override.
    pub preload_rsc: Option<url::Url>,
    /// Build-time compiled or custom BYOND ad gate policy.
    pub ad_policy: AdPolicy,
    /// Optional shared cooldown tracker across reconnections.
    pub cooldown: Option<Arc<AdCooldownTracker>>,
    /// Whether to enable the on-disk static resource cache (default `true`).
    pub static_cache: bool,
    /// Optional root directory override for the on-disk static resource cache
    /// (`DMRUN_BRIDGE_CACHE_DIR` still takes precedence when set).
    pub static_cache_dir: Option<PathBuf>,
    /// Skip the BYOND ad splash gate when reconnecting within an already-open
    /// desktop session on the same BYOND server.
    pub same_session_reconnect: bool,
}

impl LoopbackConfig {
    pub fn new(upstream: impl Into<String>, auth: LoopbackAuth) -> Self {
        Self {
            upstream: upstream.into(),
            auth,
            preload_rsc: None,
            ad_policy: AdPolicy::compiled(),
            cooldown: None,
            static_cache: true,
            static_cache_dir: None,
            same_session_reconnect: false,
        }
    }
}

struct SharedState {
    upstream: String,
    auth: LoopbackAuth,
    auth_token: String,
    boot_ms: u64,
    ad_policy: AdPolicy,
    cooldown: Option<Arc<AdCooldownTracker>>,
    ad_active: Arc<AtomicBool>,
    same_session_reconnect: bool,
    preload_rsc: Option<url::Url>,
    packages: Arc<Packages>,
    static_cache: Option<StaticCache>,
    resource_root: PathBuf,
    caches: CacheSessions,
    cache_notify: Arc<Notify>,
    frame_cache: Arc<Mutex<FrameCache>>,
    shutdown: Arc<AtomicBool>,
    _resource_tempdir: tempfile::TempDir,
}

/// Running embedded loopback HTTP + WebSocket bridge for `dmrun-client`.
pub struct LoopbackBridge {
    addr: SocketAddr,
    auth_token: String,
    ad_active: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    shutdown_tx: Option<watch::Sender<bool>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl LoopbackBridge {
    /// Start a new embedded loopback bridge bound to `127.0.0.1:0`.
    pub fn start(config: LoopbackConfig) -> anyhow::Result<Self> {
        let std_listener = StdTcpListener::bind("127.0.0.1:0")?;
        std_listener.set_nonblocking(true)?;
        let addr = std_listener.local_addr()?;

        let token_bytes: [u8; 16] = rand::random();
        let auth_token = hex_lower(&token_bytes);
        let boot_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let static_cache = if config.static_cache {
            StaticCache::for_upstream_in(config.static_cache_dir.as_deref(), &config.upstream)
                .unwrap_or(None)
        } else {
            None
        };
        let resource_tempdir = static_cache
            .as_ref()
            .and_then(|cache| cache.sessions_tempdir().ok())
            .map_or_else(tempfile::tempdir, Ok)?;
        let resource_root = resource_tempdir.path().to_owned();

        let ad_active = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let shared = Arc::new(SharedState {
            upstream: config.upstream,
            auth: config.auth,
            auth_token: auth_token.clone(),
            boot_ms,
            ad_policy: config.ad_policy,
            cooldown: config.cooldown,
            ad_active: Arc::clone(&ad_active),
            same_session_reconnect: config.same_session_reconnect,
            preload_rsc: config.preload_rsc,
            packages: Arc::new(Packages::default()),
            static_cache,
            resource_root,
            caches: CacheSessions::default(),
            cache_notify: Arc::new(Notify::new()),
            frame_cache: Arc::new(Mutex::new(FrameCache::new())),
            shutdown: Arc::clone(&shutdown),
            _resource_tempdir: resource_tempdir,
        });

        let join = std::thread::Builder::new()
            .name("dmrun-loopback-bridge".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        eprintln!("[loopback-bridge] failed to build tokio runtime: {err}");
                        return;
                    }
                };
                rt.block_on(async move {
                    let listener = match TcpListener::from_std(std_listener) {
                        Ok(l) => l,
                        Err(err) => {
                            eprintln!("[loopback-bridge] failed to adopt listener: {err}");
                            return;
                        }
                    };
                    loop {
                        tokio::select! {
                            biased;
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                            accepted = listener.accept() => {
                                match accepted {
                                    Ok((stream, _peer)) => {
                                        let state = Arc::clone(&shared);
                                        let mut conn_shutdown = shutdown_rx.clone();
                                        tokio::spawn(async move {
                                            let _ = handle_connection(stream, state, &mut conn_shutdown).await;
                                        });
                                    }
                                    Err(err) => {
                                        if shared.shutdown.load(Ordering::Acquire) {
                                            break;
                                        }
                                        eprintln!("[loopback-bridge] accept error: {err}");
                                        tokio::time::sleep(Duration::from_millis(20)).await;
                                    }
                                }
                            }
                        }
                    }
                });
            })?;

        Ok(Self {
            addr,
            auth_token,
            ad_active,
            shutdown,
            shutdown_tx: Some(shutdown_tx),
            join: Some(join),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    pub fn ws_url(&self) -> String {
        format!(
            "ws://127.0.0.1:{}/ws?token={}",
            self.addr.port(),
            self.auth_token
        )
    }

    pub fn auth_token(&self) -> &str {
        &self.auth_token
    }

    /// Live atomic flag reflecting whether the BYOND ad gate is currently active.
    ///
    /// Native WebView hosts can read this flag to allow `https://www.byond.com/...`
    /// subframes ONLY while the ad splash is showing.
    pub fn ad_active(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.ad_active)
    }

    pub fn is_ad_active(&self) -> bool {
        self.ad_active.load(Ordering::Acquire)
    }

    /// Gracefully shut down the loopback listener and active sessions.
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.ad_active.store(false, Ordering::Release);
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for LoopbackBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

struct ParsedRequest {
    method: String,
    target: String,
    path: String,
    query: String,
    http_11: bool,
    headers: Vec<(String, String)>,
}

impl ParsedRequest {
    fn wants_keep_alive(&self) -> bool {
        if let Some(conn) = self.header("connection") {
            if conn
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("close"))
            {
                return false;
            }
            if conn
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("keep-alive"))
            {
                return true;
            }
        }
        self.http_11
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn query_param(&self, name: &str) -> Option<String> {
        let normalized = icon_frame::sanitize_query(&self.query);
        normalized.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == name).then(|| dmrun_core::encoding::url_decode(v))
        })
    }

    fn cookie(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("cookie"))
            .find_map(|(_, val)| {
                val.split(';').find_map(|part| {
                    let (k, v) = part.trim().split_once('=')?;
                    (k.trim() == name).then_some(v.trim())
                })
            })
    }

    fn is_authorized(&self, expected_token: &str) -> bool {
        if let Some(tok) = self.query_param("token") {
            if constant_time_eq(tok.as_bytes(), expected_token.as_bytes()) {
                return true;
            }
        }
        if let Some(auth) = self.header("authorization") {
            if let Some(bearer) = auth
                .strip_prefix("Bearer ")
                .or_else(|| auth.strip_prefix("bearer "))
            {
                if constant_time_eq(bearer.trim().as_bytes(), expected_token.as_bytes()) {
                    return true;
                }
            }
        }
        if let Some(tok) = self.header("x-dmrun-token") {
            if constant_time_eq(tok.trim().as_bytes(), expected_token.as_bytes()) {
                return true;
            }
        }
        if let Some(cookie) = self.cookie(AUTH_COOKIE_NAME) {
            if constant_time_eq(cookie.as_bytes(), expected_token.as_bytes()) {
                return true;
            }
        }
        false
    }
}

async fn read_http_request(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<ParsedRequest>> {
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP header exceeds limit",
            ));
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head = std::str::from_utf8(&buf[..header_end]).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF8 HTTP header")
    })?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "missing request line")
    })?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("/").to_owned();
    let version = parts.next().unwrap_or("HTTP/1.1");
    let http_11 = version.eq_ignore_ascii_case("HTTP/1.1");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target.clone(), String::new()),
    };

    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    buf.drain(..header_end + 4);

    Ok(Some(ParsedRequest {
        method,
        target,
        path,
        query,
        http_11,
        headers,
    }))
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, String)],
    body: &[u8],
    keep_alive: bool,
    head_only: bool,
) -> std::io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Connection: {conn}\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !head_only && !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

fn parse_loopback_ws_caps(req: &ParsedRequest) -> (BridgeWireCaps, bool) {
    let caps = BridgeWireCaps {
        compact_views: req.query_param("appearances").as_deref() == Some("cache")
            || req.query_param("compact").as_deref() == Some("1"),
        layer_cache: req.query_param("layers").as_deref() == Some("cache")
            || req.query_param("layer_cache").as_deref() == Some("1"),
        order_runs: req.query_param("order").as_deref() == Some("runs")
            || req.query_param("order_runs").as_deref() == Some("1"),
        pose_deltas: req.query_param("poses").as_deref() == Some("1")
            || req.query_param("pose_deltas").as_deref() == Some("1"),
    };
    let view = req.query_param("view");
    let view_fallback = req.query_param("view_fallback");
    let allow_deltas = view.as_deref() == Some("delta")
        || view_fallback.as_deref() == Some("delta")
        || req.query_param("view_delta").as_deref() == Some("1");
    (caps, allow_deltas)
}

/// Fast zero-allocation extractor for the `"t":"<kind>"` field on outbound bridge JSON.
fn fast_msg_type(msg: &str) -> Option<&str> {
    let idx = msg.find("\"t\"")?;
    let after = msg[idx + 3..].trim_start().strip_prefix(':')?.trim_start();
    let rest = after.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}

#[derive(Default)]
struct LoopbackQueueInner {
    events: VecDeque<String>,
    views: VecDeque<String>,
    latest_statpanels: Option<String>,
    latest_verbs: Option<String>,
    ui_bulk: VecDeque<String>,
    ui_bulk_bytes: usize,
    waiting_for_full: bool,
    needs_full_resync: bool,
    closed: bool,
}

impl LoopbackQueueInner {
    fn has_pending(&self) -> bool {
        !self.events.is_empty()
            || !self.views.is_empty()
            || self.latest_statpanels.is_some()
            || self.latest_verbs.is_some()
            || !self.ui_bulk.is_empty()
    }

    /// Pop one prioritized batch (events -> views -> latest statpanels/verbs -> sliced UI bulk)
    /// so heavy chat/statpanel bursts never starve map updates or prompt/winget replies.
    fn drain_batch(&mut self, out: &mut Vec<String>) -> bool {
        out.clear();
        let mut bytes = 0usize;
        while let Some(msg) = self.events.pop_front() {
            if msg == CLOSE {
                out.push(msg);
                return true;
            }
            bytes += msg.len();
            out.push(msg);
            if out.len() >= WS_BATCH_MAX_FRAMES || bytes >= WS_BATCH_MAX_BYTES {
                return false;
            }
        }
        while let Some(msg) = self.views.pop_front() {
            bytes += msg.len();
            out.push(msg);
            if out.len() >= WS_BATCH_MAX_FRAMES || bytes >= WS_BATCH_MAX_BYTES {
                return false;
            }
        }
        if let Some(msg) = self.latest_statpanels.take() {
            bytes += msg.len();
            out.push(msg);
        }
        if let Some(msg) = self.latest_verbs.take() {
            bytes += msg.len();
            out.push(msg);
        }
        let mut bulk_msgs = 0usize;
        let mut bulk_bytes = 0usize;
        while bulk_msgs < WS_BULK_SLICE_MSGS
            && bulk_bytes < WS_BULK_SLICE_BYTES
            && out.len() < WS_BATCH_MAX_FRAMES
            && bytes < WS_BATCH_MAX_BYTES
        {
            let Some(msg) = self.ui_bulk.pop_front() else {
                break;
            };
            self.ui_bulk_bytes = self.ui_bulk_bytes.saturating_sub(msg.len());
            bulk_msgs += 1;
            bulk_bytes += msg.len();
            bytes += msg.len();
            out.push(msg);
        }
        false
    }
}

struct LoopbackWsQueue {
    inner: Mutex<LoopbackQueueInner>,
    notify: Notify,
    cache_notify: Option<Arc<Notify>>,
}

impl LoopbackWsQueue {
    fn new(cache_notify: Option<Arc<Notify>>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::default(),
            notify: Notify::new(),
            cache_notify,
        })
    }

    fn close(&self) {
        let mut q = self.inner.lock().unwrap();
        q.closed = true;
        drop(q);
        self.notify.notify_waiters();
    }

    async fn next_batch(&self, out: &mut Vec<String>) -> Option<bool> {
        loop {
            let notified = self.notify.notified();
            {
                let mut q = self.inner.lock().unwrap();
                if q.has_pending() {
                    let is_close = q.drain_batch(out);
                    return Some(is_close);
                }
                if q.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

struct TokioWsSink {
    queue: Arc<LoopbackWsQueue>,
    caps: BridgeWireCaps,
}

impl BridgeSink for TokioWsSink {
    fn send(&self, msg: String) -> Result<(), std::sync::mpsc::SendError<String>> {
        let mut q = self.queue.inner.lock().unwrap();
        if q.closed {
            return Err(std::sync::mpsc::SendError(msg));
        }
        if msg == CLOSE {
            q.events.push_back(msg);
        } else {
            match fast_msg_type(&msg) {
                Some("view") => {
                    q.waiting_for_full = false;
                    q.needs_full_resync = false;
                    q.views.clear();
                    q.views.push_back(msg);
                }
                Some("view_delta") => {
                    if !q.waiting_for_full {
                        if q.views.len() >= MAX_QUEUED_VIEWS {
                            q.views.clear();
                            q.waiting_for_full = true;
                            q.needs_full_resync = true;
                        } else {
                            q.views.push_back(msg);
                        }
                    }
                }
                Some("statpanels") => {
                    q.latest_statpanels = Some(msg);
                }
                Some("verbs") => {
                    q.latest_verbs = Some(msg);
                }
                Some("browse" | "output" | "msg") => {
                    let len = msg.len();
                    while !q.ui_bulk.is_empty()
                        && (q.ui_bulk.len() >= MAX_UI_BULK_MSGS
                            || q.ui_bulk_bytes.saturating_add(len) > MAX_UI_BULK_BYTES)
                    {
                        if let Some(dropped) = q.ui_bulk.pop_front() {
                            q.ui_bulk_bytes = q.ui_bulk_bytes.saturating_sub(dropped.len());
                        }
                    }
                    q.ui_bulk_bytes = q.ui_bulk_bytes.saturating_add(len);
                    q.ui_bulk.push_back(msg);
                }
                Some("winset" | "winclone") if !q.ui_bulk.is_empty() => {
                    q.ui_bulk_bytes = q.ui_bulk_bytes.saturating_add(msg.len());
                    q.ui_bulk.push_back(msg);
                }
                _ => {
                    q.events.push_back(msg);
                }
            }
        }
        drop(q);
        self.queue.notify.notify_one();
        if let Some(cn) = &self.queue.cache_notify {
            cn.notify_waiters();
        }
        Ok(())
    }

    fn wire_caps(&self) -> BridgeWireCaps {
        self.caps
    }

    fn waiting_for_full(&self) -> bool {
        self.queue.inner.lock().unwrap().waiting_for_full
    }

    fn take_needs_full_resync(&self) -> bool {
        let mut q = self.queue.inner.lock().unwrap();
        std::mem::take(&mut q.needs_full_resync)
    }

    fn notify_cache(&self) {
        if let Some(cn) = &self.queue.cache_notify {
            cn.notify_waiters();
        }
    }
}

fn is_atlas_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("dmi") || e.eq_ignore_ascii_case("png"))
}

fn parse_batch_paths(query: &str, max_paths: usize) -> Result<Vec<String>, u16> {
    if query.len() > MAX_BATCH_QUERY {
        return Err(413);
    }
    let mut paths = Vec::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        if part.starts_with("token=") {
            continue;
        }
        let Some(raw) = part.strip_prefix("path=") else {
            return Err(400);
        };
        if paths.len() >= max_paths {
            return Err(413);
        }
        let path = path_decode(raw);
        if path.split('/').any(|seg| matches!(seg, "" | "." | ".."))
            || path.contains(['\\', ':'])
            || path.chars().any(char::is_control)
            || !is_atlas_path(Path::new(&path))
        {
            return Err(400);
        }
        paths.push(path);
    }
    if paths.is_empty() {
        return Err(400);
    }
    Ok(paths)
}

fn build_atlas_batch(root: &Path, paths: Vec<String>) -> Vec<u8> {
    let mut out = Vec::new();
    for rel in paths {
        let start = out.len();
        out.extend_from_slice(&[0u8; 4]);
        let Some(path) = dmrun_core::media_path::safe_join(root, &rel, true)
            .filter(|p| is_atlas_path(p) && p.is_file())
        else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if out.len().saturating_add(bytes.len()) > MAX_ATLAS_BATCH_BYTES {
            continue;
        }
        let Ok(len) = u32::try_from(bytes.len()) else {
            continue;
        };
        out[start..start + 4].copy_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&bytes);
    }
    out
}

fn build_meta_batch(root: &Path, paths: Vec<String>) -> Vec<u8> {
    let mut out = vec![b'{'];
    let mut seen = dmrun_core::fast::HashSet::default();
    for rel in paths {
        if !seen.insert(rel.clone()) {
            continue;
        }
        let Some(path) = dmrun_core::media_path::safe_join(root, &rel, true)
            .filter(|p| is_atlas_path(p) && p.is_file())
        else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(meta) = icon_frame::dmi_meta_bytes(&bytes) else {
            continue;
        };
        let Ok(key) = serde_json::to_vec(&rel) else {
            continue;
        };
        if out.len() + key.len() + meta.len() + 3 > MAX_META_BATCH_BYTES {
            continue;
        }
        if out.len() > 1 {
            out.push(b',');
        }
        out.extend_from_slice(&key);
        out.push(b':');
        out.extend_from_slice(meta.as_bytes());
    }
    out.push(b'}');
    out
}

fn content_type_for_path(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("dmi" | "png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("ogg") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("mp3") => "audio/mpeg",
        Some("flac") => "audio/flac",
        Some("mid" | "midi") => "audio/midi",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("json") => "application/json",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn path_decode(raw: &str) -> String {
    raw.split('/')
        .map(icon_frame::percent_decode)
        .collect::<Vec<_>>()
        .join("/")
}

async fn read_file_async(path: PathBuf) -> std::io::Result<Vec<u8>> {
    tokio::task::spawn_blocking(move || std::fs::read(&path))
        .await
        .map_err(std::io::Error::other)?
}

async fn handle_connection(
    mut stream: TcpStream,
    state: Arc<SharedState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let mut read_buf = Vec::with_capacity(1024);

    for _ in 0..MAX_KEEPALIVE_REQUESTS {
        let req = match tokio::time::timeout(
            KEEPALIVE_IDLE_TIMEOUT,
            read_http_request(&mut stream, &mut read_buf),
        )
        .await
        {
            Ok(Ok(Some(req))) => req,
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(err)) => return Err(err),
            Err(_) => return Ok(()),
        };

        let keep_alive = req.wants_keep_alive() && !state.shutdown.load(Ordering::Acquire);
        let head_only = req.method.eq_ignore_ascii_case("HEAD");

        if req.method.eq_ignore_ascii_case("OPTIONS") {
            let extra = vec![
                ("Access-Control-Allow-Methods", "GET, OPTIONS".to_owned()),
                (
                    "Access-Control-Allow-Headers",
                    "Authorization, Content-Type, X-DMRun-Token".to_owned(),
                ),
                ("Cache-Control", "no-store".to_owned()),
            ];
            write_response(
                &mut stream,
                "204 No Content",
                "text/plain",
                &extra,
                b"",
                keep_alive,
                true,
            )
            .await?;
            if !keep_alive {
                return Ok(());
            }
            continue;
        }

        if (req.method.eq_ignore_ascii_case("GET") || head_only)
            && req.path == "/dmrun-storage-iframe"
        {
            let extra = vec![
                ("Cache-Control", "public, max-age=3600".to_owned()),
                ("Access-Control-Allow-Origin", "*".to_owned()),
            ];
            write_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &extra,
                dmrun_protocol::byond_ui::TGUI_STORAGE_IFRAME_HTML.as_bytes(),
                keep_alive,
                head_only,
            )
            .await?;
            if !keep_alive {
                return Ok(());
            }
            continue;
        }

        if !req.is_authorized(&state.auth_token) {
            let extra = vec![("Cache-Control", "no-store".to_owned())];
            return write_response(
                &mut stream,
                "401 Unauthorized",
                "application/json",
                &extra,
                br#"{"error":"unauthorized"}"#,
                false,
                head_only,
            )
            .await;
        }

        let is_ws_upgrade = req
            .header("upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
        if is_ws_upgrade && (req.path == "/ws" || req.path == "/") {
            return handle_websocket(stream, req, state, shutdown_rx).await;
        }

        if !req.method.eq_ignore_ascii_case("GET") && !head_only {
            return write_response(
                &mut stream,
                "405 Method Not Allowed",
                "text/plain",
                &[("Allow", "GET, OPTIONS".to_owned())],
                b"method not allowed",
                false,
                head_only,
            )
            .await;
        }

        let auth_cookie = format!(
            "{AUTH_COOKIE_NAME}={}; Path=/; HttpOnly; SameSite=Lax",
            state.auth_token
        );

        if req.path == "/status" {
            let body = json!({
                "name": state.upstream,
                "upstream": state.upstream,
                "boot": state.boot_ms,
                "bridge": true,
                "ad_active": state.ad_active.load(Ordering::Acquire),
            })
            .to_string();
            let extra = vec![
                ("Cache-Control", "no-cache".to_owned()),
                ("Set-Cookie", auth_cookie),
            ];
            write_response(
                &mut stream,
                "200 OK",
                "application/json",
                &extra,
                body.as_bytes(),
                keep_alive,
                head_only,
            )
            .await?;
        } else if req.path == "/skin" {
            let extra = vec![
                ("Cache-Control", "no-cache".to_owned()),
                ("Set-Cookie", auth_cookie),
            ];
            write_response(
                &mut stream,
                "200 OK",
                "application/json",
                &extra,
                EMPTY_SKIN.as_bytes(),
                keep_alive,
                head_only,
            )
            .await?;
        } else if req.path == "/rsc-batch" {
            match parse_batch_paths(&req.query, MAX_ATLAS_BATCH_PATHS) {
                Ok(paths) => {
                    let root = state.resource_root.clone();
                    let body = tokio::task::spawn_blocking(move || build_atlas_batch(&root, paths))
                        .await
                        .map_err(std::io::Error::other)?;
                    write_response(
                        &mut stream,
                        "200 OK",
                        ATLAS_BATCH_MIME,
                        &[("Cache-Control", "no-cache".to_owned())],
                        &body,
                        keep_alive,
                        head_only,
                    )
                    .await?;
                }
                Err(code) => {
                    let status = if code == 413 {
                        "413 Payload Too Large"
                    } else {
                        "400 Bad Request"
                    };
                    write_response(
                        &mut stream,
                        status,
                        "text/plain",
                        &[("Cache-Control", "no-store".to_owned())],
                        b"invalid batch request",
                        keep_alive,
                        head_only,
                    )
                    .await?;
                }
            }
        } else if req.path == "/meta-batch" {
            match parse_batch_paths(&req.query, MAX_META_BATCH_PATHS) {
                Ok(paths) => {
                    let root = state.resource_root.clone();
                    let body = tokio::task::spawn_blocking(move || build_meta_batch(&root, paths))
                        .await
                        .map_err(std::io::Error::other)?;
                    write_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        &[("Cache-Control", "no-cache".to_owned())],
                        &body,
                        keep_alive,
                        head_only,
                    )
                    .await?;
                }
                Err(code) => {
                    let status = if code == 413 {
                        "413 Payload Too Large"
                    } else {
                        "400 Bad Request"
                    };
                    write_response(
                        &mut stream,
                        status,
                        "text/plain",
                        &[("Cache-Control", "no-store".to_owned())],
                        b"invalid batch request",
                        keep_alive,
                        head_only,
                    )
                    .await?;
                }
            }
        } else if let Some(rest) = req.path.strip_prefix("/rsc/") {
            let rel = path_decode(rest);
            let Some(path) = dmrun_core::media_path::safe_join(&state.resource_root, &rel, true)
                .filter(|p| p.is_file())
            else {
                write_response(
                    &mut stream,
                    "404 Not Found",
                    "text/plain",
                    &[("Cache-Control", "no-store".to_owned())],
                    b"not found",
                    keep_alive,
                    head_only,
                )
                .await?;
                if !keep_alive {
                    return Ok(());
                }
                continue;
            };
            let bytes = read_file_async(path).await?;
            let extra = vec![
                ("Cache-Control", "private, max-age=3600".to_owned()),
                ("Set-Cookie", auth_cookie),
            ];
            write_response(
                &mut stream,
                "200 OK",
                content_type_for_path(&rel),
                &extra,
                &bytes,
                keep_alive,
                head_only,
            )
            .await?;
        } else if let Some(rest) = req.path.strip_prefix("/meta/") {
            if icon_frame::selects_icon_frame(&req.target) {
                write_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain",
                    &[("Cache-Control", "no-store".to_owned())],
                    b"frame selector not allowed on /meta",
                    keep_alive,
                    head_only,
                )
                .await?;
            } else {
                let rel = path_decode(rest);
                let Some(path) =
                    dmrun_core::media_path::safe_join(&state.resource_root, &rel, true)
                        .filter(|p| p.is_file())
                else {
                    write_response(
                        &mut stream,
                        "404 Not Found",
                        "text/plain",
                        &[("Cache-Control", "no-store".to_owned())],
                        b"not found",
                        keep_alive,
                        head_only,
                    )
                    .await?;
                    if !keep_alive {
                        return Ok(());
                    }
                    continue;
                };
                // Decode DMI metadata on the blocking pool so Tokio workers stay responsive.
                let meta = tokio::task::spawn_blocking(move || {
                    let bytes = std::fs::read(&path).ok()?;
                    icon_frame::dmi_meta_bytes(&bytes).ok()
                })
                .await
                .map_err(std::io::Error::other)?;
                match meta {
                    Some(meta_json) => {
                        write_response(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            &[("Cache-Control", "private, max-age=3600".to_owned())],
                            meta_json.as_bytes(),
                            keep_alive,
                            head_only,
                        )
                        .await?;
                    }
                    None => {
                        write_response(
                            &mut stream,
                            "404 Not Found",
                            "text/plain",
                            &[("Cache-Control", "no-store".to_owned())],
                            b"not found",
                            keep_alive,
                            head_only,
                        )
                        .await?;
                    }
                }
            }
        } else if let Some(rest) = req.path.strip_prefix("/rgba/") {
            if icon_frame::selects_icon_frame(&req.target) {
                write_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain",
                    &[("Cache-Control", "no-store".to_owned())],
                    b"frame selector not allowed on /rgba",
                    keep_alive,
                    head_only,
                )
                .await?;
            } else {
                let rel = path_decode(rest);
                let Some(path) =
                    dmrun_core::media_path::safe_join(&state.resource_root, &rel, true)
                        .filter(|p| p.is_file())
                else {
                    write_response(
                        &mut stream,
                        "404 Not Found",
                        "text/plain",
                        &[("Cache-Control", "no-store".to_owned())],
                        b"not found",
                        keep_alive,
                        head_only,
                    )
                    .await?;
                    if !keep_alive {
                        return Ok(());
                    }
                    continue;
                };
                // Decode PNG pixels on the blocking pool so Tokio workers stay responsive.
                let raw = tokio::task::spawn_blocking(move || {
                    let bytes = std::fs::read(&path).ok()?;
                    icon_frame::raw_rgba_bytes(&bytes).ok()
                })
                .await
                .map_err(std::io::Error::other)?;
                match raw {
                    Some(raw) => {
                        write_response(
                            &mut stream,
                            "200 OK",
                            "application/octet-stream",
                            &[("Cache-Control", "private, max-age=3600".to_owned())],
                            &raw,
                            keep_alive,
                            head_only,
                        )
                        .await?;
                    }
                    None => {
                        write_response(
                            &mut stream,
                            "404 Not Found",
                            "text/plain",
                            &[("Cache-Control", "no-store".to_owned())],
                            b"not found",
                            keep_alive,
                            head_only,
                        )
                        .await?;
                    }
                }
            }
        } else if let Some(rest) = req.path.strip_prefix("/cache/") {
            let decoded_rest = path_decode(rest);
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut wait_ms = 2u64;
            let entry = loop {
                let notified = state.cache_notify.notified();
                match SessionCache::open(&state.caches, &decoded_rest) {
                    Ok(Some(BridgeCacheEntry::Unpublished)) => {
                        let now = Instant::now();
                        if state.shutdown.load(Ordering::Acquire) || now >= deadline {
                            break None;
                        }
                        let rem = deadline.saturating_duration_since(now);
                        let step = Duration::from_millis(wait_ms).min(rem);
                        tokio::select! {
                            _ = notified => {}
                            _ = tokio::time::sleep(step) => {
                                wait_ms = (wait_ms * 2).min(25);
                            }
                        }
                    }
                    Ok(entry) => break entry,
                    Err(_) => break None,
                }
            };

            match entry {
                Some(BridgeCacheEntry::Icon(path)) => {
                    if icon_frame::selects_icon_frame(&req.target) {
                        let frame_cache = Arc::clone(&state.frame_cache);
                        let query = req.query.clone();
                        let tile = tokio::task::spawn_blocking(move || {
                            icon_frame::render_frame(&frame_cache, &path, &query)
                        })
                        .await
                        .ok()
                        .flatten();
                        match tile {
                            Some(tile) => {
                                let etag = format!("\"{}\"", tile.version);
                                if req.header("if-none-match").is_some_and(|v| v.trim() == etag) {
                                    let extra = vec![
                                        ("ETag", etag),
                                        ("Cache-Control", "private, max-age=3600".to_owned()),
                                    ];
                                    write_response(
                                        &mut stream,
                                        "304 Not Modified",
                                        "image/png",
                                        &extra,
                                        b"",
                                        keep_alive,
                                        true,
                                    )
                                    .await?;
                                } else {
                                    let extra = vec![
                                        ("ETag", etag),
                                        ("Cache-Control", "private, max-age=3600".to_owned()),
                                    ];
                                    write_response(
                                        &mut stream,
                                        "200 OK",
                                        "image/png",
                                        &extra,
                                        &tile.bytes,
                                        keep_alive,
                                        head_only,
                                    )
                                    .await?;
                                }
                            }
                            None => {
                                write_response(
                                    &mut stream,
                                    "404 Not Found",
                                    "text/plain",
                                    &[("Cache-Control", "no-store".to_owned())],
                                    b"not found",
                                    keep_alive,
                                    head_only,
                                )
                                .await?;
                            }
                        }
                    } else {
                        let bytes = read_file_async(path).await?;
                        write_response(
                            &mut stream,
                            "200 OK",
                            "image/png",
                            &[("Cache-Control", "private, max-age=3600".to_owned())],
                            &bytes,
                            keep_alive,
                            head_only,
                        )
                        .await?;
                    }
                }
                Some(BridgeCacheEntry::File(mut file)) => {
                    let bytes = tokio::task::spawn_blocking(move || {
                        let mut data = Vec::new();
                        file.read_to_end(&mut data)?;
                        Ok::<_, std::io::Error>(data)
                    })
                    .await
                    .map_err(std::io::Error::other)??;
                    let cache_ctl = if decoded_rest
                        .rsplit('/')
                        .next()
                        .is_some_and(|leaf| leaf.eq_ignore_ascii_case("asset_data.json"))
                    {
                        "no-store"
                    } else {
                        "private, max-age=3600"
                    };
                    write_response(
                        &mut stream,
                        "200 OK",
                        content_type_for_path(&decoded_rest),
                        &[("Cache-Control", cache_ctl.to_owned())],
                        &bytes,
                        keep_alive,
                        head_only,
                    )
                    .await?;
                }
                _ => {
                    write_response(
                        &mut stream,
                        "404 Not Found",
                        "text/plain",
                        &[("Cache-Control", "no-store".to_owned())],
                        b"not found",
                        keep_alive,
                        head_only,
                    )
                    .await?;
                }
            }
        } else {
            write_response(
                &mut stream,
                "404 Not Found",
                "text/plain",
                &[("Cache-Control", "no-store".to_owned())],
                b"not found",
                keep_alive,
                head_only,
            )
            .await?;
        }

        if !keep_alive {
            return Ok(());
        }
    }
    Ok(())
}

async fn handle_websocket(
    mut stream: TcpStream,
    req: ParsedRequest,
    state: Arc<SharedState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> std::io::Result<()> {
    let Some(ws_key) = req.header("sec-websocket-key") else {
        return write_response(
            &mut stream,
            "400 Bad Request",
            "text/plain",
            &[("Cache-Control", "no-store".to_owned())],
            b"missing Sec-WebSocket-Key",
            false,
            false,
        )
        .await;
    };
    let accept = derive_accept_key(ws_key.as_bytes());
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\
         Set-Cookie: {AUTH_COOKIE_NAME}={}; Path=/; HttpOnly; SameSite=Lax\r\n\
         \r\n",
        state.auth_token
    );
    stream.write_all(handshake.as_bytes()).await?;
    stream.flush().await?;

    let ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
    let (mut ws_sink, mut ws_stream) = ws.split();

    let (caps, allow_deltas) = parse_loopback_ws_caps(&req);

    let lease = match state.auth.build_lease() {
        Ok(lease) => lease,
        Err(err) => {
            let msg = json!({"t": "denied", "reason": "auth_failed", "message": err.to_string()})
                .to_string();
            let _ = ws_sink.send(WsMessage::Text(msg.into())).await;
            let _ = ws_sink.send(WsMessage::Close(None)).await;
            return Ok(());
        }
    };

    let queue = LoopbackWsQueue::new(Some(Arc::clone(&state.cache_notify)));
    let bridge_out = BridgeOut::new(TokioWsSink {
        queue: Arc::clone(&queue),
        caps,
    });
    let (in_tx, in_rx) = channel::<InputCmd>();
    let session_wake = in_tx.clone();

    let upstream = state.upstream.clone();
    let root = state.resource_root.clone();
    let caches = state.caches.clone();
    let static_cache = state.static_cache.clone();
    let packages = state.packages.clone();
    let opts = SessionOptions {
        allow_deltas,
        preload_rsc: state.preload_rsc.clone(),
        ad_policy: state.ad_policy.clone(),
        cooldown: state.cooldown.clone(),
        ad_active: Some(Arc::clone(&state.ad_active)),
        is_member_override: None,
        same_session_reconnect: state.same_session_reconnect,
        http_preload_use_env_proxy: true,
        ..SessionOptions::default()
    };

    let _session_thread = std::thread::Builder::new()
        .name("dmrun-loopback-session".into())
        .spawn(move || {
            run_session(
                upstream,
                lease,
                bridge_out,
                in_rx,
                session_wake,
                root,
                caches,
                static_cache,
                packages,
                opts,
            );
        });

    // Split inbound reader and outbound writer into independent tasks so heavy
    // outbound bursts can never starve incoming player clicks, movement, or topics.
    let (pong_tx, mut pong_rx) = tokio_mpsc::channel::<Vec<u8>>(8);
    let mut reader_shutdown = shutdown_rx.clone();
    let reader_in_tx = in_tx.clone();
    let reader_queue = Arc::clone(&queue);
    let reader_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = reader_shutdown.changed() => {
                    if *reader_shutdown.borrow() {
                        break;
                    }
                }
                inbound = ws_stream.next() => {
                    match inbound {
                        Some(Ok(WsMessage::Text(text))) => {
                            if reader_in_tx.send(InputCmd::Message(text.to_string())).is_err() {
                                break;
                            }
                        }
                        Some(Ok(WsMessage::Ping(payload))) => {
                            let _ = pong_tx.try_send(payload.to_vec());
                        }
                        Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => {
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        let _ = reader_in_tx.send(InputCmd::Close);
        reader_queue.close();
    });

    let mut batch = Vec::with_capacity(WS_BATCH_MAX_FRAMES);
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = ws_sink.send(WsMessage::Close(None)).await;
                    break;
                }
            }
            Some(payload) = pong_rx.recv() => {
                if ws_sink.send(WsMessage::Pong(payload.into())).await.is_err() {
                    break;
                }
            }
            next = queue.next_batch(&mut batch) => {
                match next {
                    Some(is_close) => {
                        let mut failed = false;
                        for msg in batch.drain(..) {
                            if msg == CLOSE {
                                let _ = ws_sink.feed(WsMessage::Close(None)).await;
                                break;
                            }
                            if ws_sink.feed(WsMessage::Text(msg.into())).await.is_err() {
                                failed = true;
                                break;
                            }
                        }
                        if failed || ws_sink.flush().await.is_err() || is_close {
                            break;
                        }
                    }
                    None => {
                        let _ = ws_sink.send(WsMessage::Close(None)).await;
                        break;
                    }
                }
            }
        }
    }

    queue.close();
    let _ = in_tx.send(InputCmd::Close);
    reader_task.abort();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dmrun_protocol::byond::{runsub_decrypt, runsub_encrypt};
    use dmrun_protocol::byond_client::{encode_plain_frame, le_u32};
    use std::io::{Read, Write};
    use std::net::TcpStream as StdTcpStream;

    fn http_get(addr: SocketAddr, target: &str, auth_header: Option<&str>) -> (String, Vec<u8>) {
        let mut sock = StdTcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let auth = auth_header
            .map(|h| format!("Authorization: {h}\r\n"))
            .unwrap_or_default();
        write!(
            sock,
            "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{auth}\r\n"
        )
        .unwrap();
        let mut raw = Vec::new();
        sock.read_to_end(&mut raw).unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        (
            String::from_utf8(raw[..split].to_vec()).unwrap(),
            raw[split..].to_vec(),
        )
    }

    #[test]
    fn loopback_bridge_enforces_token_and_serves_status_skin_and_ws() {
        let upstream = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let upstream_addr = upstream.local_addr().unwrap().to_string();

        // Spawn minimal mock BYOND 516 upstream that completes handshake, receives auth,
        // sends 0x003b + 0x00cd, and expects 0x00b7 READY (since loopback target is exempt from ads).
        let server = std::thread::spawn(move || {
            let (mut sock, _) = upstream.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut handshake = [0u8; 26];
            sock.read_exact(&mut handshake).unwrap();
            let seed = le_u32(&handshake[12..]).unwrap();
            let base = seed.wrapping_add(276 << 16).wrapping_add(516);
            let mut reply = vec![4, 2, 0, 0, 234, 1, 0, 0, 1, 1, 1];
            reply.extend(0x71bd_632fu32.wrapping_neg().to_le_bytes());
            reply.extend([0; 8]);
            sock.write_all(&encode_plain_frame(1, &runsub_encrypt(&reply, base)).unwrap())
                .unwrap();

            // Read 0x001a auth.
            let mut hdr = [0u8; 6];
            sock.read_exact(&mut hdr).unwrap();
            assert_eq!(&hdr[2..4], &[0, 0x1a]);
            let auth_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
            sock.read_exact(&mut vec![0u8; auth_len]).unwrap();

            // Send 0x00cd entry boundary -> bridge should send 0x0069 + 0x00b7 READY immediately.
            sock.write_all(&encode_plain_frame(0x00cd, &runsub_encrypt(&[], base)).unwrap())
                .unwrap();

            let mut saw_ready = false;
            for _ in 0..4 {
                sock.read_exact(&mut hdr).unwrap();
                let kind = u16::from_be_bytes([hdr[2], hdr[3]]);
                let len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
                let mut enc = vec![0u8; len];
                sock.read_exact(&mut enc).unwrap();
                let _ = runsub_decrypt(&enc, base).unwrap();
                if kind == 0x00b7 {
                    saw_ready = true;
                    break;
                }
            }
            assert!(saw_ready, "loopback target must send 0x00b7 READY immediately");
            // Send a display message so the WS client observes live bridged traffic.
            let msg = b"Welcome to mock BYOND!\0";
            sock.write_all(&encode_plain_frame(0x0027, &runsub_encrypt(msg, base)).unwrap())
                .unwrap();
            std::thread::sleep(Duration::from_millis(100));
        });

        let mut cfg = LoopbackConfig::new(&upstream_addr, LoopbackAuth::Guest);
        cfg.static_cache = false;
        let mut bridge = LoopbackBridge::start(cfg).unwrap();
        assert_eq!(bridge.auth_token().len(), 32);
        assert!(bridge.addr().ip().is_loopback());
        assert!(!bridge.is_ad_active());

        // 1. Unauthorized requests are rejected with 401.
        let (h_unauth, _) = http_get(bridge.addr(), "/status", None);
        assert!(h_unauth.starts_with("HTTP/1.1 401"), "{h_unauth}");
        let (h_bad, _) = http_get(bridge.addr(), "/skin?token=deadbeef", None);
        assert!(h_bad.starts_with("HTTP/1.1 401"), "{h_bad}");

        // 2. Authorized requests via query param AND Bearer header succeed.
        let (h_status, b_status) = http_get(
            bridge.addr(),
            &format!("/status?token={}", bridge.auth_token()),
            None,
        );
        assert!(h_status.starts_with("HTTP/1.1 200"), "{h_status}");
        let status_json: serde_json::Value = serde_json::from_slice(&b_status).unwrap();
        assert_eq!(status_json["bridge"], true);
        assert_eq!(status_json["ad_active"], false);

        let (h_skin, b_skin) = http_get(
            bridge.addr(),
            "/skin",
            Some(&format!("Bearer {}", bridge.auth_token())),
        );
        assert!(h_skin.starts_with("HTTP/1.1 200"), "{h_skin}");
        assert_eq!(b_skin, EMPTY_SKIN.as_bytes());

        // 3. Authorized WebSocket receives bridged messages from mock BYOND server.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (mut ws, _resp) = tokio_tungstenite::connect_async(bridge.ws_url())
                .await
                .unwrap();
            let mut saw_welcome = false;
            for _ in 0..8 {
                let frame = tokio::time::timeout(Duration::from_secs(2), ws.next())
                    .await
                    .unwrap();
                if let Some(Ok(WsMessage::Text(text))) = frame {
                    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if v["t"] == "msg" && v["text"].as_str().is_some_and(|s| s.contains("Welcome"))
                    {
                        saw_welcome = true;
                        break;
                    }
                }
            }
            assert!(saw_welcome, "WS client should receive bridged BYOND 0x0027 text");
            let _ = ws.close(None).await;
        });

        server.join().unwrap();
        bridge.shutdown();
    }

    #[test]
    fn loopback_ws_caps_and_bounded_backpressure_preserve_events_and_trigger_resync() {
        let make_req = |query: &str| ParsedRequest {
            method: "GET".to_owned(),
            target: format!("/ws?{query}"),
            path: "/ws".to_owned(),
            query: query.to_owned(),
            http_11: true,
            headers: Vec::new(),
        };
        let d_req = make_req("token=abc&view=delta&appearances=cache&layers=cache&order=runs&poses=1");
        let w_req = make_req("token=abc&view=bin&view_fallback=delta&appearances=cache&layers=cache&order=runs&poses=1");
        let (dc, dd) = parse_loopback_ws_caps(&d_req);
        let (wc, wd) = parse_loopback_ws_caps(&w_req);
        assert!(dd && dc.compact_views && dc.layer_cache && dc.order_runs && dc.pose_deltas);
        assert!(wd && wc.compact_views && wc.layer_cache && wc.order_runs && wc.pose_deltas);

        // Stalled client backpressure: drop excess views -> waiting_for_full + resync,
        // coalesce statpanels latest-wins, and preserve 100% of chat/output messages.
        let queue = LoopbackWsQueue::new(None);
        let out = BridgeOut::new(TokioWsSink {
            queue: Arc::clone(&queue),
            caps: dc,
        });
        for tick in 0..12usize {
            let _ = out.send(format!(r#"{{"t":"view_delta","tick":{tick},"atoms":[]}}"#));
            for s in 0..2 {
                let _ = out.send(format!(r#"{{"t":"statpanels","tick":{tick},"sub":{s}}}"#));
            }
            for c in 0..3 {
                let _ = out.send(format!(r#"{{"t":"output","text":"chat_{tick}_{c}"}}"#));
            }
        }
        let mut views = 0usize;
        let mut stats = Vec::new();
        let mut chats = 0usize;
        let mut batch = Vec::new();
        {
            let mut inner = queue.inner.lock().unwrap();
            while inner.has_pending() {
                let _ = inner.drain_batch(&mut batch);
                for msg in batch.drain(..) {
                    if msg.contains("\"view_delta\"") {
                        views += 1;
                    } else if msg.contains("\"statpanels\"") {
                        stats.push(msg);
                    } else if msg.contains("\"output\"") {
                        chats += 1;
                    }
                }
            }
        }
        assert_eq!(views, 0, "overflowed view deltas must drop into waiting_for_full");
        assert_eq!(stats.len(), 1, "statpanels must coalesce latest-wins");
        assert!(stats[0].contains("\"tick\":11") && stats[0].contains("\"sub\":1"));
        assert_eq!(chats, 36, "reliable output/chat messages must never be dropped");
        assert!(out.take_needs_full_resync(), "draining after view overflow must request a full resync");
        assert!(!out.take_needs_full_resync(), "take_needs_full_resync must clear the flag");
    }
}
