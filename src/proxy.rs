use crate::db;
use crate::oauth;
use crate::proxy_translate::{
    anthropic_final_events, anthropic_to_cloudcode, cloudcode_sse_frame_to_anthropic_events,
    cloudcode_sse_frame_to_openai_chunks, cloudcode_to_anthropic, cloudcode_to_openai,
    estimate_tokens_from_json, gemini_to_cloudcode_envelope, is_claude_model, live_model_ids,
    openai_done_chunk, openai_to_cloudcode, resolve_model_alias, unwrap_cloudcode_response,
    AnthropicStreamState, OpenAiStreamState,
};
use crate::types::{Account, AccountTier};
use anyhow::{Context, Result};
use bytes::Bytes;
use chrono::Utc;
use futures::StreamExt;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{HeaderMap, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

const UPSTREAM_BASES: [&str; 2] = [
    "https://daily-cloudcode-pa.googleapis.com/v1internal",
    "https://cloudcode-pa.googleapis.com/v1internal",
];
const ANTIGRAVITY_UA: &str = "antigravity/2.36.0 darwin/arm64";
const FALLBACK_PROJECT_ID: &str = "silver-orbit-5m7qc";
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_LOGS: usize = 100;
const COOLDOWN_STEPS_SECS: [u64; 4] = [60, 300, 1800, 7200];
const STICKY_TTL_SECS: u64 = 600;
const MAX_ROTATIONS_PER_REQ: usize = 4;

type BoxBody = http_body_util::combinators::BoxBody<Bytes, Infallible>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyConfig {
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub lan_access: bool,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub model_aliases: HashMap<String, String>,
    #[serde(default)]
    pub idle_timeout_secs: u64,
    #[serde(default)]
    pub max_logs: Option<usize>,
    #[serde(default)]
    pub pinned_account: Option<String>,
    #[serde(default)]
    pub strict_pin: bool,
}

fn default_port() -> u16 {
    8045
}

fn normalize_pin_email(email: Option<String>) -> Option<String> {
    email
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

fn normalize_pin(email: Option<String>, strict: bool) -> (Option<String>, bool) {
    match normalize_pin_email(email) {
        Some(e) => (Some(e), strict),
        None => (None, false),
    }
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            port: 8045,
            lan_access: false,
            api_key: String::new(),
            model_aliases: HashMap::new(),
            idle_timeout_secs: 0,
            max_logs: None,
            pinned_account: None,
            strict_pin: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyCooldownEntry {
    pub email: String,
    pub reason: String,
    pub remaining_secs: u64,
    pub failures: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyLogEntry {
    pub id: u64,
    pub ts_ms: i64,
    pub method: String,
    pub path: String,
    pub format: String,
    pub requested_model: String,
    pub resolved_model: String,
    pub account_email: Option<String>,
    pub status: u16,
    pub latency_ms: u64,
    pub stream: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyStatusPayload {
    pub running: bool,
    pub bind_addr: String,
    pub port: u16,
    pub lan_access: bool,
    pub api_key_set: bool,
    pub total_requests: u64,
    pub total_errors: u64,
    pub total_retries: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cooldown_count: usize,
    pub uptime_secs: u64,
    pub model_aliases: HashMap<String, String>,
    pub recent_logs: Vec<ProxyLogEntry>,
    pub eligible_accounts: usize,
    pub available_models: Vec<String>,
    pub idle_timeout_secs: u64,
    pub idle_remaining_secs: Option<u64>,
    pub cooldowns: Vec<ProxyCooldownEntry>,
    #[serde(default)]
    pub pinned_account: Option<String>,
    #[serde(default)]
    pub strict_pin: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub unchanged: bool,
}

#[derive(Debug, Clone)]
struct CooldownEntry {
    email: String,
    reason: String,
    until: Instant,
    strikes: usize,
}

#[derive(Debug, Clone)]
struct StickyEntry {
    account_id: String,
    expires_at: Instant,
}

struct ProxyMetrics {
    config: ProxyConfig,
    running: bool,
    bind_addr: String,
    started_at: Option<Instant>,
    last_activity_at: Option<Instant>,
    eligible_accounts: usize,
    total_requests: u64,
    total_errors: u64,
    total_retries: u64,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    next_log_id: u64,
    revision: u64,
    recent_logs: VecDeque<ProxyLogEntry>,
    cooldowns: HashMap<String, CooldownEntry>,
    sticky_sessions: HashMap<String, StickyEntry>,
    rr_cursor: usize,
}

impl ProxyMetrics {
    fn new(config: ProxyConfig) -> Self {
        Self {
            bind_addr: if config.lan_access {
                "0.0.0.0".to_string()
            } else {
                "127.0.0.1".to_string()
            },
            config,
            running: false,
            started_at: None,
            last_activity_at: None,
            eligible_accounts: 0,
            total_requests: 0,
            total_errors: 0,
            total_retries: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            next_log_id: 1,
            revision: 1,
            recent_logs: VecDeque::with_capacity(MAX_LOGS),
            cooldowns: HashMap::new(),
            sticky_sessions: HashMap::new(),
            rr_cursor: 0,
        }
    }

    fn effective_max_logs(&self, override_cap: Option<usize>) -> usize {
        override_cap
            .or(self.config.max_logs)
            .unwrap_or(MAX_LOGS)
            .clamp(10, 200)
    }

    fn bump_revision(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }

    fn available_models_list(&self) -> Vec<String> {
        let mut ids: Vec<String> = live_model_ids();
        for k in self.config.model_aliases.keys() {
            if !ids.iter().any(|existing| existing.eq_ignore_ascii_case(k)) {
                ids.push(k.clone());
            }
        }
        ids
    }

    fn snapshot_since(&mut self, since_seq: Option<u64>, max_logs: Option<usize>) -> ProxyStatusPayload {
        let now = Instant::now();
        let before_cd = self.cooldowns.len();
        self.cooldowns.retain(|_, v| v.until > now);
        if self.cooldowns.len() != before_cd {
            self.bump_revision();
        }
        self.sticky_sessions.retain(|_, v| v.expires_at > now);

        let idle_remaining_secs = if self.running && self.config.idle_timeout_secs > 0 {
            let base = self.last_activity_at.or(self.started_at).unwrap_or(now);
            let elapsed = now.saturating_duration_since(base).as_secs();
            Some(self.config.idle_timeout_secs.saturating_sub(elapsed))
        } else {
            None
        };

        let mut cooldowns: Vec<ProxyCooldownEntry> = self
            .cooldowns
            .values()
            .map(|c| ProxyCooldownEntry {
                email: c.email.clone(),
                reason: c.reason.clone(),
                remaining_secs: c.until.saturating_duration_since(now).as_secs(),
                failures: c.strikes as u32,
            })
            .collect();
        cooldowns.sort_by(|a, b| a.email.cmp(&b.email));

        let unchanged = since_seq == Some(self.revision);
        let cap = self.effective_max_logs(max_logs);
        let (available_models, recent_logs) = if unchanged {
            (Vec::new(), Vec::new())
        } else {
            (
                self.available_models_list(),
                self.recent_logs.iter().take(cap).cloned().collect(),
            )
        };

        ProxyStatusPayload {
            running: self.running,
            bind_addr: self.bind_addr.clone(),
            port: self.config.port,
            lan_access: self.config.lan_access,
            api_key_set: !self.config.api_key.trim().is_empty(),
            total_requests: self.total_requests,
            total_errors: self.total_errors,
            total_retries: self.total_retries,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cached_tokens: self.cached_tokens,
            cooldown_count: cooldowns.len(),
            uptime_secs: self
                .started_at
                .filter(|_| self.running)
                .map(|s| s.elapsed().as_secs())
                .unwrap_or(0),
            model_aliases: self.config.model_aliases.clone(),
            recent_logs,
            eligible_accounts: self.eligible_accounts,
            available_models,
            idle_timeout_secs: self.config.idle_timeout_secs,
            idle_remaining_secs,
            cooldowns,
            pinned_account: self.config.pinned_account.clone(),
            strict_pin: self.config.strict_pin,
            revision: self.revision,
            unchanged,
        }
    }

    fn snapshot(&mut self) -> ProxyStatusPayload {
        self.snapshot_since(None, None)
    }

    fn touch_activity(&mut self) {
        self.last_activity_at = Some(Instant::now());
    }

    fn push_log(&mut self, mut entry: ProxyLogEntry) {
        entry.id = self.next_log_id;
        self.next_log_id = self.next_log_id.saturating_add(1);
        self.total_requests = self.total_requests.saturating_add(1);
        if entry.status >= 400 {
            self.total_errors = self.total_errors.saturating_add(1);
        }
        self.input_tokens = self.input_tokens.saturating_add(entry.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(entry.output_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(entry.cached_tokens);
        let cap = self.effective_max_logs(None);
        while self.recent_logs.len() >= cap {
            self.recent_logs.pop_back();
        }
        self.recent_logs.push_front(entry);
        self.bump_revision();
    }

    fn mark_cooldown(&mut self, account_id: &str, email: &str, reason: &str) {
        let now = Instant::now();
        let entry = self
            .cooldowns
            .entry(account_id.to_string())
            .or_insert(CooldownEntry {
                email: email.to_string(),
                reason: reason.to_string(),
                until: now,
                strikes: 0,
            });
        let idx = entry.strikes.min(COOLDOWN_STEPS_SECS.len() - 1);
        let secs = COOLDOWN_STEPS_SECS[idx];
        entry.email = email.to_string();
        entry.reason = reason.to_string();
        entry.until = now + Duration::from_secs(secs);
        entry.strikes = entry.strikes.saturating_add(1);
        self.bump_revision();
    }

    fn clear_cooldown(&mut self, account_id: &str) {
        if self.cooldowns.remove(account_id).is_some() {
            self.bump_revision();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    mtime: Option<std::time::SystemTime>,
    len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DbCacheKey {
    db: Option<FileStamp>,
    wal: Option<FileStamp>,
}

fn file_stamp(path: &std::path::Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        mtime: meta.modified().ok(),
        len: meta.len(),
    })
}

fn db_wal_path(db_path: &std::path::Path) -> PathBuf {
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    PathBuf::from(wal)
}

fn db_cache_key(db_path: &std::path::Path) -> DbCacheKey {
    DbCacheKey {
        db: file_stamp(db_path),
        wal: file_stamp(&db_wal_path(db_path)),
    }
}

#[derive(Default)]
struct AccountCache {
    accounts: Vec<Account>,
    loaded_at: Option<Instant>,
    db_key: Option<DbCacheKey>,
}

impl AccountCache {
    fn invalidate(&mut self) {
        self.loaded_at = None;
        self.db_key = None;
    }

    fn get_or_load(&mut self, db_path: &std::path::Path) -> Result<Vec<Account>> {
        let key = db_cache_key(db_path);
        let fresh = self
            .loaded_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
            && self.db_key == Some(key);
        if fresh {
            return Ok(self.accounts.clone());
        }
        let loaded = db::load_accounts(db_path)?;
        self.accounts = loaded.clone();
        self.loaded_at = Some(Instant::now());
        self.db_key = Some(key);
        Ok(loaded)
    }
}

#[derive(Clone)]
struct SharedProxyState {
    metrics: Arc<Mutex<ProxyMetrics>>,
    account_cache: Arc<Mutex<AccountCache>>,
    db_path: PathBuf,
    http: reqwest::Client,
}

#[derive(Clone)]
pub struct ProxyManager {
    metrics: Arc<Mutex<ProxyMetrics>>,
    account_cache: Arc<Mutex<AccountCache>>,
    db_path: Arc<Mutex<Option<PathBuf>>>,
    shutdown_tx: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl Default for ProxyManager {
    fn default() -> Self {
        Self::new()
    }
}

fn is_account_proxy_usable(a: &Account) -> bool {
    a.status.is_ready() && !a.is_token_corrupt() && !a.token.refresh_token.trim().is_empty()
}

fn count_eligible_accounts(
    db_path: &std::path::Path,
    pinned_account: Option<&str>,
    strict_pin: bool,
) -> usize {
    if strict_pin {
        if let Some(pinned) = pinned_account {
            return db::load_accounts(db_path)
                .map(|accounts| {
                    usize::from(
                        accounts
                            .iter()
                            .any(|a| a.email.eq_ignore_ascii_case(pinned) && is_account_proxy_usable(a)),
                    )
                })
                .unwrap_or(0);
        }
    }
    db::count_eligible_accounts(db_path).unwrap_or(0)
}

impl ProxyManager {
    pub fn new() -> Self {
        Self {
            metrics: Arc::new(Mutex::new(ProxyMetrics::new(ProxyConfig::default()))),
            account_cache: Arc::new(Mutex::new(AccountCache::default())),
            db_path: Arc::new(Mutex::new(None)),
            shutdown_tx: Arc::new(Mutex::new(None)),
            task: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn start(
        &self,
        config: ProxyConfig,
        db_path: PathBuf,
        http: reqwest::Client,
    ) -> Result<ProxyStatusPayload> {
        self.stop().await;

        let bind_host = if config.lan_access {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };
        let addr: SocketAddr = format!("{bind_host}:{}", config.port)
            .parse()
            .context("Invalid proxy bind address")?;
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("Failed to bind reverse proxy on {addr}"))?;
        let actual_port = listener.local_addr()?.port();

        let mut cfg = config;
        cfg.port = actual_port;
        let (norm_pin, norm_strict) = normalize_pin(cfg.pinned_account.take(), cfg.strict_pin);
        cfg.pinned_account = norm_pin;
        cfg.strict_pin = norm_strict;
        let idle_timeout_secs = cfg.idle_timeout_secs;
        let eligible = count_eligible_accounts(&db_path, cfg.pinned_account.as_deref(), cfg.strict_pin);
        *self.db_path.lock().unwrap() = Some(db_path.clone());
        self.account_cache.lock().unwrap().invalidate();

        {
            let now = Instant::now();
            let mut m = self.metrics.lock().unwrap();
            m.config = cfg;
            m.bind_addr = bind_host.to_string();
            m.running = true;
            m.started_at = Some(now);
            m.last_activity_at = Some(now);
            m.eligible_accounts = eligible;
            m.bump_revision();
        }

        let (tx, mut rx) = oneshot::channel::<()>();
        *self.shutdown_tx.lock().unwrap() = Some(tx);

        let shared = SharedProxyState {
            metrics: Arc::clone(&self.metrics),
            account_cache: Arc::clone(&self.account_cache),
            db_path,
            http,
        };
        let metrics_for_exit = Arc::clone(&self.metrics);

        let handle = tokio::spawn(async move {
            let tick_secs = idle_timeout_secs.clamp(1, 5);
            let mut idle_tick = tokio::time::interval(Duration::from_secs(tick_secs));
            idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = &mut rx => {
                        break;
                    }
                    _ = idle_tick.tick(), if idle_timeout_secs > 0 => {
                        let timed_out = {
                            let m = metrics_for_exit.lock().unwrap();
                            let base = m.last_activity_at.or(m.started_at);
                            base.is_some_and(|t| t.elapsed().as_secs() >= idle_timeout_secs)
                        };
                        if timed_out {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            continue;
                        };
                        let io = TokioIo::new(stream);
                        let st = shared.clone();
                        tokio::spawn(async move {
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let st_inner = st.clone();
                                async move { Ok::<_, Infallible>(handle_http(st_inner, req).await) }
                            });
                            let _ = hyper_util::server::conn::auto::Builder::new(
                                hyper_util::rt::TokioExecutor::new(),
                            )
                            .serve_connection(io, svc)
                            .await;
                        });
                    }
                }
            }
            let mut m = metrics_for_exit.lock().unwrap();
            m.running = false;
            m.bump_revision();
        });

        *self.task.lock().unwrap() = Some(handle);
        Ok(self.status())
    }

    pub async fn stop(&self) -> ProxyStatusPayload {
        if let Some(tx) = self.shutdown_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let handle = self.task.lock().unwrap().take();
        if let Some(h) = handle {
            let _ = h.await;
        }
        let mut m = self.metrics.lock().unwrap();
        if m.running {
            m.running = false;
            m.bump_revision();
        }
        m.snapshot()
    }

    pub fn status(&self) -> ProxyStatusPayload {
        self.status_since(None, None)
    }

    pub fn status_since(
        &self,
        since_seq: Option<u64>,
        max_logs: Option<usize>,
    ) -> ProxyStatusPayload {
        let maybe_db = self.db_path.lock().unwrap().clone();
        if let Some(ref p) = maybe_db {
            if let Ok((db_pin, db_strict)) = db::get_proxy_pin(p) {
                let (norm_pin, norm_strict) = normalize_pin(db_pin, db_strict);
                let mut m = self.metrics.lock().unwrap();
                if m.config.pinned_account != norm_pin || m.config.strict_pin != norm_strict {
                    m.config.pinned_account = norm_pin;
                    m.config.strict_pin = norm_strict;
                    m.bump_revision();
                }
            }
            let (pinned_now, strict_now) = {
                let m = self.metrics.lock().unwrap();
                (m.config.pinned_account.clone(), m.config.strict_pin)
            };
            let eligible = count_eligible_accounts(p, pinned_now.as_deref(), strict_now);
            let mut m = self.metrics.lock().unwrap();
            if m.eligible_accounts != eligible {
                m.eligible_accounts = eligible;
                m.bump_revision();
            }
        }
        self.metrics.lock().unwrap().snapshot_since(since_seq, max_logs)
    }

    pub async fn set_pin(&self, email: Option<String>, strict: bool) -> ProxyStatusPayload {
        let (norm_pin, norm_strict) = normalize_pin(email, strict);
        let maybe_db = self.db_path.lock().unwrap().clone();
        if let Some(ref p) = maybe_db {
            let _ = db::set_proxy_pin(p, norm_pin.as_deref(), norm_strict);
        }
        self.invalidate_account_cache();
        let eligible = maybe_db
            .as_deref()
            .map(|p| count_eligible_accounts(p, norm_pin.as_deref(), norm_strict));
        let mut m = self.metrics.lock().unwrap();
        m.config.pinned_account = norm_pin;
        m.config.strict_pin = norm_strict;
        if let Some(e) = eligible {
            m.eligible_accounts = e;
        }
        m.bump_revision();
        m.snapshot()
    }

    pub fn clear_logs(&self) -> ProxyStatusPayload {
        let mut m = self.metrics.lock().unwrap();
        m.recent_logs.clear();
        m.bump_revision();
        m.snapshot()
    }

    pub fn invalidate_account_cache(&self) {
        self.account_cache.lock().unwrap().invalidate();
    }

    pub fn reset_cooldowns(&self) -> ProxyStatusPayload {
        self.invalidate_account_cache();
        let mut m = self.metrics.lock().unwrap();
        m.cooldowns.clear();
        m.bump_revision();
        m.snapshot()
    }
}

fn with_cors(mut resp: Response<BoxBody>) -> Response<BoxBody> {
    let h = resp.headers_mut();
    h.insert("access-control-allow-origin", HeaderValue::from_static("*"));
    h.insert("access-control-allow-headers", HeaderValue::from_static("*"));
    h.insert("access-control-allow-methods", HeaderValue::from_static("*"));
    resp
}

fn json_response(status: StatusCode, body: &Value) -> Response<BoxBody> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(Full::new(Bytes::from(bytes)).boxed());
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    with_cors(resp)
}

fn error_response(status: StatusCode, format: &str, message: &str) -> Response<BoxBody> {
    let body = match format {
        "anthropic" => json!({
            "type": "error",
            "error": {
                "type": if status == StatusCode::UNAUTHORIZED { "authentication_error" } else { "api_error" },
                "message": message
            }
        }),
        "gemini" => json!({
            "error": {
                "code": status.as_u16(),
                "message": message,
                "status": if status == StatusCode::UNAUTHORIZED { "UNAUTHENTICATED" } else { "INTERNAL" }
            }
        }),
        _ => json!({
            "error": {
                "message": message,
                "type": if status == StatusCode::UNAUTHORIZED { "invalid_request_error" } else { "server_error" },
                "code": status.as_u16()
            }
        }),
    };
    json_response(status, &body)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let ba = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= (ba ^ bb) as usize;
    }
    diff == 0
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_api_key(headers: &HeaderMap, query: &str) -> Option<String> {
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        let mut parts = auth.split_whitespace();
        if let (Some(scheme), Some(tok), None) = (parts.next(), parts.next(), parts.next()) {
            if scheme.eq_ignore_ascii_case("bearer") && !tok.is_empty() {
                return Some(tok.to_string());
            }
        }
    }
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let t = v.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if let Some(v) = headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()) {
        let t = v.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "key" {
                let decoded = percent_decode(v);
                let t = decoded.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

fn parse_gemini_model_action(path: &str) -> Option<(String, String)> {
    let tail = path.strip_prefix("/v1beta/models/")?;
    let decoded = percent_decode(tail);
    let (model, action) = decoded.split_once(':')?;
    if model.is_empty() || action.is_empty() {
        return None;
    }
    Some((model.to_string(), action.to_string()))
}

async fn read_body_capped(req: Request<Incoming>) -> std::result::Result<Bytes, (StatusCode, String)> {
    let mut body = req.into_body();
    let mut out = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|e| (StatusCode::BAD_REQUEST, format!("Body read error: {e}")))?;
        if let Some(data) = frame.data_ref() {
            if out.len().saturating_add(data.len()) > MAX_BODY_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Request body exceeds 16 MiB limit".to_string(),
                ));
            }
            out.extend_from_slice(data);
        }
    }
    Ok(Bytes::from(out))
}

fn tier_rank(account: &Account) -> u8 {
    match account.tier() {
        AccountTier::Ultra => 2,
        AccountTier::Pro => 1,
        _ => 0,
    }
}

fn account_quota_pct(account: &Account, claude_family: bool) -> f64 {
    if claude_family {
        account
            .claude_5h()
            .or_else(|| account.claude_weekly())
            .unwrap_or(50.0)
    } else {
        account
            .gemini_5h()
            .or_else(|| account.gemini_weekly())
            .unwrap_or(50.0)
    }
}

fn quota_bucket(pct: f64) -> i32 {
    if pct <= 0.0 {
        0
    } else {
        pct.clamp(0.0, 100.0).ceil() as i32
    }
}

fn select_candidates(
    accounts: &[Account],
    metrics: &mut ProxyMetrics,
    claude_family: bool,
    session_key: Option<&str>,
) -> Vec<Account> {
    let now = Instant::now();
    let before_cd = metrics.cooldowns.len();
    metrics.cooldowns.retain(|_, v| v.until > now);
    if metrics.cooldowns.len() != before_cd {
        metrics.bump_revision();
    }
    metrics.sticky_sessions.retain(|_, v| v.expires_at > now);

    let pinned = metrics
        .config
        .pinned_account
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let strict_pin = metrics.config.strict_pin && pinned.is_some();

    if strict_pin {
        let target = pinned.unwrap();
        return accounts
            .iter()
            .filter(|a| a.email.eq_ignore_ascii_case(target))
            .filter(|a| is_account_proxy_usable(a))
            .filter(|a| !metrics.cooldowns.contains_key(&a.id))
            .cloned()
            .collect();
    }

    let mut ready: Vec<Account> = accounts
        .iter()
        .filter(|a| is_account_proxy_usable(a))
        .filter(|a| !metrics.cooldowns.contains_key(&a.id))
        .cloned()
        .collect();

    if ready.is_empty() {
        // Fallback: if all accounts are on cooldown, still try non-corrupt READY ones.
        ready = accounts
            .iter()
            .filter(|a| is_account_proxy_usable(a))
            .cloned()
            .collect();
    }

    ready.sort_by(|a, b| {
        let q_a = account_quota_pct(a, claude_family);
        let q_b = account_quota_pct(b, claude_family);
        tier_rank(b)
            .cmp(&tier_rank(a))
            .then_with(|| quota_bucket(q_b).cmp(&quota_bucket(q_a)))
            .then_with(|| q_b.partial_cmp(&q_a).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.email.cmp(&b.email))
    });

    if !ready.is_empty() {
        let top_key = (
            tier_rank(&ready[0]),
            quota_bucket(account_quota_pct(&ready[0], claude_family)),
        );
        let tied_len = ready
            .iter()
            .take_while(|a| {
                (
                    tier_rank(a),
                    quota_bucket(account_quota_pct(a, claude_family)),
                ) == top_key
            })
            .count();
        if tied_len > 1 {
            let offset = metrics.rr_cursor % tied_len;
            metrics.rr_cursor = metrics.rr_cursor.wrapping_add(1);
            ready[..tied_len].rotate_left(offset);
        }
    }

    if let Some(sk) = session_key {
        if let Some(sticky) = metrics.sticky_sessions.get(sk) {
            if let Some(pos) = ready.iter().position(|a| a.id == sticky.account_id) {
                let acc = ready.remove(pos);
                ready.insert(0, acc);
            }
        }
    }

    // Non-strict pin takes priority over pool ordering and sticky sessions whenever
    // the pinned account is READY and NOT on cooldown.
    if let Some(target) = pinned {
        if let Some(pos) = ready
            .iter()
            .position(|a| a.email.eq_ignore_ascii_case(target) && !metrics.cooldowns.contains_key(&a.id))
        {
            let acc = ready.remove(pos);
            ready.insert(0, acc);
        }
    }

    ready
}

fn format_for_path(path: &str) -> &'static str {
    if path.starts_with("/v1/messages") {
        "anthropic"
    } else if path.starts_with("/v1beta/") {
        "gemini"
    } else {
        "openai"
    }
}

fn openai_models_list_json(aliases: &HashMap<String, String>) -> Value {
    let mut ids: Vec<String> = live_model_ids();
    for k in aliases.keys() {
        if !ids.iter().any(|existing| existing.eq_ignore_ascii_case(k)) {
            ids.push(k.clone());
        }
    }
    let data: Vec<Value> = ids
        .into_iter()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "created": 1735689600,
                "owned_by": "antigravity"
            })
        })
        .collect();
    json!({
        "object": "list",
        "data": data
    })
}

fn gemini_models_list_json(aliases: &HashMap<String, String>) -> Value {
    let mut ids: Vec<String> = live_model_ids();
    for k in aliases.keys() {
        if !ids.iter().any(|existing| existing.eq_ignore_ascii_case(k)) {
            ids.push(k.clone());
        }
    }
    let models: Vec<Value> = ids
        .into_iter()
        .map(|id| {
            json!({
                "name": format!("models/{id}"),
                "displayName": id,
                "supportedGenerationMethods": ["generateContent", "streamGenerateContent", "countTokens"]
            })
        })
        .collect();
    json!({ "models": models })
}

async fn handle_http(state: SharedProxyState, req: Request<Incoming>) -> Response<BoxBody> {
    let started = Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let fmt_kind = format_for_path(&path);

    if method == Method::OPTIONS {
        let mut resp = Response::new(Full::new(Bytes::new()).boxed());
        *resp.status_mut() = StatusCode::NO_CONTENT;
        return with_cors(resp);
    }

    if method == Method::GET && (path == "/health" || path == "/healthz") {
        let payload = state.metrics.lock().unwrap().snapshot();
        return json_response(
            StatusCode::OK,
            &json!({
                "status": "ok",
                "running": payload.running,
                "uptime_secs": payload.uptime_secs
            }),
        );
    }

    // API Key check when configured; only touch idle timer after auth succeeds.
    let (configured_key, aliases, available_models) = {
        let m = state.metrics.lock().unwrap();
        (
            m.config.api_key.clone(),
            m.config.model_aliases.clone(),
            m.available_models_list(),
        )
    };
    let expected_key = configured_key.trim();
    if !expected_key.is_empty() {
        let provided = extract_api_key(req.headers(), &query);
        let ok = provided
            .as_deref()
            .is_some_and(|p| constant_time_eq(p.as_bytes(), expected_key.as_bytes()));
        if !ok {
            return error_response(StatusCode::UNAUTHORIZED, fmt_kind, "Invalid or missing API key");
        }
    }
    state.metrics.lock().unwrap().touch_activity();

    // Model discovery & count_tokens endpoints.
    if method == Method::GET && path == "/v1/models" {
        return json_response(StatusCode::OK, &openai_models_list_json(&aliases));
    }
    if method == Method::GET && path == "/v1/models/claude" {
        let data: Vec<Value> = live_model_ids()
            .into_iter()
            .filter(|m| is_claude_model(m))
            .map(|id| json!({ "id": id, "object": "model", "created": 1735689600, "owned_by": "anthropic" }))
            .collect();
        return json_response(StatusCode::OK, &json!({ "object": "list", "data": data }));
    }
    if method == Method::GET && path.starts_with("/v1/models/") {
        let model = path.trim_start_matches("/v1/models/");
        let exists = available_models.iter().any(|m| m.eq_ignore_ascii_case(model));
        if !exists {
            return error_response(
                StatusCode::NOT_FOUND,
                "openai",
                &format!("Model '{model}' not found"),
            );
        }
        return json_response(
            StatusCode::OK,
            &json!({
                "id": model,
                "object": "model",
                "created": 1735689600,
                "owned_by": "antigravity"
            }),
        );
    }
    if method == Method::GET && path == "/v1beta/models" {
        return json_response(StatusCode::OK, &gemini_models_list_json(&aliases));
    }
    if method == Method::GET && path.starts_with("/v1beta/models/") {
        let model = percent_decode(path.trim_start_matches("/v1beta/models/"));
        let exists = available_models.iter().any(|m| m.eq_ignore_ascii_case(&model));
        if !exists {
            return error_response(
                StatusCode::NOT_FOUND,
                "gemini",
                &format!("Model '{model}' not found"),
            );
        }
        return json_response(
            StatusCode::OK,
            &json!({
                "name": format!("models/{model}"),
                "displayName": model,
                "supportedGenerationMethods": ["generateContent", "streamGenerateContent", "countTokens"]
            }),
        );
    }

    let session_key = req
        .headers()
        .get("x-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let body_bytes = match read_body_capped(req).await {
        Ok(b) => b,
        Err((st, msg)) => return error_response(st, fmt_kind, &msg),
    };
    let req_json: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, fmt_kind, &format!("Invalid JSON: {e}")),
    };

    if method == Method::POST && path == "/v1/messages/count_tokens" {
        return json_response(
            StatusCode::OK,
            &json!({ "input_tokens": estimate_tokens_from_json(&req_json) }),
        );
    }

    // Determine protocol, requested model, and streaming flag.
    enum RouteKind {
        OpenAi,
        Anthropic,
        Gemini,
    }

    let (route_kind, requested_model, stream) = if method == Method::POST && path == "/v1/chat/completions" {
        let model = req_json
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("gemini-3-flash")
            .to_string();
        let stream = req_json.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
        (RouteKind::OpenAi, model, stream)
    } else if method == Method::POST && path == "/v1/messages" {
        let model = req_json
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("claude-sonnet-4-6-thinking")
            .to_string();
        let stream = req_json.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
        (RouteKind::Anthropic, model, stream)
    } else if method == Method::POST && path.starts_with("/v1beta/models/") {
        let Some((model_raw, action_raw)) = parse_gemini_model_action(&path) else {
            return error_response(StatusCode::NOT_FOUND, "gemini", "Expected :generateContent or :streamGenerateContent");
        };
        if action_raw == "countTokens" {
            return json_response(
                StatusCode::OK,
                &json!({ "totalTokens": estimate_tokens_from_json(&req_json) }),
            );
        }
        if action_raw != "generateContent" && action_raw != "streamGenerateContent" {
            return error_response(StatusCode::NOT_FOUND, "gemini", "Unsupported Gemini action");
        }
        let stream = action_raw == "streamGenerateContent" || query.contains("alt=sse");
        (RouteKind::Gemini, model_raw, stream)
    } else {
        return error_response(StatusCode::NOT_FOUND, fmt_kind, "Route not found");
    };

    let resolved_model = resolve_model_alias(&requested_model, &aliases);
    let claude_family = is_claude_model(&resolved_model);

    let accounts = match state.account_cache.lock().unwrap().get_or_load(&state.db_path) {
        Ok(a) => a,
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                fmt_kind,
                &format!("Failed to load accounts: {e}"),
            );
        }
    };

    let (candidates, strict_pin_active) = {
        let mut m = state.metrics.lock().unwrap();
        let strict = m.config.strict_pin && m.config.pinned_account.is_some();
        (
            select_candidates(&accounts, &mut m, claude_family, session_key.as_deref()),
            strict,
        )
    };
    if candidates.is_empty() {
        let msg = if strict_pin_active {
            "Pinned proxy account is unavailable or on cooldown"
        } else {
            "No READY accounts available in pool"
        };
        state.metrics.lock().unwrap().push_log(ProxyLogEntry {
            id: 0,
            ts_ms: Utc::now().timestamp_millis(),
            method: method.to_string(),
            path,
            format: fmt_kind.to_string(),
            requested_model,
            resolved_model,
            account_email: None,
            status: 503,
            latency_ms: started.elapsed().as_millis() as u64,
            stream,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            error: Some(msg.to_string()),
        });
        return error_response(StatusCode::SERVICE_UNAVAILABLE, fmt_kind, msg);
    }

    let req_id = format!("gs-{}", Utc::now().timestamp_nanos_opt().unwrap_or(0));
    let upstream_suffix = if stream {
        ":streamGenerateContent?alt=sse"
    } else {
        ":generateContent"
    };

    let mut last_err = String::from("All candidate accounts failed");
    let mut last_status = StatusCode::BAD_GATEWAY;
    let max_tries = candidates.len().min(MAX_ROTATIONS_PER_REQ);

    for (attempt_idx, acc) in candidates.into_iter().take(max_tries).enumerate() {
        if attempt_idx > 0 {
            let mut m = state.metrics.lock().unwrap();
            m.total_retries = m.total_retries.saturating_add(1);
        }

        let (fresh_token, refreshed) = match oauth::ensure_fresh_token(&state.http, &acc.token).await {
            Ok(res) => res,
            Err(e) => {
                state.metrics.lock().unwrap().mark_cooldown(
                    &acc.id,
                    &acc.email,
                    "OAuth refresh failed",
                );
                last_status = StatusCode::UNAUTHORIZED;
                last_err = format!("Token refresh failed for {}: {e}", acc.email);
                continue;
            }
        };
        if refreshed {
            let _ = db::save_account_token(&state.db_path, &acc.id, &fresh_token);
            state.account_cache.lock().unwrap().invalidate();
        }

        let project_id = fresh_token
            .project_id
            .clone()
            .or_else(|| acc.quota.as_ref().and_then(|q| q.project_id.clone()))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| FALLBACK_PROJECT_ID.to_string());

        let envelope = match &route_kind {
            RouteKind::OpenAi => match openai_to_cloudcode(&req_json, &project_id, &resolved_model) {
                Ok(v) => v,
                Err(e) => {
                    return error_response(StatusCode::BAD_REQUEST, "openai", &e.to_string());
                }
            },
            RouteKind::Anthropic => {
                match anthropic_to_cloudcode(&req_json, &project_id, &resolved_model) {
                    Ok(v) => v,
                    Err(e) => {
                        return error_response(StatusCode::BAD_REQUEST, "anthropic", &e.to_string());
                    }
                }
            }
            RouteKind::Gemini => {
                gemini_to_cloudcode_envelope(&req_json, &project_id, &resolved_model)
            }
        };

        let mut rotated_this_account = false;
        for base in UPSTREAM_BASES {
            let url = format!("{base}{upstream_suffix}");
            let send_res = state
                .http
                .post(&url)
                .header("Authorization", format!("Bearer {}", fresh_token.access_token))
                .header("Content-Type", "application/json")
                .header("User-Agent", ANTIGRAVITY_UA)
                .json(&envelope)
                .send()
                .await;

            let resp = match send_res {
                Ok(r) => r,
                Err(e) => {
                    last_status = StatusCode::BAD_GATEWAY;
                    last_err = format!("Upstream request failed: {e}");
                    continue;
                }
            };

            let status = resp.status();
            if status == StatusCode::TOO_MANY_REQUESTS
                || status == StatusCode::UNAUTHORIZED
                || status == StatusCode::FORBIDDEN
                || status.is_server_error()
            {
                let err_text = resp.text().await.unwrap_or_default();
                last_status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
                last_err = format!(
                    "Upstream HTTP {} ({}): {}",
                    status.as_u16(),
                    acc.email,
                    err_text.chars().take(240).collect::<String>()
                );
                if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                    state.metrics.lock().unwrap().mark_cooldown(
                        &acc.id,
                        &acc.email,
                        &format!("HTTP {}", status.as_u16()),
                    );
                    rotated_this_account = true;
                    break;
                }
                continue;
            }

            if !status.is_success() {
                let err_text = resp.text().await.unwrap_or_default();
                let st_code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_REQUEST);
                state.metrics.lock().unwrap().push_log(ProxyLogEntry {
                    id: 0,
                    ts_ms: Utc::now().timestamp_millis(),
                    method: method.to_string(),
                    path,
                    format: fmt_kind.to_string(),
                    requested_model,
                    resolved_model,
                    account_email: Some(acc.email),
                    status: st_code.as_u16(),
                    latency_ms: started.elapsed().as_millis() as u64,
                    stream,
                    input_tokens: 0,
                    output_tokens: 0,
                    cached_tokens: 0,
                    error: Some(err_text.clone()),
                });
                return error_response(st_code, fmt_kind, &err_text);
            }

            // Success! Clear cooldown and update sticky session.
            {
                let mut m = state.metrics.lock().unwrap();
                m.clear_cooldown(&acc.id);
                if let Some(ref sk) = session_key {
                    m.sticky_sessions.insert(
                        sk.clone(),
                        StickyEntry {
                            account_id: acc.id.clone(),
                            expires_at: Instant::now() + Duration::from_secs(STICKY_TTL_SECS),
                        },
                    );
                }
            }

            if !stream {
                let upstream_val: Value = match resp.json().await {
                    Ok(v) => v,
                    Err(e) => {
                        return error_response(
                            StatusCode::BAD_GATEWAY,
                            fmt_kind,
                            &format!("Invalid upstream JSON: {e}"),
                        );
                    }
                };
                let (out_json, in_tok, out_tok, cached_tok) = match &route_kind {
                    RouteKind::OpenAi => {
                        let out = cloudcode_to_openai(&upstream_val, &resolved_model, &req_id);
                        let u = &out["usage"];
                        (
                            out.clone(),
                            u["prompt_tokens"].as_u64().unwrap_or(0),
                            u["completion_tokens"].as_u64().unwrap_or(0),
                            u["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
                        )
                    }
                    RouteKind::Anthropic => {
                        let out = cloudcode_to_anthropic(&upstream_val, &resolved_model, &req_id);
                        let u = &out["usage"];
                        (
                            out.clone(),
                            u["input_tokens"].as_u64().unwrap_or(0),
                            u["output_tokens"].as_u64().unwrap_or(0),
                            u["cache_read_input_tokens"].as_u64().unwrap_or(0),
                        )
                    }
                    RouteKind::Gemini => {
                        let out = unwrap_cloudcode_response(&upstream_val);
                        let u = &out["usageMetadata"];
                        (
                            out.clone(),
                            u["promptTokenCount"].as_u64().unwrap_or(0),
                            u["candidatesTokenCount"].as_u64().unwrap_or(0),
                            u["cachedContentTokenCount"].as_u64().unwrap_or(0),
                        )
                    }
                };

                state.metrics.lock().unwrap().push_log(ProxyLogEntry {
                    id: 0,
                    ts_ms: Utc::now().timestamp_millis(),
                    method: method.to_string(),
                    path,
                    format: fmt_kind.to_string(),
                    requested_model,
                    resolved_model,
                    account_email: Some(acc.email),
                    status: 200,
                    latency_ms: started.elapsed().as_millis() as u64,
                    stream: false,
                    input_tokens: in_tok,
                    output_tokens: out_tok,
                    cached_tokens: cached_tok,
                    error: None,
                });
                return json_response(StatusCode::OK, &out_json);
            }

            // Streaming SSE response.
            let (tx, rx) = mpsc::channel::<std::result::Result<Frame<Bytes>, Infallible>>(32);
            let meta = StreamLogMeta {
                metrics: Arc::clone(&state.metrics),
                started,
                acc_email: acc.email.clone(),
                method: method.to_string(),
                path: path.clone(),
                fmt: fmt_kind.to_string(),
                requested_model: requested_model.clone(),
                resolved_model: resolved_model.clone(),
                req_id: req_id.clone(),
            };
            let byte_stream = resp.bytes_stream();

            tokio::spawn(async move {
                relay_sse_stream(byte_stream, tx, meta).await;
            });

            let stream_body = StreamBody::new(tokio_stream_from_mpsc(rx));
            let mut out_resp = Response::new(BodyExt::boxed(stream_body));
            *out_resp.status_mut() = StatusCode::OK;
            let h = out_resp.headers_mut();
            h.insert("content-type", HeaderValue::from_static("text/event-stream"));
            h.insert("cache-control", HeaderValue::from_static("no-cache"));
            h.insert("connection", HeaderValue::from_static("keep-alive"));
            return with_cors(out_resp);
        }

        if !rotated_this_account {
            state
                .metrics
                .lock()
                .unwrap()
                .mark_cooldown(&acc.id, &acc.email, "Upstream 5xx / network error");
        }
    }

    state.metrics.lock().unwrap().push_log(ProxyLogEntry {
        id: 0,
        ts_ms: Utc::now().timestamp_millis(),
        method: method.to_string(),
        path,
        format: fmt_kind.to_string(),
        requested_model,
        resolved_model,
        account_email: None,
        status: last_status.as_u16(),
        latency_ms: started.elapsed().as_millis() as u64,
        stream,
        input_tokens: 0,
        output_tokens: 0,
        cached_tokens: 0,
        error: Some(last_err.clone()),
    });
    error_response(last_status, fmt_kind, &last_err)
}

fn drain_byte_lines(buf: &mut Vec<u8>) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(nl_pos) = buf.iter().position(|&b| b == b'\n') {
        let mut raw: Vec<u8> = buf.drain(..=nl_pos).collect();
        raw.pop();
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
        lines.push(String::from_utf8_lossy(&raw).into_owned());
    }
    lines
}

fn flush_byte_line(buf: &mut Vec<u8>) -> Option<String> {
    if buf.is_empty() {
        return None;
    }
    let mut raw = std::mem::take(buf);
    if raw.last() == Some(&b'\r') {
        raw.pop();
    }
    Some(String::from_utf8_lossy(&raw).into_owned())
}

fn sse_error_event(fmt: &str, message: &str) -> String {
    let payload = match fmt {
        "anthropic" => json!({
            "type": "error",
            "error": {
                "type": "api_error",
                "message": message
            }
        }),
        "gemini" => json!({
            "error": {
                "code": 502,
                "message": message,
                "status": "INTERNAL"
            }
        }),
        _ => json!({
            "error": {
                "message": message,
                "type": "server_error",
                "code": 502
            }
        }),
    };
    let serialized = serde_json::to_string(&payload).unwrap_or_default();
    if fmt == "anthropic" {
        format!("event: error\ndata: {serialized}\n\n")
    } else {
        format!("data: {serialized}\n\n")
    }
}

struct StreamLogMeta {
    metrics: Arc<Mutex<ProxyMetrics>>,
    started: Instant,
    acc_email: String,
    method: String,
    path: String,
    fmt: String,
    requested_model: String,
    resolved_model: String,
    req_id: String,
}

async fn emit_sse_data_line(
    raw_line: &str,
    fmt: &str,
    oa_state: &mut OpenAiStreamState,
    an_state: &mut AnthropicStreamState,
    tx: &mpsc::Sender<std::result::Result<Frame<Bytes>, Infallible>>,
) -> bool {
    let Some(data_str) = raw_line.strip_prefix("data:") else {
        return true;
    };
    let trimmed = data_str.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return true;
    }
    let Ok(frame_val) = serde_json::from_str::<Value>(trimmed) else {
        return true;
    };

    if fmt == "gemini" {
        let unwrapped = unwrap_cloudcode_response(&frame_val);
        if let Some(u) = unwrapped.get("usageMetadata") {
            oa_state.input_tokens = u["promptTokenCount"].as_u64().unwrap_or(oa_state.input_tokens);
            oa_state.output_tokens = u["candidatesTokenCount"].as_u64().unwrap_or(oa_state.output_tokens);
            oa_state.cached_tokens = u["cachedContentTokenCount"].as_u64().unwrap_or(oa_state.cached_tokens);
        }
        let sse = format!(
            "data: {}\n\n",
            serde_json::to_string(&unwrapped).unwrap_or_default()
        );
        return tx.send(Ok(Frame::data(Bytes::from(sse)))).await.is_ok();
    } else if fmt == "anthropic" {
        for (ev_name, ev_data) in cloudcode_sse_frame_to_anthropic_events(&frame_val, an_state) {
            let sse = format!(
                "event: {ev_name}\ndata: {}\n\n",
                serde_json::to_string(&ev_data).unwrap_or_default()
            );
            if tx.send(Ok(Frame::data(Bytes::from(sse)))).await.is_err() {
                return false;
            }
        }
    } else {
        for chunk_val in cloudcode_sse_frame_to_openai_chunks(&frame_val, oa_state) {
            let sse = format!(
                "data: {}\n\n",
                serde_json::to_string(&chunk_val).unwrap_or_default()
            );
            if tx.send(Ok(Frame::data(Bytes::from(sse)))).await.is_err() {
                return false;
            }
        }
    }
    true
}

async fn relay_sse_stream<S, E>(
    mut byte_stream: S,
    tx: mpsc::Sender<std::result::Result<Frame<Bytes>, Infallible>>,
    meta: StreamLogMeta,
) where
    S: futures::Stream<Item = std::result::Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    let is_gemini_stream = meta.fmt == "gemini";
    let is_anthropic_stream = meta.fmt == "anthropic";
    let mut byte_buf: Vec<u8> = Vec::new();
    let mut oa_state = OpenAiStreamState::new(meta.req_id.clone(), meta.resolved_model.clone());
    let mut an_state = AnthropicStreamState::new(meta.req_id, meta.resolved_model.clone());
    let mut stream_err: Option<String> = None;
    let mut client_closed = false;

    while let Some(chunk_res) = byte_stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                stream_err = Some(format!("Upstream stream error: {e}"));
                break;
            }
        };
        byte_buf.extend_from_slice(&chunk);
        for raw_line in drain_byte_lines(&mut byte_buf) {
            if !emit_sse_data_line(&raw_line, &meta.fmt, &mut oa_state, &mut an_state, &tx).await {
                client_closed = true;
                break;
            }
        }
        if client_closed {
            break;
        }
    }

    if stream_err.is_none() && !client_closed {
        if let Some(last_line) = flush_byte_line(&mut byte_buf) {
            if !emit_sse_data_line(&last_line, &meta.fmt, &mut oa_state, &mut an_state, &tx).await {
                client_closed = true;
            }
        }
    }

    // Finalize stream: emit error event without [DONE]/message_stop on upstream failure.
    if let Some(ref err_msg) = stream_err {
        let err_sse = sse_error_event(&meta.fmt, err_msg);
        let _ = tx.send(Ok(Frame::data(Bytes::from(err_sse)))).await;
    } else if !client_closed {
        if is_anthropic_stream {
            for (ev_name, ev_data) in anthropic_final_events(&mut an_state) {
                let sse = format!(
                    "event: {ev_name}\ndata: {}\n\n",
                    serde_json::to_string(&ev_data).unwrap_or_default()
                );
                let _ = tx.send(Ok(Frame::data(Bytes::from(sse)))).await;
            }
        } else if !is_gemini_stream {
            let done_chunk = openai_done_chunk(&oa_state);
            let sse = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                serde_json::to_string(&done_chunk).unwrap_or_default()
            );
            let _ = tx.send(Ok(Frame::data(Bytes::from(sse)))).await;
        }
    }

    let (in_t, out_t, cached_t) = if is_anthropic_stream {
        (an_state.input_tokens, an_state.output_tokens, an_state.cached_tokens)
    } else {
        (oa_state.input_tokens, oa_state.output_tokens, oa_state.cached_tokens)
    };
    let status_code = if stream_err.is_some() { 502 } else { 200 };

    meta.metrics.lock().unwrap().push_log(ProxyLogEntry {
        id: 0,
        ts_ms: Utc::now().timestamp_millis(),
        method: meta.method,
        path: meta.path,
        format: meta.fmt,
        requested_model: meta.requested_model,
        resolved_model: meta.resolved_model,
        account_email: Some(meta.acc_email),
        status: status_code,
        latency_ms: meta.started.elapsed().as_millis() as u64,
        stream: true,
        input_tokens: in_t,
        output_tokens: out_t,
        cached_tokens: cached_t,
        error: stream_err,
    });
}

fn tokio_stream_from_mpsc(
    rx: mpsc::Receiver<std::result::Result<Frame<Bytes>, Infallible>>,
) -> impl futures::Stream<Item = std::result::Result<Frame<Bytes>, Infallible>> {
    futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AccountStatus, QuotaSnapshot, TokenData};

    fn make_acc(id: &str, email: &str, tier: AccountTier, gem_5h: f64, cld_5h: f64) -> Account {
        Account {
            id: id.to_string(),
            email: email.to_string(),
            token: TokenData {
                access_token: "ya29.ok".to_string(),
                refresh_token: "1//rt".to_string(),
                ..Default::default()
            },
            quota: Some(QuotaSnapshot {
                tier,
                status: AccountStatus::Ready,
                gemini_5h_pct: Some(gem_5h),
                claude_5h_pct: Some(cld_5h),
                ..Default::default()
            }),
            status: AccountStatus::Ready,
            status_reason: None,
            is_active: false,
        }
    }

    #[test]
    fn test_api_key_extraction_and_auth() {
        let mut h = HeaderMap::new();
        h.insert("authorization", HeaderValue::from_static("Bearer gs-secret-1"));
        assert_eq!(extract_api_key(&h, "").as_deref(), Some("gs-secret-1"));

        let mut h2 = HeaderMap::new();
        h2.insert("x-api-key", HeaderValue::from_static("gs-secret-2"));
        assert_eq!(extract_api_key(&h2, "").as_deref(), Some("gs-secret-2"));

        let mut h3 = HeaderMap::new();
        h3.insert("x-goog-api-key", HeaderValue::from_static("gs-secret-3"));
        assert_eq!(extract_api_key(&h3, "").as_deref(), Some("gs-secret-3"));

        // Gemini SDK ?key= query param (including percent-encoding and other params).
        let empty = HeaderMap::new();
        assert_eq!(
            extract_api_key(&empty, "alt=sse&key=gs-secret%2D4").as_deref(),
            Some("gs-secret-4")
        );
        assert_eq!(extract_api_key(&empty, "alt=sse&key="), None);
        assert_eq!(extract_api_key(&empty, "other=1"), None);

        // Constant-time byte comparison.
        assert!(constant_time_eq(b"gs-secret", b"gs-secret"));
        assert!(!constant_time_eq(b"gs-secret", b"gs-secreX"));
        assert!(!constant_time_eq(b"gs-secret", b"gs-secret-extra"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn test_gemini_percent_encoded_colon_action() {
        assert_eq!(
            parse_gemini_model_action("/v1beta/models/gemini-3-flash%3AcountTokens"),
            Some(("gemini-3-flash".to_string(), "countTokens".to_string()))
        );
        assert_eq!(
            parse_gemini_model_action("/v1beta/models/gemini-3-flash%3agenerateContent"),
            Some(("gemini-3-flash".to_string(), "generateContent".to_string()))
        );
        assert_eq!(
            parse_gemini_model_action("/v1beta/models/gemini-3-flash:streamGenerateContent"),
            Some(("gemini-3-flash".to_string(), "streamGenerateContent".to_string()))
        );
        assert_eq!(
            parse_gemini_model_action("/v1beta/models/gemini-3-flash"),
            None
        );
    }

    #[test]
    fn test_sse_byte_line_buffering_multibyte_utf8() {
        // Split a 4-byte emoji (🚀 = F0 9F 9A 80) and 3-byte CJK char (語 = E8 AA 9E) across chunks.
        let line1 = "data: {\"text\":\"hi 🚀語\"}\r\n";
        let line2 = "data: {\"text\":\"ok\"}";
        let bytes = line1.as_bytes();
        let split1 = line1.find('🚀').unwrap() + 2; // mid-emoji
        let split2 = line1.find('語').unwrap() + 1; // mid-CJK

        let mut buf = Vec::new();
        buf.extend_from_slice(&bytes[..split1]);
        assert!(drain_byte_lines(&mut buf).is_empty());

        buf.extend_from_slice(&bytes[split1..split2]);
        assert!(drain_byte_lines(&mut buf).is_empty());

        buf.extend_from_slice(&bytes[split2..]);
        buf.extend_from_slice(line2.as_bytes());
        let drained = drain_byte_lines(&mut buf);
        assert_eq!(drained, vec!["data: {\"text\":\"hi 🚀語\"}"]);

        let tail = flush_byte_line(&mut buf);
        assert_eq!(tail.as_deref(), Some("data: {\"text\":\"ok\"}"));
        assert!(flush_byte_line(&mut buf).is_none());
    }

    #[tokio::test]
    async fn test_relay_sse_stream_midstream_error_formats() {
        for fmt in ["openai", "anthropic", "gemini"] {
            let mgr = ProxyManager::new();
            let (tx, mut rx) = mpsc::channel(16);
            let good_frame = b"data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hello \xF0\x9F";
            let rest_frame = b"\x9A\x80\"}]}}]}}\n\n";
            let stream = futures::stream::iter(vec![
                Ok::<Bytes, &str>(Bytes::from_static(good_frame)),
                Ok::<Bytes, &str>(Bytes::from_static(rest_frame)),
                Err("connection reset"),
            ]);
            let meta = StreamLogMeta {
                metrics: Arc::clone(&mgr.metrics),
                started: Instant::now(),
                acc_email: "a@x.com".to_string(),
                method: "POST".to_string(),
                path: "/test".to_string(),
                fmt: fmt.to_string(),
                requested_model: "gemini-3-flash".to_string(),
                resolved_model: "gemini-3-flash".to_string(),
                req_id: "gs-err-test".to_string(),
            };
            relay_sse_stream(stream, tx, meta).await;

            let mut out = String::new();
            while let Ok(frame) = rx.try_recv() {
                if let Some(d) = frame.unwrap().data_ref() {
                    out.push_str(&String::from_utf8_lossy(d));
                }
            }
            assert!(out.contains("hello 🚀"), "fmt={fmt} corrupted UTF-8: {out}");
            assert!(out.contains("connection reset"), "fmt={fmt} missing error event: {out}");
            assert!(!out.contains("[DONE]"), "fmt={fmt} emitted [DONE] on error: {out}");
            assert!(!out.contains("message_stop"), "fmt={fmt} emitted message_stop on error: {out}");
            if fmt == "anthropic" {
                assert!(out.contains("event: error\n"), "anthropic missing error event header: {out}");
            }

            let status = mgr.status();
            assert_eq!(status.total_errors, 1, "fmt={fmt} did not record error count");
            let log = &status.recent_logs[0];
            assert_eq!(log.status, 502, "fmt={fmt} expected non-200 status");
            assert!(
                log.error.as_deref().is_some_and(|e| e.contains("connection reset")),
                "fmt={fmt} missing log error: {:?}",
                log.error
            );
        }
    }

    #[test]
    fn test_account_cache_wal_key_invalidates_on_wal_change() {
        let mut db_path = std::env::temp_dir();
        db_path.push(format!(
            "gravity_proxy_wal_test_{}_{}.db",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let wal_path = db_wal_path(&db_path);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);

        let _ = db::open_db(&db_path).unwrap();
        let mut cache = AccountCache::default();
        let first = cache.get_or_load(&db_path).unwrap();
        assert!(first.is_empty());
        let key_before = cache.db_key.unwrap();
        assert!(key_before.db.is_some());

        // Write/mutate the -wal file and ensure the key changes immediately within the 5s TTL.
        std::fs::write(&wal_path, b"wal-bytes-12345").unwrap();
        let key_after = db_cache_key(&db_path);
        assert_ne!(key_before, key_after);
        assert!(key_after.wal.is_some());

        // Mutating -wal length/content again changes the key.
        std::fs::write(&wal_path, b"wal-bytes-12345-more").unwrap();
        let key_after_2 = db_cache_key(&db_path);
        assert_ne!(key_after, key_after_2);

        // Manager invalidate_account_cache clears cached state.
        let mgr = ProxyManager::new();
        {
            let mut c = mgr.account_cache.lock().unwrap();
            c.loaded_at = Some(Instant::now());
            c.db_key = Some(key_after_2);
        }
        mgr.invalidate_account_cache();
        assert!(mgr.account_cache.lock().unwrap().loaded_at.is_none());
        assert!(mgr.account_cache.lock().unwrap().db_key.is_none());

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
    }

    #[test]
    fn test_cooldown_expiry_bumps_revision() {
        let mgr = ProxyManager::new();
        let rev_before = {
            let mut m = mgr.metrics.lock().unwrap();
            m.cooldowns.insert(
                "expiring-1".to_string(),
                CooldownEntry {
                    email: "exp@x.com".to_string(),
                    reason: "HTTP 429".to_string(),
                    until: Instant::now() + Duration::from_millis(15),
                    strikes: 1,
                },
            );
            m.bump_revision();
            m.revision
        };

        // Before expiry, unchanged should be true.
        let snap_same = mgr.status_since(Some(rev_before), None);
        assert!(snap_same.unchanged);
        assert_eq!(snap_same.cooldown_count, 1);

        std::thread::sleep(Duration::from_millis(30));

        // After expiry, snapshot_since must prune, bump revision, and return unchanged=false.
        let snap_expired = mgr.status_since(Some(rev_before), None);
        assert!(!snap_expired.unchanged);
        assert!(snap_expired.revision > rev_before);
        assert_eq!(snap_expired.cooldown_count, 0);
        assert!(snap_expired.cooldowns.is_empty());

        // select_candidates pruning an expired cooldown also bumps revision.
        let rev_before_sel = {
            let mut m = mgr.metrics.lock().unwrap();
            m.cooldowns.insert(
                "expiring-2".to_string(),
                CooldownEntry {
                    email: "exp2@x.com".to_string(),
                    reason: "HTTP 429".to_string(),
                    until: Instant::now() + Duration::from_millis(15),
                    strikes: 1,
                },
            );
            m.bump_revision();
            m.revision
        };
        std::thread::sleep(Duration::from_millis(30));
        {
            let mut m = mgr.metrics.lock().unwrap();
            let _ = select_candidates(&[], &mut m, false, None);
            assert!(m.revision > rev_before_sel);
            assert!(m.cooldowns.is_empty());
        }
    }

    #[test]
    fn test_tied_only_round_robin_preserves_tier_and_quota_order() {
        let mut metrics = ProxyMetrics::new(ProxyConfig::default());
        let accounts = vec![
            make_acc("pro-90-a", "a@x.com", AccountTier::Pro, 90.0, 90.0),
            make_acc("pro-90-b", "b@x.com", AccountTier::Pro, 90.0, 90.0),
            make_acc("pro-0", "z@x.com", AccountTier::Pro, 0.0, 0.0),
            make_acc("free-100", "f@x.com", AccountTier::Free, 100.0, 100.0),
        ];

        let mut first_ids = Vec::new();
        for _ in 0..8 {
            let ordered = select_candidates(&accounts, &mut metrics, false, None);
            first_ids.push(ordered[0].id.clone());
            // Lower-tier or 0% accounts must never rotate ahead of ready Pro 90%.
            assert_eq!(ordered[2].id, "pro-0");
            assert_eq!(ordered[3].id, "free-100");
        }
        assert!(first_ids.iter().all(|id| id == "pro-90-a" || id == "pro-90-b"));
        assert_eq!(first_ids[0], "pro-90-a");
        assert_eq!(first_ids[1], "pro-90-b");
        assert_eq!(first_ids[2], "pro-90-a");
        assert_eq!(first_ids[3], "pro-90-b");

        // Pro 10% still stays ahead of Free 100%.
        let mixed = vec![
            make_acc("pro-low", "p@x.com", AccountTier::Pro, 10.0, 10.0),
            make_acc("free-full", "f@x.com", AccountTier::Free, 100.0, 100.0),
        ];
        for _ in 0..4 {
            let ordered = select_candidates(&mixed, &mut metrics, false, None);
            assert_eq!(ordered[0].id, "pro-low");
        }
    }

    #[test]
    fn test_candidate_selection_cooldown_and_sticky_session() {
        let accounts = vec![
            make_acc("1", "a@x.com", AccountTier::Pro, 80.0, 20.0),
            make_acc("2", "b@x.com", AccountTier::Pro, 40.0, 95.0),
        ];
        let mut metrics = ProxyMetrics::new(ProxyConfig::default());

        // Claude family prefers b@x.com (95% Claude).
        let c1 = select_candidates(&accounts, &mut metrics, true, None);
        assert_eq!(c1[0].id, "2");

        // Sticky session overrides RR rotation.
        metrics.sticky_sessions.insert(
            "sess-1".to_string(),
            StickyEntry {
                account_id: "1".to_string(),
                expires_at: Instant::now() + Duration::from_secs(60),
            },
        );
        let c2 = select_candidates(&accounts, &mut metrics, true, Some("sess-1"));
        assert_eq!(c2[0].id, "1");

        // Cooldown removes account 1 from normal candidates.
        metrics.mark_cooldown("1", "a@x.com", "HTTP 429");
        let c3 = select_candidates(&accounts, &mut metrics, true, Some("sess-1"));
        assert_eq!(c3.len(), 1);
        assert_eq!(c3[0].id, "2");
    }

    #[tokio::test]
    async fn test_proxy_manager_routes_auth_reset_and_idle_autostop() {
        let mgr = ProxyManager::new();
        let cfg = ProxyConfig {
            port: 0,
            lan_access: false,
            api_key: "gs-test".to_string(),
            model_aliases: HashMap::new(),
            idle_timeout_secs: 0,
            max_logs: None,
            pinned_account: None,
            strict_pin: false,
        };
        let mut db_path = std::env::temp_dir();
        db_path.push(format!("gravity_proxy_test_{}.db", std::process::id()));

        let status = mgr
            .start(cfg, db_path.clone(), reqwest::Client::new())
            .await
            .unwrap();
        assert!(status.running);
        assert_ne!(status.port, 0);
        assert!(!status.available_models.is_empty());

        let client = reqwest::Client::new();
        let health = client
            .get(format!("http://127.0.0.1:{}/health", status.port))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), 200);

        let healthz = client
            .get(format!("http://127.0.0.1:{}/healthz", status.port))
            .send()
            .await
            .unwrap();
        assert_eq!(healthz.status(), 200);

        let cors = client
            .request(
                reqwest::Method::OPTIONS,
                format!("http://127.0.0.1:{}/v1/models", status.port),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(cors.status(), 204);
        assert_eq!(
            cors.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );

        // Unauthorized without API key.
        let unauth = client
            .get(format!("http://127.0.0.1:{}/v1/models", status.port))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), 401);

        // Authorized with Bearer, x-api-key, and x-goog-api-key.
        let auth = client
            .get(format!("http://127.0.0.1:{}/v1/models", status.port))
            .header("Authorization", "Bearer gs-test")
            .send()
            .await
            .unwrap();
        assert_eq!(auth.status(), 200);

        let claude_models = client
            .get(format!("http://127.0.0.1:{}/v1/models/claude", status.port))
            .header("x-api-key", "gs-test")
            .send()
            .await
            .unwrap();
        assert_eq!(claude_models.status(), 200);

        let sample_model = &status.available_models[0];
        let single_ok = client
            .get(format!(
                "http://127.0.0.1:{}/v1/models/{sample_model}",
                status.port
            ))
            .header("Authorization", "Bearer gs-test")
            .send()
            .await
            .unwrap();
        assert_eq!(single_ok.status(), 200);

        let single_404 = client
            .get(format!(
                "http://127.0.0.1:{}/v1/models/nonexistent-model-xyz",
                status.port
            ))
            .header("Authorization", "Bearer gs-test")
            .send()
            .await
            .unwrap();
        assert_eq!(single_404.status(), 404);

        let gem_models = client
            .get(format!("http://127.0.0.1:{}/v1beta/models", status.port))
            .header("x-goog-api-key", "gs-test")
            .send()
            .await
            .unwrap();
        assert_eq!(gem_models.status(), 200);

        let gem_single = client
            .get(format!(
                "http://127.0.0.1:{}/v1beta/models/{sample_model}",
                status.port
            ))
            .header("x-goog-api-key", "gs-test")
            .send()
            .await
            .unwrap();
        assert_eq!(gem_single.status(), 200);

        // Authorized with ?key= query param and URL-encoded %3AcountTokens.
        let gem_query_key = client
            .post(format!(
                "http://127.0.0.1:{}/v1beta/models/{sample_model}%3AcountTokens?key=gs-test",
                status.port
            ))
            .json(&json!({"contents": [{"role": "user", "parts": [{"text": "hello gemini"}]}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(gem_query_key.status(), 200);
        let gct_json: Value = gem_query_key.json().await.unwrap();
        assert!(gct_json["totalTokens"].as_u64().unwrap() > 0);

        // Unauthenticated probe must not update last_activity_at.
        let act_before = mgr.metrics.lock().unwrap().last_activity_at;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let bad_key = client
            .get(format!("http://127.0.0.1:{}/v1/models?key=wrong", status.port))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_key.status(), 401);
        let act_after = mgr.metrics.lock().unwrap().last_activity_at;
        assert_eq!(act_before, act_after);

        let count_tok = client
            .post(format!(
                "http://127.0.0.1:{}/v1/messages/count_tokens",
                status.port
            ))
            .header("x-api-key", "gs-test")
            .json(&json!({"messages": [{"role": "user", "content": "hello world"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(count_tok.status(), 200);
        let ct_json: Value = count_tok.json().await.unwrap();
        assert!(ct_json["input_tokens"].as_u64().unwrap() > 0);

        // Cooldown reset test.
        mgr.metrics
            .lock()
            .unwrap()
            .mark_cooldown("1", "a@x.com", "HTTP 429");
        assert_eq!(mgr.status().cooldown_count, 1);
        let after_reset = mgr.reset_cooldowns();
        assert_eq!(after_reset.cooldown_count, 0);

        let stopped = mgr.stop().await;
        assert!(!stopped.running);

        // Idle timeout auto-stop test (1s).
        let idle_cfg = ProxyConfig {
            port: 0,
            lan_access: false,
            api_key: String::new(),
            model_aliases: HashMap::new(),
            idle_timeout_secs: 1,
            max_logs: None,
            pinned_account: None,
            strict_pin: false,
        };
        let idle_status = mgr
            .start(idle_cfg, db_path.clone(), reqwest::Client::new())
            .await
            .unwrap();
        assert!(idle_status.running);
        assert_eq!(idle_status.idle_timeout_secs, 1);

        tokio::time::sleep(Duration::from_millis(1700)).await;
        assert!(!mgr.status().running);

        let _ = std::fs::remove_file(db_path);
    }

    #[test]
    fn test_status_since_delta_omission_and_max_logs_cap() {
        let mgr = ProxyManager::new();
        {
            let mut m = mgr.metrics.lock().unwrap();
            m.config.max_logs = Some(10);
            for i in 0..15 {
                m.push_log(ProxyLogEntry {
                    id: 0,
                    ts_ms: i,
                    method: "POST".to_string(),
                    path: "/v1/chat/completions".to_string(),
                    format: "openai".to_string(),
                    requested_model: "gemini-3-flash".to_string(),
                    resolved_model: "gemini-3-flash".to_string(),
                    account_email: Some("a@x.com".to_string()),
                    status: 200,
                    latency_ms: 10,
                    stream: false,
                    input_tokens: 1,
                    output_tokens: 1,
                    cached_tokens: 0,
                    error: None,
                });
            }
        }

        let full = mgr.status_since(None, None);
        assert!(!full.unchanged);
        assert_eq!(full.recent_logs.len(), 10);
        assert!(!full.available_models.is_empty());

        let delta = mgr.status_since(Some(full.revision), None);
        assert!(delta.unchanged);
        assert!(delta.recent_logs.is_empty());
        assert!(delta.available_models.is_empty());
        assert_eq!(delta.total_requests, 15);
    }

    #[test]
    fn test_pinned_non_strict_priority_and_cooldown_fallback() {
        let accounts = vec![
            make_acc("ultra", "ultra@x.com", AccountTier::Ultra, 100.0, 100.0),
            make_acc("pro", "pro@x.com", AccountTier::Pro, 80.0, 80.0),
            make_acc("pin", "Pin@X.com", AccountTier::Free, 15.0, 15.0),
        ];
        let mut metrics = ProxyMetrics::new(ProxyConfig {
            pinned_account: Some("pin@x.com".to_string()),
            strict_pin: false,
            idle_timeout_secs: 0,
            ..Default::default()
        });
        // Even with a sticky session on Ultra, non-strict pin stays at [0].
        metrics.sticky_sessions.insert(
            "sess-1".to_string(),
            StickyEntry {
                account_id: "ultra".to_string(),
                expires_at: Instant::now() + Duration::from_secs(60),
            },
        );
        let c1 = select_candidates(&accounts, &mut metrics, false, Some("sess-1"));
        assert_eq!(c1.len(), 3);
        assert_eq!(c1[0].id, "pin");
        assert_eq!(c1[1].id, "ultra");

        // When pinned is on cooldown, fallback uses the pool (respecting sticky session).
        metrics.mark_cooldown("pin", "Pin@X.com", "HTTP 429");
        let c2 = select_candidates(&accounts, &mut metrics, false, Some("sess-1"));
        assert_eq!(c2.len(), 2);
        assert_eq!(c2[0].id, "ultra");
        assert!(c2.iter().all(|a| a.id != "pin"));
    }

    #[test]
    fn test_pinned_strict_mode_isolation() {
        let mut non_ready_pin = make_acc("pin-rl", "rl@x.com", AccountTier::Pro, 10.0, 10.0);
        non_ready_pin.status = AccountStatus::RateLimited;
        let accounts = vec![
            make_acc("ultra", "ultra@x.com", AccountTier::Ultra, 100.0, 100.0),
            make_acc("pin", "pin@x.com", AccountTier::Free, 20.0, 20.0),
            non_ready_pin,
        ];
        let mut metrics = ProxyMetrics::new(ProxyConfig {
            pinned_account: Some("PIN@X.COM".to_string()),
            strict_pin: true,
            ..Default::default()
        });
        metrics.sticky_sessions.insert(
            "sess-1".to_string(),
            StickyEntry {
                account_id: "ultra".to_string(),
                expires_at: Instant::now() + Duration::from_secs(60),
            },
        );

        // Ready pinned account -> returns ONLY [pin], ignoring sticky session & pool.
        let c1 = select_candidates(&accounts, &mut metrics, false, Some("sess-1"));
        assert_eq!(c1.len(), 1);
        assert_eq!(c1[0].id, "pin");

        // Cooldown on pinned -> returns empty (never leaks to pool!).
        metrics.mark_cooldown("pin", "pin@x.com", "HTTP 429");
        let c2 = select_candidates(&accounts, &mut metrics, false, Some("sess-1"));
        assert!(c2.is_empty());

        // Missing pinned email -> empty.
        metrics.cooldowns.clear();
        metrics.config.pinned_account = Some("missing@x.com".to_string());
        let c3 = select_candidates(&accounts, &mut metrics, false, None);
        assert!(c3.is_empty());

        // Non-READY pinned email -> empty.
        metrics.config.pinned_account = Some("rl@x.com".to_string());
        let c4 = select_candidates(&accounts, &mut metrics, false, None);
        assert!(c4.is_empty());
    }

    #[tokio::test]
    async fn test_eligible_accounts_strict_pin_and_24_7_idle_none() {
        let mut db_path = std::env::temp_dir();
        db_path.push(format!(
            "gravity_proxy_pin_test_{}_{}.db",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = std::fs::remove_file(&db_path);
        let _ = db::open_db(&db_path).unwrap();

        let acc1 = make_acc("id-1", "pool@x.com", AccountTier::Pro, 90.0, 90.0);
        let acc2 = make_acc("id-2", "pin@x.com", AccountTier::Free, 50.0, 50.0);
        db::upsert_account(&db_path, &acc1.email, None, None, &acc1.token).unwrap();
        db::upsert_account(&db_path, &acc2.email, None, None, &acc2.token).unwrap();

        let mgr = ProxyManager::new();
        *mgr.db_path.lock().unwrap() = Some(db_path.clone());
        {
            let mut m = mgr.metrics.lock().unwrap();
            m.running = true;
            m.config.idle_timeout_secs = 0;
        }

        // Pool mode: 2 eligible, idle_remaining_secs is None (24/7).
        let s_pool = mgr.status();
        assert_eq!(s_pool.eligible_accounts, 2);
        assert!(s_pool.idle_remaining_secs.is_none());
        assert_eq!(s_pool.pinned_account, None);
        assert!(!s_pool.strict_pin);

        // Strict pin to existing READY account -> eligible == 1.
        let s_pin = mgr.set_pin(Some("  PIN@X.COM ".to_string()), true).await;
        assert_eq!(s_pin.pinned_account.as_deref(), Some("pin@x.com"));
        assert!(s_pin.strict_pin);
        assert_eq!(s_pin.eligible_accounts, 1);

        // Strict pin to missing account -> eligible == 0.
        let s_miss = mgr.set_pin(Some("missing@x.com".to_string()), true).await;
        assert_eq!(s_miss.eligible_accounts, 0);

        // Clear pin (empty string) -> back to pool mode, strict reset to false.
        let s_clr = mgr.set_pin(Some("   ".to_string()), true).await;
        assert_eq!(s_clr.pinned_account, None);
        assert!(!s_clr.strict_pin);
        assert_eq!(s_clr.eligible_accounts, 2);

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_wal_path(&db_path));
    }
}
