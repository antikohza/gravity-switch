pub mod daemon;
pub mod db;
pub mod oauth;
pub mod proxy;
pub mod proxy_translate;
pub mod quota;
pub mod resume;
pub mod switcher;
pub mod tui;
pub mod types;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use proxy::{ProxyConfig, ProxyManager};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use types::{
    Account, AccountStatus, AccountTier, DaemonConfig, SwitchResult, SwitchStrategy, WatchFamily,
};

#[derive(Parser, Debug)]
#[command(
    name = "gravity-switch",
    version,
    about = "Fast Rust CLI, daemon, and TUI for Antigravity quota polling, auto-switching, and Cascade continuation"
)]
struct Cli {
    /// Override path to accounts.db (defaults to ~/.gravity-switch/accounts.db)
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Fast concurrent live quota & tier check across all accounts (read-only)
    Status {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Read cached DB snapshot only (no network calls)
        #[arg(long)]
        cached: bool,
        /// Poll only the currently active account and merge with cached DB rows
        #[arg(long)]
        active_only: bool,
    },
    /// Poll all accounts concurrently and persist updated tokens/quotas to the DB
    Refresh {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Switch active Antigravity account by email (refreshes token, updates Keychain, files, DB, and optionally resumes Cascade)
    Switch {
        /// Account email (exact or unique prefix)
        email: String,
        /// Skip Cascade auto-resume after switching
        #[arg(long)]
        no_resume: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// One-shot switch to the best READY account for the chosen quota family
    Next {
        /// Quota family to optimize for
        #[arg(long, value_enum, default_value_t = WatchFamily::Both)]
        family: WatchFamily,
        /// Selection strategy (`highest-quota` or `soonest-reset`)
        #[arg(long, value_enum, default_value_t = SwitchStrategy::HighestQuota)]
        strategy: SwitchStrategy,
        /// Minimum remaining quota percentage required for candidates
        #[arg(long, default_value_t = 5.0)]
        threshold: f64,
        /// Exclude specific account email(s) from selection (repeatable)
        #[arg(long)]
        exclude: Vec<String>,
        /// Skip Cascade auto-resume after switching
        #[arg(long)]
        no_resume: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove an account from cloud_accounts.db by email or id
    Remove {
        /// Account email or ID
        email: String,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Fetch Google AccountChooser-wrapped validation URL for a VALIDATION_REQUIRED account
    VerifyUrl {
        /// Account email (exact or unique prefix)
        email: String,
        /// Open the wrapped validation URL in the default browser
        #[arg(long)]
        open: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Sync `is_active` in DB from Antigravity's `app_storage.json`
    SyncActive {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Add or re-authenticate a Google account via browser OAuth2 loopback
    Add {
        /// Seconds to wait for browser OAuth callback
        #[arg(long, default_value_t = 180)]
        timeout_secs: u64,
        /// Print OAuth URL to stderr without opening the browser automatically
        #[arg(long)]
        no_browser: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Persistent warm NDJSON worker over stdin/stdout
    Serve,
    /// Run local OpenAI / Anthropic / Gemini reverse proxy server
    Proxy {
        #[arg(long, default_value_t = 8045)]
        port: u16,
        #[arg(long)]
        lan: bool,
        #[arg(long, default_value = "")]
        api_key: String,
        #[arg(long, default_value_t = 0)]
        idle_timeout: u64,
        /// Dedicated account email to pin for proxy requests
        #[arg(long)]
        account: Option<String>,
        /// Never fall back to other pool accounts when the pinned account is unavailable
        #[arg(long)]
        strict: bool,
        /// Save --account / --strict as the persistent proxy pin in DB settings
        #[arg(long)]
        save_pin: bool,
    },
    /// Inspect, set, or clear the dedicated proxy account pin
    ProxyPin {
        /// Account email to pin (omit to inspect current pin)
        email: Option<String>,
        /// Never fall back to other pool accounts
        #[arg(long)]
        strict: bool,
        /// Clear the dedicated proxy pin
        #[arg(long)]
        clear: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Run background auto-switch monitor loop (active every 5s, pool every 60s)
    Daemon {
        #[arg(long, default_value_t = 5)]
        active_secs: u64,
        #[arg(long, default_value_t = 60)]
        pool_secs: u64,
        #[arg(long, default_value_t = 5.0)]
        threshold: f64,
        #[arg(long, value_enum, default_value_t = WatchFamily::Both)]
        family: WatchFamily,
        #[arg(long, value_enum, default_value_t = SwitchStrategy::HighestQuota)]
        strategy: SwitchStrategy,
        #[arg(long)]
        exclude: Vec<String>,
        #[arg(long)]
        no_resume: bool,
    },
    /// Launch interactive ratatui dashboard
    Tui,
}

impl Commands {
    fn wants_json(&self) -> bool {
        match self {
            Self::Status { json, .. }
            | Self::Refresh { json }
            | Self::Switch { json, .. }
            | Self::Next { json, .. }
            | Self::Remove { json, .. }
            | Self::VerifyUrl { json, .. }
            | Self::SyncActive { json }
            | Self::Add { json, .. }
            | Self::ProxyPin { json, .. } => *json,
            Self::Serve | Self::Proxy { .. } | Self::Daemon { .. } | Self::Tui => false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct AccountSummary {
    id: String,
    email: String,
    tier: AccountTier,
    status: AccountStatus,
    status_reason: Option<String>,
    is_active: bool,
    gemini_5h: Option<f64>,
    gemini_weekly: Option<f64>,
    claude_5h: Option<f64>,
    claude_weekly: Option<f64>,
    gemini_5h_reset: Option<String>,
    gemini_weekly_reset: Option<String>,
    claude_5h_reset: Option<String>,
    claude_weekly_reset: Option<String>,
    project_id: Option<String>,
    checked_at_ms: Option<i64>,
}

impl From<&Account> for AccountSummary {
    fn from(acc: &Account) -> Self {
        let q = acc.quota.as_ref();
        Self {
            id: acc.id.clone(),
            email: acc.email.clone(),
            tier: acc.tier(),
            status: acc.status.clone(),
            status_reason: acc.status_reason.clone(),
            is_active: acc.is_active,
            gemini_5h: acc.gemini_5h(),
            gemini_weekly: acc.gemini_weekly(),
            claude_5h: acc.claude_5h(),
            claude_weekly: acc.claude_weekly(),
            gemini_5h_reset: q.and_then(|s| s.gemini_5h_reset.clone()),
            gemini_weekly_reset: q.and_then(|s| s.gemini_weekly_reset.clone()),
            claude_5h_reset: q.and_then(|s| s.claude_5h_reset.clone()),
            claude_weekly_reset: q.and_then(|s| s.claude_weekly_reset.clone()),
            project_id: q
                .and_then(|s| s.project_id.clone())
                .or_else(|| acc.token.project_id.clone()),
            checked_at_ms: q.and_then(|s| s.checked_at_ms),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct StatusPayload {
    elapsed_ms: u64,
    cached: bool,
    active_only: bool,
    db_path: String,
    ready_count: usize,
    blocked_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pinned_account: Option<String>,
    strict_pin: bool,
    accounts: Vec<AccountSummary>,
}

impl StatusPayload {
    fn from_accounts(
        accounts: &[Account],
        elapsed_ms: u64,
        cached: bool,
        active_only: bool,
        db_path: &Path,
    ) -> Self {
        let ready_count = accounts.iter().filter(|a| a.status.is_ready()).count();
        let blocked_count = accounts.iter().filter(|a| a.status.is_blocked()).count();
        let (pinned_account, strict_pin) = db::get_proxy_pin(db_path).unwrap_or((None, false));
        Self {
            elapsed_ms,
            cached,
            active_only,
            db_path: db_path.display().to_string(),
            ready_count,
            blocked_count,
            pinned_account,
            strict_pin,
            accounts: accounts.iter().map(AccountSummary::from).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct SwitchPayload {
    switched_from: Option<String>,
    switched_to: String,
    family: Option<String>,
    keychain_updated: bool,
    files_synced: bool,
    app_storage_updated: bool,
    restarted: bool,
    resumed_conversation: Option<String>,
    elapsed_ms: u64,
}

impl SwitchPayload {
    fn from_result(res: &SwitchResult, family: Option<WatchFamily>) -> Self {
        Self {
            switched_from: res.switched_from.clone(),
            switched_to: res.switched_to.clone(),
            family: family.map(|f| f.to_string().to_ascii_lowercase()),
            keychain_updated: res.keychain_updated,
            files_synced: res.files_synced,
            app_storage_updated: res.app_storage_updated,
            restarted: res.restarted,
            resumed_conversation: res.resumed_conversation.clone(),
            elapsed_ms: res.elapsed_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct SyncActivePayload {
    active_email: String,
    matched: bool,
}

#[derive(Debug, Clone, Serialize)]
struct AddAccountPayload {
    added: bool,
    updated_existing: bool,
    account: AccountSummary,
    elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct RemoveAccountPayload {
    removed: bool,
    email: String,
}

#[derive(Debug, Clone, Serialize)]
struct VerifyUrlPayload {
    email: String,
    validation_url: Option<String>,
    wrapped_url: Option<String>,
    opened: bool,
}

fn default_threshold() -> f64 {
    5.0
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
enum ServeCommand {
    Ping,
    Status {
        #[serde(default)]
        cached: bool,
        #[serde(default)]
        active_only: bool,
    },
    Refresh,
    Switch {
        email: String,
        #[serde(default)]
        no_resume: bool,
    },
    Next {
        #[serde(default)]
        family: WatchFamily,
        #[serde(default)]
        strategy: SwitchStrategy,
        #[serde(default = "default_threshold")]
        threshold: f64,
        #[serde(default)]
        exclude: Vec<String>,
        #[serde(default)]
        no_resume: bool,
    },
    Remove {
        email: String,
    },
    VerifyUrl {
        email: String,
        #[serde(default)]
        open: bool,
    },
    SyncActive,
    ProxyStart {
        #[serde(default = "default_proxy_port")]
        port: u16,
        #[serde(default)]
        lan_access: bool,
        #[serde(default)]
        api_key: String,
        #[serde(default)]
        model_aliases: HashMap<String, String>,
        #[serde(default)]
        idle_timeout_secs: u64,
        #[serde(default)]
        max_logs: Option<usize>,
        #[serde(default)]
        pinned_account: Option<String>,
        #[serde(default)]
        strict_pin: Option<bool>,
    },
    ProxyStop,
    ProxyStatus {
        #[serde(default)]
        since_seq: Option<u64>,
        #[serde(default)]
        max_logs: Option<usize>,
    },
    ProxyClearLogs,
    ProxyResetCooldowns,
    ProxySetPin {
        #[serde(default)]
        email: Option<String>,
        #[serde(default)]
        strict: bool,
    },
}

fn default_proxy_port() -> u16 {
    8045
}

#[derive(Debug, Clone, Deserialize)]
struct ServeRequest {
    id: u64,
    #[serde(flatten)]
    command: ServeCommand,
}

#[derive(Debug, Clone, Serialize)]
struct ServeResponse {
    id: u64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl ServeResponse {
    fn ok(id: u64, result: impl Serialize) -> Result<Self> {
        Ok(Self {
            id,
            ok: true,
            result: Some(serde_json::to_value(result)?),
            error: None,
        })
    }

    fn err(id: u64, message: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(message.into()),
        }
    }
}

fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(8)
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .context("Failed to build HTTP client")
}

fn fmt_pct(val: Option<f64>) -> String {
    match val {
        Some(v) => format!("{v:5.1}%"),
        None => "   -  ".to_string(),
    }
}

fn print_status_table(accounts: &[Account], elapsed_ms: u128) {
    println!(
        "{:<2} {:<34} {:<7} {:<20} {:>7} {:>7} {:>7} {:>7}",
        "", "EMAIL", "TIER", "STATUS", "GEM 5H", "GEM WK", "CLD 5H", "CLD WK"
    );
    println!("{}", "-".repeat(98));
    for acc in accounts {
        let marker = if acc.is_active { "*" } else { " " };
        println!(
            "{:<2} {:<34} {:<7} {:<20} {:>7} {:>7} {:>7} {:>7}",
            marker,
            acc.email,
            acc.tier().to_string(),
            acc.status.to_string(),
            fmt_pct(acc.gemini_5h()),
            fmt_pct(acc.gemini_weekly()),
            fmt_pct(acc.claude_5h()),
            fmt_pct(acc.claude_weekly()),
        );
    }
    let ready = accounts.iter().filter(|a| a.status.is_ready()).count();
    let blocked = accounts.iter().filter(|a| a.status.is_blocked()).count();
    println!(
        "\nTotal: {} accounts ({} READY, {} BLOCKED) — polled concurrently in {}ms",
        accounts.len(),
        ready,
        blocked,
        elapsed_ms
    );
}

fn apply_app_storage_active_in_memory(accounts: &mut [Account]) {
    if let Some(app_email) = switcher::read_active_email_from_app_storage() {
        let found = accounts
            .iter()
            .any(|a| a.email.eq_ignore_ascii_case(&app_email));
        for a in accounts {
            a.is_active = found && a.email.eq_ignore_ascii_case(&app_email);
        }
    }
}

fn find_unique_account(accounts: &[Account], email: &str) -> Result<Account> {
    accounts
        .iter()
        .find(|a| a.email.eq_ignore_ascii_case(email))
        .or_else(|| {
            let lower = email.to_ascii_lowercase();
            let matches: Vec<&Account> = accounts
                .iter()
                .filter(|a| a.email.to_ascii_lowercase().starts_with(&lower))
                .collect();
            if matches.len() == 1 {
                Some(matches[0])
            } else {
                None
            }
        })
        .cloned()
        .with_context(|| format!("No unique account matching '{email}'"))
}

async fn exec_status(
    client: &reqwest::Client,
    db_path: &Path,
    cached: bool,
    active_only: bool,
    full_pool: bool,
) -> Result<(Vec<Account>, StatusPayload)> {
    let start = Instant::now();
    if active_only && !full_pool && !cached {
        let mut active_opt = db::load_active_account(db_path)?;
        if let Some(app_email) = switcher::read_active_email_from_app_storage() {
            if active_opt
                .as_ref()
                .is_none_or(|a| !a.email.eq_ignore_ascii_case(&app_email))
            {
                let mut accounts = db::load_accounts(db_path)?;
                apply_app_storage_active_in_memory(&mut accounts);
                active_opt = accounts.into_iter().find(|a| a.is_active);
            }
        }
        let result_accounts = if let Some(prev) = active_opt {
            let prev_access = prev.token.access_token.clone();
            let prev_project = prev.token.project_id.clone();
            let prev_status = prev.status.clone();
            let prev_reason = prev.status_reason.clone();
            let prev_g5 = prev.gemini_5h();
            let prev_gw = prev.gemini_weekly();
            let prev_c5 = prev.claude_5h();
            let prev_cw = prev.claude_weekly();
            let prev_g5_rst = prev.quota.as_ref().and_then(|q| q.gemini_5h_reset.clone());
            let prev_gw_rst = prev.quota.as_ref().and_then(|q| q.gemini_weekly_reset.clone());
            let prev_c5_rst = prev.quota.as_ref().and_then(|q| q.claude_5h_reset.clone());
            let prev_cw_rst = prev.quota.as_ref().and_then(|q| q.claude_weekly_reset.clone());
            let polled = quota::poll_account(client, &prev).await;
            let cur_g5_rst = polled.quota.as_ref().and_then(|q| q.gemini_5h_reset.as_ref());
            let cur_gw_rst = polled.quota.as_ref().and_then(|q| q.gemini_weekly_reset.as_ref());
            let cur_c5_rst = polled.quota.as_ref().and_then(|q| q.claude_5h_reset.as_ref());
            let cur_cw_rst = polled.quota.as_ref().and_then(|q| q.claude_weekly_reset.as_ref());
            if polled.status != prev_status
                || polled.status_reason != prev_reason
                || polled.token.access_token != prev_access
                || polled.token.project_id != prev_project
                || polled.gemini_5h() != prev_g5
                || polled.gemini_weekly() != prev_gw
                || polled.claude_5h() != prev_c5
                || polled.claude_weekly() != prev_cw
                || cur_g5_rst != prev_g5_rst.as_ref()
                || cur_gw_rst != prev_gw_rst.as_ref()
                || cur_c5_rst != prev_c5_rst.as_ref()
                || cur_cw_rst != prev_cw_rst.as_ref()
            {
                let _ = db::save_account_state(db_path, &polled);
            }
            vec![polled]
        } else {
            Vec::new()
        };
        let elapsed_ms = start.elapsed().as_millis() as u64;
        let payload = StatusPayload::from_accounts(
            &result_accounts,
            elapsed_ms,
            cached,
            active_only,
            db_path,
        );
        return Ok((result_accounts, payload));
    }

    let mut accounts = db::load_accounts(db_path)?;
    apply_app_storage_active_in_memory(&mut accounts);

    let result_accounts = if cached {
        accounts
    } else if active_only {
        if let Some(idx) = accounts.iter().position(|a| a.is_active) {
            let prev = &accounts[idx];
            let prev_access = prev.token.access_token.clone();
            let prev_project = prev.token.project_id.clone();
            let prev_status = prev.status.clone();
            let prev_reason = prev.status_reason.clone();
            let prev_g5 = prev.gemini_5h();
            let prev_gw = prev.gemini_weekly();
            let prev_c5 = prev.claude_5h();
            let prev_cw = prev.claude_weekly();
            let prev_g5_rst = prev.quota.as_ref().and_then(|q| q.gemini_5h_reset.clone());
            let prev_gw_rst = prev.quota.as_ref().and_then(|q| q.gemini_weekly_reset.clone());
            let prev_c5_rst = prev.quota.as_ref().and_then(|q| q.claude_5h_reset.clone());
            let prev_cw_rst = prev.quota.as_ref().and_then(|q| q.claude_weekly_reset.clone());
            let polled = quota::poll_account(client, prev).await;
            let cur_g5_rst = polled.quota.as_ref().and_then(|q| q.gemini_5h_reset.as_ref());
            let cur_gw_rst = polled.quota.as_ref().and_then(|q| q.gemini_weekly_reset.as_ref());
            let cur_c5_rst = polled.quota.as_ref().and_then(|q| q.claude_5h_reset.as_ref());
            let cur_cw_rst = polled.quota.as_ref().and_then(|q| q.claude_weekly_reset.as_ref());
            if polled.status != prev_status
                || polled.status_reason != prev_reason
                || polled.token.access_token != prev_access
                || polled.token.project_id != prev_project
                || polled.gemini_5h() != prev_g5
                || polled.gemini_weekly() != prev_gw
                || polled.claude_5h() != prev_c5
                || polled.claude_weekly() != prev_cw
                || cur_g5_rst != prev_g5_rst.as_ref()
                || cur_gw_rst != prev_gw_rst.as_ref()
                || cur_c5_rst != prev_c5_rst.as_ref()
                || cur_cw_rst != prev_cw_rst.as_ref()
            {
                let _ = db::save_account_state(db_path, &polled);
            }
            accounts[idx] = polled;
        }
        accounts
    } else {
        quota::poll_all_accounts(client, &accounts).await
    };

    let elapsed_ms = start.elapsed().as_millis() as u64;
    let payload = StatusPayload::from_accounts(
        &result_accounts,
        elapsed_ms,
        cached,
        active_only,
        db_path,
    );
    Ok((result_accounts, payload))
}

async fn exec_refresh(
    client: &reqwest::Client,
    db_path: &Path,
) -> Result<(Vec<Account>, StatusPayload)> {
    let accounts = db::load_accounts(db_path)?;
    let start = Instant::now();
    let mut polled = quota::poll_all_accounts(client, &accounts).await;
    db::save_accounts_batch(db_path, &polled)?;
    apply_app_storage_active_in_memory(&mut polled);
    let elapsed_ms = start.elapsed().as_millis() as u64;
    let payload = StatusPayload::from_accounts(&polled, elapsed_ms, false, false, db_path);
    Ok((polled, payload))
}

async fn exec_switch(
    client: &reqwest::Client,
    db_path: &Path,
    email: &str,
    no_resume: bool,
) -> Result<(SwitchResult, SwitchPayload)> {
    let accounts = db::load_accounts(db_path)?;
    let from_email = switcher::read_active_email_from_app_storage()
        .or_else(|| accounts.iter().find(|a| a.is_active).map(|a| a.email.clone()));
    let target = find_unique_account(&accounts, email)?;

    let (result, updated_account) = switcher::switch_to_account_with_refresh(
        client,
        &target,
        from_email.as_deref(),
        !no_resume,
    )
    .await?;

    db::save_account_state(db_path, &updated_account)?;
    db::set_active_account(db_path, &updated_account.id)?;
    let payload = SwitchPayload::from_result(&result, None);
    Ok((result, payload))
}

async fn exec_next(
    client: &reqwest::Client,
    db_path: &Path,
    family: WatchFamily,
    strategy: SwitchStrategy,
    threshold: f64,
    exclude: &[String],
    no_resume: bool,
) -> Result<(SwitchResult, SwitchPayload)> {
    let accounts = db::load_accounts(db_path)?;
    let from_email = switcher::read_active_email_from_app_storage()
        .or_else(|| accounts.iter().find(|a| a.is_active).map(|a| a.email.clone()));
    let active_id = from_email
        .as_deref()
        .and_then(|em| {
            accounts
                .iter()
                .find(|a| a.email.eq_ignore_ascii_case(em))
                .map(|a| a.id.clone())
        })
        .or_else(|| accounts.iter().find(|a| a.is_active).map(|a| a.id.clone()));

    let mut effective_exclude: Vec<String> = exclude.to_vec();
    if let Ok((Some(pinned), _)) = db::get_proxy_pin(db_path) {
        if !effective_exclude
            .iter()
            .any(|e| e.eq_ignore_ascii_case(&pinned))
        {
            effective_exclude.push(pinned);
        }
    }
    let mut last_err: Option<anyhow::Error> = None;

    // Fast path: live-verify top cached candidate and try switching; on switch failure, exclude and retry.
    if let Some(cached_top) = daemon::pick_best_candidate_with_strategy(
        &accounts,
        active_id.as_deref(),
        true,
        threshold,
        family,
        strategy,
        &effective_exclude,
    ) {
        let verified = quota::poll_account(client, cached_top).await;
        let _ = db::save_account_state(db_path, &verified);
        let still_ok = verified.status.is_ready()
            && verified
                .quota
                .as_ref()
                .map(|q| {
                    !q.is_forbidden.unwrap_or(false)
                        && q.min_remaining_for_family(family) > threshold
                })
                .unwrap_or(false);
        if still_ok {
            match switcher::switch_to_account_with_refresh(
                client,
                &verified,
                from_email.as_deref(),
                !no_resume,
            )
            .await
            {
                Ok((result, updated_account)) => {
                    db::save_account_state(db_path, &updated_account)?;
                    db::set_active_account(db_path, &updated_account.id)?;
                    let payload = SwitchPayload::from_result(&result, Some(family));
                    return Ok((result, payload));
                }
                Err(e) => {
                    effective_exclude.push(verified.email.clone());
                    last_err = Some(e);
                }
            }
        } else {
            effective_exclude.push(verified.email.clone());
        }
    }

    // Fallback: poll remaining eligible pool (filtering out already-failed/excluded emails) and retry.
    let pool_to_poll: Vec<Account> = accounts
        .iter()
        .filter(|a| {
            !effective_exclude
                .iter()
                .any(|e| e.eq_ignore_ascii_case(&a.email))
        })
        .cloned()
        .collect();
    let polled = quota::poll_all_accounts(client, &pool_to_poll).await;
    db::save_accounts_batch(db_path, &polled)?;

    while let Some(best) = daemon::pick_best_candidate_with_strategy(
        &polled,
        active_id.as_deref(),
        true,
        threshold,
        family,
        strategy,
        &effective_exclude,
    ) {
        match switcher::switch_to_account_with_refresh(
            client,
            best,
            from_email.as_deref(),
            !no_resume,
        )
        .await
        {
            Ok((result, updated_account)) => {
                db::save_account_state(db_path, &updated_account)?;
                db::set_active_account(db_path, &updated_account.id)?;
                let payload = SwitchPayload::from_result(&result, Some(family));
                return Ok((result, payload));
            }
            Err(e) => {
                effective_exclude.push(best.email.clone());
                last_err = Some(e);
            }
        }
    }

    if let Some(err) = last_err {
        Err(err)
    } else {
        anyhow::bail!("No READY {family} candidate > {threshold:.1}% available")
    }
}

fn exec_remove(db_path: &Path, email: &str) -> Result<RemoveAccountPayload> {
    let removed = db::remove_account(db_path, email)?
        .with_context(|| format!("Account '{email}' not found in {}", db_path.display()))?;
    Ok(RemoveAccountPayload {
        removed: true,
        email: removed,
    })
}

async fn exec_verify_url(
    client: &reqwest::Client,
    db_path: &Path,
    email: &str,
    open: bool,
) -> Result<VerifyUrlPayload> {
    let accounts = db::load_accounts(db_path)?;
    let mut target = find_unique_account(&accounts, email)?;
    let (fresh_token, refreshed) = oauth::ensure_fresh_token(client, &target.token).await?;
    if refreshed {
        target.token = fresh_token;
        let _ = db::save_account_state(db_path, &target);
    }

    let validation_url = quota::fetch_validation_url(client, &target.token).await?;
    let wrapped_url = validation_url
        .as_deref()
        .map(|u| quota::wrap_account_chooser_url(&target.email, u));

    let mut opened = false;
    if open {
        if let Some(ref url) = wrapped_url {
            let status = std::process::Command::new("/usr/bin/open")
                .arg(url)
                .status()
                .context("Failed to launch /usr/bin/open")?;
            opened = status.success();
        }
    }

    Ok(VerifyUrlPayload {
        email: target.email,
        validation_url,
        wrapped_url,
        opened,
    })
}

fn exec_sync_active(db_path: &Path) -> Result<SyncActivePayload> {
    let email = switcher::read_active_email_from_app_storage()
        .context("Could not read agy.onboarding.lastLoginUsername from app_storage.json")?;
    let matched = db::set_active_by_email(db_path, &email)?;
    Ok(SyncActivePayload {
        active_email: email,
        matched,
    })
}

async fn handle_serve_request(
    client: &reqwest::Client,
    db_path: &Path,
    proxy_mgr: &ProxyManager,
    req: ServeRequest,
) -> ServeResponse {
    let id = req.id;
    let res: Result<Value> = async {
        match req.command {
            ServeCommand::Ping => Ok(serde_json::json!({ "pong": true })),
            ServeCommand::Status {
                cached,
                active_only,
            } => {
                let (_, payload) = exec_status(client, db_path, cached, active_only, true).await?;
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::Refresh => {
                let (_, payload) = exec_refresh(client, db_path).await?;
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::Switch { email, no_resume } => {
                let (_, payload) = exec_switch(client, db_path, &email, no_resume).await?;
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::Next {
                family,
                strategy,
                threshold,
                exclude,
                no_resume,
            } => {
                let (_, payload) = exec_next(
                    client,
                    db_path,
                    family,
                    strategy,
                    threshold,
                    &exclude,
                    no_resume,
                )
                .await?;
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::Remove { email } => {
                let payload = exec_remove(db_path, &email)?;
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::VerifyUrl { email, open } => {
                let payload = exec_verify_url(client, db_path, &email, open).await?;
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::SyncActive => {
                let payload = exec_sync_active(db_path)?;
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::ProxyStart {
                port,
                lan_access,
                api_key,
                model_aliases,
                idle_timeout_secs,
                max_logs,
                pinned_account,
                strict_pin,
            } => {
                let (effective_pin, effective_strict) = match (pinned_account, strict_pin) {
                    (Some(email), s) => {
                        let trimmed = email.trim();
                        let pin_opt = if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.to_ascii_lowercase())
                        };
                        let st = s.unwrap_or(false) && pin_opt.is_some();
                        let _ = db::set_proxy_pin(db_path, pin_opt.as_deref(), st);
                        (pin_opt, st)
                    }
                    (None, Some(s)) => {
                        let (db_pin, _) = db::get_proxy_pin(db_path).unwrap_or((None, false));
                        let st = s && db_pin.is_some();
                        let _ = db::set_proxy_pin(db_path, db_pin.as_deref(), st);
                        (db_pin, st)
                    }
                    (None, None) => db::get_proxy_pin(db_path).unwrap_or((None, false)),
                };
                let cfg = ProxyConfig {
                    port,
                    lan_access,
                    api_key,
                    model_aliases,
                    idle_timeout_secs,
                    max_logs,
                    pinned_account: effective_pin,
                    strict_pin: effective_strict,
                };
                let payload = proxy_mgr
                    .start(cfg, db_path.to_path_buf(), client.clone())
                    .await?;
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::ProxyStop => {
                let payload = proxy_mgr.stop().await;
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::ProxyStatus {
                since_seq,
                max_logs,
            } => {
                let payload = proxy_mgr.status_since(since_seq, max_logs);
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::ProxyClearLogs => {
                let payload = proxy_mgr.clear_logs();
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::ProxyResetCooldowns => {
                let payload = proxy_mgr.reset_cooldowns();
                Ok(serde_json::to_value(payload)?)
            }
            ServeCommand::ProxySetPin { email, strict } => {
                let payload = proxy_mgr.set_pin(email, strict).await;
                Ok(serde_json::to_value(payload)?)
            }
        }
    }
    .await;

    match res {
        Ok(val) => ServeResponse::ok(id, val)
            .unwrap_or_else(|e| ServeResponse::err(id, format!("Serialization error: {e}"))),
        Err(e) => ServeResponse::err(id, format!("{e:#}")),
    }
}

fn is_slow_serve_command(cmd: &ServeCommand) -> bool {
    matches!(
        cmd,
        ServeCommand::Status { cached: false, .. }
            | ServeCommand::Refresh
            | ServeCommand::Switch { .. }
            | ServeCommand::Next { .. }
            | ServeCommand::VerifyUrl { .. }
    )
}

fn is_mutating_switch_command(cmd: &ServeCommand) -> bool {
    matches!(cmd, ServeCommand::Switch { .. } | ServeCommand::Next { .. })
}

async fn run_serve(client: &reqwest::Client, db_path: &Path) -> Result<()> {
    const MAX_SERVE_LINE_BYTES: usize = 1024 * 1024;
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut buf = Vec::with_capacity(1024);
    let proxy_mgr = ProxyManager::new();
    let switch_lock = Arc::new(AsyncMutex::new(()));
    let (resp_tx, mut resp_rx) = mpsc::unbounded_channel::<ServeResponse>();
    let (pipe_closed_tx, mut pipe_closed_rx) = tokio::sync::watch::channel(false);

    let writer_handle = tokio::spawn(async move {
        let stdout = std::io::stdout();
        while let Some(resp) = resp_rx.recv().await {
            let Ok(encoded) = serde_json::to_string(&resp) else {
                continue;
            };
            let write_res = {
                let mut out = stdout.lock();
                writeln!(out, "{encoded}").and_then(|_| out.flush())
            };
            if let Err(e) = write_res {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    eprintln!("serve stdout write error: {e}");
                }
                let _ = pipe_closed_tx.send(true);
                break;
            }
        }
    });

    loop {
        buf.clear();
        let read_res = {
            let mut limited = (&mut reader).take((MAX_SERVE_LINE_BYTES + 1) as u64);
            tokio::select! {
                _ = pipe_closed_rx.changed() => {
                    if *pipe_closed_rx.borrow() {
                        break;
                    }
                    continue;
                }
                res = limited.read_until(b'\n', &mut buf) => res,
            }
        };
        let _n = match read_res {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                eprintln!("serve stdin read error: {e}");
                break;
            }
        };
        if buf.len() > MAX_SERVE_LINE_BYTES && !buf.ends_with(b"\n") {
            loop {
                let chunk = reader.fill_buf().await?;
                if chunk.is_empty() {
                    break;
                }
                if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    break;
                }
                let len = chunk.len();
                reader.consume(len);
            }
            if resp_tx
                .send(ServeResponse::err(0, "Request line too large (max 1 MiB)"))
                .is_err()
            {
                break;
            }
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<ServeRequest>(trimmed) {
            Ok(req) => {
                if is_slow_serve_command(&req.command) {
                    let c = client.clone();
                    let p = db_path.to_path_buf();
                    let pm = proxy_mgr.clone();
                    let tx = resp_tx.clone();
                    let sl = Arc::clone(&switch_lock);
                    tokio::spawn(async move {
                        let _guard = if is_mutating_switch_command(&req.command) {
                            Some(sl.lock().await)
                        } else {
                            None
                        };
                        let resp = handle_serve_request(&c, &p, &pm, req).await;
                        let _ = tx.send(resp);
                    });
                } else {
                    let resp = handle_serve_request(client, db_path, &proxy_mgr, req).await;
                    if resp_tx.send(resp).is_err() {
                        break;
                    }
                }
            }
            Err(e) => {
                let fallback_id = serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .and_then(|v| v.get("id").and_then(|id| id.as_u64()))
                    .unwrap_or(0);
                if resp_tx
                    .send(ServeResponse::err(
                        fallback_id,
                        format!("Invalid request JSON: {e}"),
                    ))
                    .is_err()
                {
                    break;
                }
            }
        }
    }

    drop(resp_tx);
    let _ = writer_handle.await;
    let _ = proxy_mgr.stop().await;
    Ok(())
}

async fn run(cli: Cli) -> Result<()> {
    let db_path = match cli.db {
        Some(p) => p,
        None => db::default_db_path()?,
    };

    match cli.command {
        Commands::Status {
            json,
            cached,
            active_only,
        } => {
            let client = build_http_client()?;
            let (result_accounts, payload) =
                exec_status(&client, &db_path, cached, active_only, json).await?;
            if json {
                println!("{}", serde_json::to_string(&payload)?);
            } else {
                print_status_table(&result_accounts, payload.elapsed_ms as u128);
            }
        }
        Commands::Refresh { json } => {
            let client = build_http_client()?;
            let (polled, payload) = exec_refresh(&client, &db_path).await?;
            if json {
                println!("{}", serde_json::to_string(&payload)?);
            } else {
                print_status_table(&polled, payload.elapsed_ms as u128);
                println!("Saved updated quotas and tokens to {}", db_path.display());
            }
        }
        Commands::Switch {
            email,
            no_resume,
            json,
        } => {
            let client = build_http_client()?;
            let (result, payload) = exec_switch(&client, &db_path, &email, no_resume).await?;
            if json {
                println!("{}", serde_json::to_string(&payload)?);
            } else {
                println!(
                    "Switched {} -> {} in {}ms | keychain={} files={} app_storage={} restarted={} resumed={:?}",
                    result.switched_from.as_deref().unwrap_or("none"),
                    result.switched_to,
                    result.elapsed_ms,
                    result.keychain_updated,
                    result.files_synced,
                    result.app_storage_updated,
                    result.restarted,
                    result.resumed_conversation
                );
            }
        }
        Commands::Next {
            family,
            strategy,
            threshold,
            exclude,
            no_resume,
            json,
        } => {
            let client = build_http_client()?;
            let (result, payload) = exec_next(
                &client,
                &db_path,
                family,
                strategy,
                threshold,
                &exclude,
                no_resume,
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string(&payload)?);
            } else {
                println!(
                    "Switched ({family}) {} -> {} in {}ms | keychain={} files={} app_storage={} restarted={} resumed={:?}",
                    result.switched_from.as_deref().unwrap_or("none"),
                    result.switched_to,
                    result.elapsed_ms,
                    result.keychain_updated,
                    result.files_synced,
                    result.app_storage_updated,
                    result.restarted,
                    result.resumed_conversation
                );
            }
        }
        Commands::Remove { email, json } => {
            let payload = exec_remove(&db_path, &email)?;
            if json {
                println!("{}", serde_json::to_string(&payload)?);
            } else {
                println!("Removed {} from {}", payload.email, db_path.display());
            }
        }
        Commands::VerifyUrl { email, open, json } => {
            let client = build_http_client()?;
            let payload = exec_verify_url(&client, &db_path, &email, open).await?;
            if json {
                println!("{}", serde_json::to_string(&payload)?);
            } else if let Some(ref w) = payload.wrapped_url {
                println!("Verification URL for {}: {w}", payload.email);
            } else {
                println!("Account {} does not require validation.", payload.email);
            }
        }
        Commands::SyncActive { json } => {
            let payload = exec_sync_active(&db_path)?;
            if json {
                println!("{}", serde_json::to_string(&payload)?);
            } else if payload.matched {
                println!("Synced active account in DB to: {}", payload.active_email);
            } else {
                anyhow::bail!(
                    "Account '{}' from app_storage.json was not found in {}",
                    payload.active_email,
                    db_path.display()
                );
            }
        }
        Commands::Add {
            timeout_secs,
            no_browser,
            json,
        } => {
            let start = Instant::now();
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()?;
            let (email, name, avatar_url, token) =
                oauth::login_with_google_loopback(&client, timeout_secs, !no_browser).await?;
            let (upserted, updated_existing) = db::upsert_account(
                &db_path,
                &email,
                name.as_deref(),
                avatar_url.as_deref(),
                &token,
            )?;
            let polled = quota::poll_account(&client, &upserted).await;
            db::save_account_state(&db_path, &polled)?;
            let elapsed_ms = start.elapsed().as_millis() as u64;

            if json {
                let payload = AddAccountPayload {
                    added: true,
                    updated_existing,
                    account: AccountSummary::from(&polled),
                    elapsed_ms,
                };
                println!("{}", serde_json::to_string(&payload)?);
            } else {
                let verb = if updated_existing { "Updated" } else { "Added" };
                println!(
                    "{verb} {} ({}, {}) in {}ms",
                    polled.email,
                    polled.tier(),
                    polled.status,
                    elapsed_ms
                );
            }
        }
        Commands::Serve => {
            let client = build_http_client()?;
            run_serve(&client, &db_path).await?;
        }
        Commands::Proxy {
            port,
            lan,
            api_key,
            idle_timeout,
            account,
            strict,
            save_pin,
        } => {
            let client = build_http_client()?;
            let mgr = ProxyManager::new();
            let (pinned_account, strict_pin) = if let Some(ref acc) = account {
                let trimmed = acc.trim();
                let pin_opt = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_ascii_lowercase())
                };
                let st = strict && pin_opt.is_some();
                if save_pin {
                    db::set_proxy_pin(&db_path, pin_opt.as_deref(), st)?;
                }
                (pin_opt, st)
            } else {
                let (db_pin, db_strict) = db::get_proxy_pin(&db_path).unwrap_or((None, false));
                (db_pin, db_strict || strict)
            };
            let cfg = ProxyConfig {
                port,
                lan_access: lan,
                api_key,
                model_aliases: HashMap::new(),
                idle_timeout_secs: idle_timeout,
                max_logs: None,
                pinned_account,
                strict_pin,
            };
            let status = mgr.start(cfg, db_path, client).await?;
            eprintln!(
                "gravity-switch proxy listening on http://{}:{} (auth={}, pin={:?}, strict={})",
                status.bind_addr,
                status.port,
                status.api_key_set,
                status.pinned_account,
                status.strict_pin
            );
            tokio::signal::ctrl_c().await?;
            let _ = mgr.stop().await;
            eprintln!("gravity-switch proxy stopped.");
        }
        Commands::ProxyPin {
            email,
            strict,
            clear,
            json,
        } => {
            if clear {
                db::set_proxy_pin(&db_path, None, false)?;
            } else if let Some(ref em) = email {
                db::set_proxy_pin(&db_path, Some(em), strict)?;
            }
            let (pinned_account, strict_pin) = db::get_proxy_pin(&db_path)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&serde_json::json!({
                        "pinned_account": pinned_account,
                        "strict_pin": strict_pin,
                    }))?
                );
            } else if let Some(ref em) = pinned_account {
                println!(
                    "Pinned proxy account: {} (strict={})",
                    em, strict_pin
                );
            } else {
                println!("No proxy account pinned (full pool mode).");
            }
        }
        Commands::Daemon {
            active_secs,
            pool_secs,
            threshold,
            family,
            strategy,
            exclude,
            no_resume,
        } => {
            let cfg = DaemonConfig {
                active_poll_secs: active_secs,
                pool_poll_secs: pool_secs,
                switch_threshold_pct: threshold,
                auto_switch: true,
                auto_resume: !no_resume,
                prefer_pro: true,
                watch_family: family,
            };
            daemon::run_daemon_with_options(db_path, cfg, strategy, exclude).await?;
        }
        Commands::Tui => {
            let cfg = DaemonConfig::default();
            tui::run_tui(db_path, cfg).await?;
        }
    }

    Ok(())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let cli = Cli::parse();
    let wants_json = cli.command.wants_json();
    if let Err(e) = run(cli).await {
        if wants_json {
            let err_json = serde_json::json!({ "error": format!("{e:#}") });
            println!("{err_json}");
        } else {
            eprintln!("Error: {e:#}");
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{QuotaSnapshot, TokenData};

    #[test]
    fn test_status_payload_serialization() {
        let acc = Account {
            id: "id-1".to_string(),
            email: "user@example.com".to_string(),
            token: TokenData::default(),
            quota: Some(QuotaSnapshot {
                tier: AccountTier::Pro,
                status: AccountStatus::Ready,
                gemini_5h_pct: Some(59.4),
                gemini_weekly_pct: Some(66.7),
                claude_5h_pct: Some(100.0),
                claude_weekly_pct: Some(100.0),
                gemini_5h_reset: Some("2026-12-22T01:00:00Z".to_string()),
                project_id: Some("proj-1".to_string()),
                checked_at_ms: Some(1797112000000),
                ..Default::default()
            }),
            status: AccountStatus::Ready,
            status_reason: None,
            is_active: true,
        };

        let payload = StatusPayload::from_accounts(
            &[acc],
            12,
            true,
            false,
            Path::new("/tmp/cloud_accounts.db"),
        );
        let val: serde_json::Value = serde_json::to_value(&payload).unwrap();
        assert_eq!(val["elapsed_ms"], 12);
        assert_eq!(val["cached"], true);
        assert_eq!(val["active_only"], false);
        assert_eq!(val["ready_count"], 1);
        assert_eq!(val["blocked_count"], 0);
        assert_eq!(val["accounts"][0]["email"], "user@example.com");
        assert_eq!(val["accounts"][0]["tier"], "pro");
        assert_eq!(val["accounts"][0]["status"], "READY");
        assert_eq!(val["accounts"][0]["gemini_5h"], 59.4);
        assert_eq!(val["accounts"][0]["project_id"], "proj-1");
    }

    #[test]
    fn test_switch_and_sync_active_payload_serialization() {
        let sr = SwitchResult {
            switched_from: Some("a@example.com".to_string()),
            switched_to: "b@example.com".to_string(),
            keychain_updated: true,
            files_synced: true,
            app_storage_updated: true,
            restarted: true,
            resumed_conversation: None,
            elapsed_ms: 1840,
            message: "ok".to_string(),
        };
        let sp = SwitchPayload::from_result(&sr, Some(WatchFamily::Both));
        let v1: serde_json::Value = serde_json::to_value(&sp).unwrap();
        assert_eq!(v1["family"], "both");
        assert_eq!(v1["switched_to"], "b@example.com");
        assert_eq!(v1["elapsed_ms"], 1840);

        let sp_manual = SwitchPayload::from_result(&sr, None);
        let v2: serde_json::Value = serde_json::to_value(&sp_manual).unwrap();
        assert!(v2["family"].is_null());

        let sync = SyncActivePayload {
            active_email: "a@example.com".to_string(),
            matched: true,
        };
        let v3: serde_json::Value = serde_json::to_value(&sync).unwrap();
        assert_eq!(v3["active_email"], "a@example.com");
        assert_eq!(v3["matched"], true);

        let add = AddAccountPayload {
            added: true,
            updated_existing: false,
            account: AccountSummary::from(&Account {
                id: "id-2".to_string(),
                email: "new@example.com".to_string(),
                token: TokenData::default(),
                quota: None,
                status: AccountStatus::Ready,
                status_reason: None,
                is_active: false,
            }),
            elapsed_ms: 912,
        };
        let v4: serde_json::Value = serde_json::to_value(&add).unwrap();
        assert_eq!(v4["added"], true);
        assert_eq!(v4["updated_existing"], false);
        assert_eq!(v4["account"]["email"], "new@example.com");
        assert_eq!(v4["elapsed_ms"], 912);
    }

    #[test]
    fn test_serve_request_deserialization_and_response_serialization() {
        let ping: ServeRequest = serde_json::from_str(r#"{"id":1,"cmd":"ping"}"#).unwrap();
        assert_eq!(ping.id, 1);
        assert!(matches!(ping.command, ServeCommand::Ping));

        let status: ServeRequest = serde_json::from_str(
            r#"{"id":2,"cmd":"status","cached":false,"active_only":true}"#,
        )
        .unwrap();
        assert_eq!(status.id, 2);
        assert!(matches!(
            status.command,
            ServeCommand::Status {
                cached: false,
                active_only: true
            }
        ));

        let next: ServeRequest = serde_json::from_str(
            r#"{"id":5,"cmd":"next","family":"gemini","strategy":"soonest-reset","exclude":["a@b.com"],"no_resume":true}"#,
        )
        .unwrap();
        assert!(matches!(
            next.command,
            ServeCommand::Next {
                family: WatchFamily::Gemini,
                strategy: SwitchStrategy::SoonestReset,
                no_resume: true,
                ..
            }
        ));

        let ok_resp = ServeResponse::ok(1, serde_json::json!({"pong": true})).unwrap();
        let ok_val: Value = serde_json::to_value(&ok_resp).unwrap();
        assert_eq!(ok_val["id"], 1);
        assert_eq!(ok_val["ok"], true);
        assert_eq!(ok_val["result"]["pong"], true);
        assert!(ok_val.get("error").is_none());

        let err_resp = ServeResponse::err(7, "boom");
        let err_val: Value = serde_json::to_value(&err_resp).unwrap();
        assert_eq!(err_val["id"], 7);
        assert_eq!(err_val["ok"], false);
        assert_eq!(err_val["error"], "boom");
        assert!(err_val.get("result").is_none());
    }
}
