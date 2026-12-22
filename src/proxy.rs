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
}

fn default_port() -> u16 {
    8045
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

#[derive(Default)]
struct AccountCache {
    accounts: Vec<Account>,
    loaded_at: Option<Instant>,
    db_mtime: Option<std::time::SystemTime>,
}

impl AccountCache {
    fn invalidate(&mut self) {
        self.loaded_at = None;
    }

    fn get_or_load(&mut self, db_path: &std::path::Path) -> Result<Vec<Account>> {
        let mtime = std::fs::metadata(db_path).and_then(|m| m.modified()).ok();
        let fresh = self
            .loaded_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
            && mtime == self.db_mtime;
        if fresh {
            return Ok(self.accounts.clone());
        }
        let loaded = db::load_accounts(db_path)?;
        self.accounts = loaded.clone();
        self.loaded_at = Some(Instant::now());
        self.db_mtime = mtime;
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

fn count_eligible_accounts(db_path: &std::path::Path) -> usize {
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
        let idle_timeout_secs = cfg.idle_timeout_secs;
        let eligible = count_eligible_accounts(&db_path);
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
            let eligible = count_eligible_accounts(p);
            let mut m = self.metrics.lock().unwrap();
            if m.eligible_accounts != eligible {
                m.eligible_accounts = eligible;
                m.bump_revision();
            }
        }
        self.metrics.lock().unwrap().snapshot_since(since_seq, max_logs)
    }

    pub fn clear_logs(&self) -> ProxyStatusPayload {
        let mut m = self.metrics.lock().unwrap();
        m.recent_logs.clear();
        m.bump_revision();
        m.snapshot()
    }

    pub fn reset_cooldowns(&self) -> ProxyStatusPayload {
        self.account_cache.lock().unwrap().invalidate();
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

fn extract_api_key(headers: &HeaderMap) -> Option<String> {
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
    None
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

fn select_candidates(
    accounts: &[Account],
    metrics: &mut ProxyMetrics,
    claude_family: bool,
    session_key: Option<&str>,
) -> Vec<Account> {
    let now = Instant::now();
    metrics.cooldowns.retain(|_, v| v.until > now);
    metrics.sticky_sessions.retain(|_, v| v.expires_at > now);

    let mut ready: Vec<Account> = accounts
        .iter()
        .filter(|a| a.status.is_ready() && !a.is_token_corrupt() && !a.token.refresh_token.trim().is_empty())
        .filter(|a| !metrics.cooldowns.contains_key(&a.id))
        .cloned()
        .collect();

    if ready.is_empty() {
        // Fallback: if all accounts are on cooldown, still try non-corrupt READY ones.
        ready = accounts
            .iter()
            .filter(|a| a.status.is_ready() && !a.is_token_corrupt() && !a.token.refresh_token.trim().is_empty())
            .cloned()
            .collect();
    }

    ready.sort_by(|a, b| {
        let tier_a = match a.tier() {
            AccountTier::Ultra => 2,
            AccountTier::Pro => 1,
            _ => 0,
        };
        let tier_b = match b.tier() {
            AccountTier::Ultra => 2,
            AccountTier::Pro => 1,
            _ => 0,
        };
        let q_a = if claude_family {
            a.claude_5h().or_else(|| a.claude_weekly()).unwrap_or(50.0)
        } else {
            a.gemini_5h().or_else(|| a.gemini_weekly()).unwrap_or(50.0)
        };
        let q_b = if claude_family {
            b.claude_5h().or_else(|| b.claude_weekly()).unwrap_or(50.0)
        } else {
            b.gemini_5h().or_else(|| b.gemini_weekly()).unwrap_or(50.0)
        };
        tier_b
            .cmp(&tier_a)
            .then_with(|| q_b.partial_cmp(&q_a).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.email.cmp(&b.email))
    });

    if !ready.is_empty() {
        let offset = metrics.rr_cursor % ready.len();
        metrics.rr_cursor = metrics.rr_cursor.wrapping_add(1);
        ready.rotate_left(offset);
    }

    if let Some(sk) = session_key {
        if let Some(sticky) = metrics.sticky_sessions.get(sk) {
            if let Some(pos) = ready.iter().position(|a| a.id == sticky.account_id) {
                let acc = ready.remove(pos);
                ready.insert(0, acc);
            }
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

    // API Key check when configured (also touch activity on API calls).
    let (configured_key, aliases, available_models) = {
        let mut m = state.metrics.lock().unwrap();
        m.touch_activity();
        (
            m.config.api_key.clone(),
            m.config.model_aliases.clone(),
            m.available_models_list(),
        )
    };
    if !configured_key.trim().is_empty() {
        let provided = extract_api_key(req.headers());
        if provided.as_deref() != Some(configured_key.trim()) {
            return error_response(StatusCode::UNAUTHORIZED, fmt_kind, "Invalid or missing API key");
        }
    }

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
        let model = path.trim_start_matches("/v1beta/models/");
        let exists = available_models.iter().any(|m| m.eq_ignore_ascii_case(model));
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
        let tail = path.trim_start_matches("/v1beta/models/");
        let Some((model_raw, action_raw)) = tail.split_once(':') else {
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
        (RouteKind::Gemini, model_raw.to_string(), stream)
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

    let candidates = {
        let mut m = state.metrics.lock().unwrap();
        select_candidates(&accounts, &mut m, claude_family, session_key.as_deref())
    };
    if candidates.is_empty() {
        let msg = "No READY accounts available in pool";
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
            let metrics_arc = Arc::clone(&state.metrics);
            let acc_email = acc.email.clone();
            let method_str = method.to_string();
            let path_clone = path.clone();
            let fmt_str = fmt_kind.to_string();
            let req_model_clone = requested_model.clone();
            let res_model_clone = resolved_model.clone();
            let req_id_clone = req_id.clone();
            let is_gemini_stream = matches!(route_kind, RouteKind::Gemini);
            let is_anthropic_stream = matches!(route_kind, RouteKind::Anthropic);

            tokio::spawn(async move {
                let mut byte_stream = resp.bytes_stream();
                let mut line_buf = String::new();
                let mut oa_state = OpenAiStreamState::new(req_id_clone.clone(), res_model_clone.clone());
                let mut an_state = AnthropicStreamState::new(req_id_clone, res_model_clone.clone());

                while let Some(chunk_res) = byte_stream.next().await {
                    let Ok(chunk) = chunk_res else {
                        break;
                    };
                    let text = String::from_utf8_lossy(&chunk);
                    line_buf.push_str(&text);

                    while let Some(nl_pos) = line_buf.find('\n') {
                        let raw_line = line_buf[..nl_pos].trim_end_matches('\r').to_string();
                        line_buf.drain(..=nl_pos);

                        let Some(data_str) = raw_line.strip_prefix("data:") else {
                            continue;
                        };
                        let trimmed = data_str.trim();
                        if trimmed.is_empty() || trimmed == "[DONE]" {
                            continue;
                        }
                        let Ok(frame_val) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };

                        if is_gemini_stream {
                            let unwrapped = unwrap_cloudcode_response(&frame_val);
                            if let Some(u) = unwrapped.get("usageMetadata") {
                                oa_state.input_tokens = u["promptTokenCount"].as_u64().unwrap_or(oa_state.input_tokens);
                                oa_state.output_tokens = u["candidatesTokenCount"].as_u64().unwrap_or(oa_state.output_tokens);
                                oa_state.cached_tokens = u["cachedContentTokenCount"].as_u64().unwrap_or(oa_state.cached_tokens);
                            }
                            let sse = format!("data: {}\n\n", serde_json::to_string(&unwrapped).unwrap_or_default());
                            if tx.send(Ok(Frame::data(Bytes::from(sse)))).await.is_err() {
                                break;
                            }
                        } else if is_anthropic_stream {
                            for (ev_name, ev_data) in cloudcode_sse_frame_to_anthropic_events(&frame_val, &mut an_state) {
                                let sse = format!(
                                    "event: {ev_name}\ndata: {}\n\n",
                                    serde_json::to_string(&ev_data).unwrap_or_default()
                                );
                                if tx.send(Ok(Frame::data(Bytes::from(sse)))).await.is_err() {
                                    break;
                                }
                            }
                        } else {
                            for chunk_val in cloudcode_sse_frame_to_openai_chunks(&frame_val, &mut oa_state) {
                                let sse = format!(
                                    "data: {}\n\n",
                                    serde_json::to_string(&chunk_val).unwrap_or_default()
                                );
                                if tx.send(Ok(Frame::data(Bytes::from(sse)))).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }

                // Finalize stream.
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

                let (in_t, out_t, cached_t) = if is_anthropic_stream {
                    (an_state.input_tokens, an_state.output_tokens, an_state.cached_tokens)
                } else {
                    (oa_state.input_tokens, oa_state.output_tokens, oa_state.cached_tokens)
                };

                metrics_arc.lock().unwrap().push_log(ProxyLogEntry {
                    id: 0,
                    ts_ms: Utc::now().timestamp_millis(),
                    method: method_str,
                    path: path_clone,
                    format: fmt_str,
                    requested_model: req_model_clone,
                    resolved_model: res_model_clone,
                    account_email: Some(acc_email),
                    status: 200,
                    latency_ms: started.elapsed().as_millis() as u64,
                    stream: true,
                    input_tokens: in_t,
                    output_tokens: out_t,
                    cached_tokens: cached_t,
                    error: None,
                });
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
        assert_eq!(extract_api_key(&h).as_deref(), Some("gs-secret-1"));

        let mut h2 = HeaderMap::new();
        h2.insert("x-api-key", HeaderValue::from_static("gs-secret-2"));
        assert_eq!(extract_api_key(&h2).as_deref(), Some("gs-secret-2"));

        let mut h3 = HeaderMap::new();
        h3.insert("x-goog-api-key", HeaderValue::from_static("gs-secret-3"));
        assert_eq!(extract_api_key(&h3).as_deref(), Some("gs-secret-3"));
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
}
