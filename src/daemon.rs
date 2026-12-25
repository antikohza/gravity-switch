use crate::db;
use crate::quota;
use crate::switcher;
pub use crate::types::SwitchStrategy;
use crate::types::{Account, AccountStatus, DaemonConfig, WatchFamily};
use anyhow::{Context, Result};
use chrono::{DateTime, Local, Utc};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const FAILED_COOLDOWN_SECS: u64 = 120;
const DRAINED_COOLDOWN_SECS: u64 = 300;

struct DaemonLockGuard {
    _file: std::fs::File,
}

#[cfg(unix)]
fn try_flock_exclusive(file: &std::fs::File) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(unix))]
fn try_flock_exclusive(_file: &std::fs::File) -> Result<()> {
    Ok(())
}

fn acquire_daemon_lock(db_path: &Path) -> Result<DaemonLockGuard> {
    let lock_path = db_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("gravity-switch-daemon.lock");
    if let Some(parent) = lock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("Failed to open daemon lock at {}", lock_path.display()))?;

    try_flock_exclusive(&file).with_context(|| {
        let existing_pid = std::fs::read_to_string(&lock_path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        format!(
            "Another gravity-switch daemon is already running (PID {existing_pid}, lock {})",
            lock_path.display()
        )
    })?;

    use std::io::{Seek, SeekFrom, Write};
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let _ = writeln!(file, "{}", std::process::id());
    let _ = file.flush();
    Ok(DaemonLockGuard { _file: file })
}

/// Determine whether the active account should trigger an automatic switch for `family`.
pub fn should_auto_switch(
    active: &Account,
    threshold_pct: f64,
    family: WatchFamily,
) -> Option<String> {
    match active.status {
        AccountStatus::ValidationRequired => return Some("VALIDATION_REQUIRED".to_string()),
        AccountStatus::RateLimited => return Some("RATE_LIMITED".to_string()),
        AccountStatus::Expired => return Some("EXPIRED".to_string()),
        AccountStatus::Forbidden => return Some("FORBIDDEN".to_string()),
        _ => {}
    }

    if let Some(ref q) = active.quota {
        if q.is_forbidden.unwrap_or(false) {
            return Some("FORBIDDEN".to_string());
        }
        if matches!(family, WatchFamily::Gemini | WatchFamily::Both) {
            if let Some(g5) = q.gemini_5h_pct {
                if g5 <= threshold_pct {
                    return Some(format!("Gemini 5h quota {g5:.1}% <= {threshold_pct:.1}%"));
                }
            }
            if let Some(gw) = q.gemini_weekly_pct {
                if gw <= threshold_pct {
                    return Some(format!("Gemini weekly quota {gw:.1}% <= {threshold_pct:.1}%"));
                }
            }
        }
        if matches!(family, WatchFamily::Claude | WatchFamily::Both) {
            if let Some(c5) = q.claude_5h_pct {
                if c5 <= threshold_pct {
                    return Some(format!("Claude 5h quota {c5:.1}% <= {threshold_pct:.1}%"));
                }
            }
            if let Some(cw) = q.claude_weekly_pct {
                if cw <= threshold_pct {
                    return Some(format!("Claude weekly quota {cw:.1}% <= {threshold_pct:.1}%"));
                }
            }
        }
        let has_family_bucket = match family {
            WatchFamily::Gemini => q.gemini_5h_pct.is_some() || q.gemini_weekly_pct.is_some(),
            WatchFamily::Claude => q.claude_5h_pct.is_some() || q.claude_weekly_pct.is_some(),
            WatchFamily::Both => {
                q.gemini_5h_pct.is_some()
                    || q.gemini_weekly_pct.is_some()
                    || q.claude_5h_pct.is_some()
                    || q.claude_weekly_pct.is_some()
                    || q.quota_groups
                        .iter()
                        .any(|g| g.buckets.iter().any(|b| b.remaining_fraction.is_some()))
            }
        };
        if has_family_bucket {
            let min_pct = q.min_remaining_for_family(family);
            if min_pct <= threshold_pct {
                return Some(format!(
                    "{family} min quota {min_pct:.1}% <= {threshold_pct:.1}%"
                ));
            }
        }
    }

    None
}

/// Pick the highest-quota READY account (preferring Pro/Ultra when `prefer_pro` is true).
pub fn pick_best_candidate<'a>(
    accounts: &'a [Account],
    exclude_id: Option<&str>,
    prefer_pro: bool,
    threshold_pct: f64,
    family: WatchFamily,
) -> Option<&'a Account> {
    pick_best_candidate_with_strategy(
        accounts,
        exclude_id,
        prefer_pro,
        threshold_pct,
        family,
        SwitchStrategy::HighestQuota,
        &[],
    )
}

fn parse_future_reset_ts(raw: Option<&str>, now_ts: i64) -> Option<i64> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let dt = DateTime::parse_from_rfc3339(s).ok()?.with_timezone(&Utc);
    let ts = dt.timestamp();
    if ts > now_ts {
        Some(ts)
    } else {
        None
    }
}

fn earliest_weekly_reset_for_family(account: &Account, family: WatchFamily, now_ts: i64) -> Option<i64> {
    let q = account.quota.as_ref()?;
    match family {
        WatchFamily::Gemini => parse_future_reset_ts(q.gemini_weekly_reset.as_deref(), now_ts),
        WatchFamily::Claude => parse_future_reset_ts(q.claude_weekly_reset.as_deref(), now_ts),
        WatchFamily::Both => {
            let g = parse_future_reset_ts(q.gemini_weekly_reset.as_deref(), now_ts);
            let c = parse_future_reset_ts(q.claude_weekly_reset.as_deref(), now_ts);
            match (g, c) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        }
    }
}

/// Pick the best READY account according to `strategy`, excluding `exclude_id` and `excluded_emails`.
pub fn pick_best_candidate_with_strategy<'a>(
    accounts: &'a [Account],
    exclude_id: Option<&str>,
    prefer_pro: bool,
    threshold_pct: f64,
    family: WatchFamily,
    strategy: SwitchStrategy,
    excluded_emails: &[String],
) -> Option<&'a Account> {
    let mut skip_ids: HashSet<String> = HashSet::new();
    if !excluded_emails.is_empty() {
        for acc in accounts {
            if excluded_emails
                .iter()
                .any(|e| e.eq_ignore_ascii_case(&acc.email))
            {
                skip_ids.insert(acc.id.clone());
            }
        }
    }
    pick_best_candidate_excluding_with_strategy(
        accounts,
        exclude_id,
        &skip_ids,
        prefer_pro,
        threshold_pct,
        family,
        strategy,
    )
}

fn pick_best_candidate_excluding_with_strategy<'a>(
    accounts: &'a [Account],
    exclude_id: Option<&str>,
    skip_ids: &HashSet<String>,
    prefer_pro: bool,
    threshold_pct: f64,
    family: WatchFamily,
    strategy: SwitchStrategy,
) -> Option<&'a Account> {
    let eligible: Vec<&Account> = accounts
        .iter()
        .filter(|a| {
            if Some(a.id.as_str()) == exclude_id || skip_ids.contains(&a.id) {
                return false;
            }
            if !a.status.is_ready() {
                return false;
            }
            match &a.quota {
                Some(q) => {
                    !q.is_forbidden.unwrap_or(false)
                        && q.min_remaining_for_family(family) > threshold_pct
                }
                None => false,
            }
        })
        .collect();

    if eligible.is_empty() {
        return None;
    }

    let pool: Vec<&Account> = if prefer_pro {
        let paid: Vec<&Account> = eligible
            .iter()
            .copied()
            .filter(|a| a.tier().is_paid())
            .collect();
        if !paid.is_empty() {
            paid
        } else {
            eligible
        }
    } else {
        eligible
    };

    match strategy {
        SwitchStrategy::HighestQuota => pool.into_iter().max_by(|a, b| {
            a.score_for_family(family)
                .partial_cmp(&b.score_for_family(family))
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        SwitchStrategy::SoonestReset => {
            let now_ts = Utc::now().timestamp();
            pool.into_iter().min_by(|a, b| {
                let ra = earliest_weekly_reset_for_family(a, family, now_ts);
                let rb = earliest_weekly_reset_for_family(b, family, now_ts);
                match (ra, rb) {
                    (Some(ta), Some(tb)) => ta.cmp(&tb).then_with(|| {
                        b.score_for_family(family)
                            .partial_cmp(&a.score_for_family(family))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    }),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => b
                        .score_for_family(family)
                        .partial_cmp(&a.score_for_family(family))
                        .unwrap_or(std::cmp::Ordering::Equal),
                }
            })
        }
    }
}

async fn perform_switch(
    client: &reqwest::Client,
    db_path: &Path,
    from_email: Option<&str>,
    candidate: &Account,
    auto_resume: bool,
    family: WatchFamily,
    reason: &str,
) -> bool {
    let ts = Local::now().format("%H:%M:%S");
    eprintln!(
        "[{ts}] Auto-switch triggered ({reason}): {} -> {} ({}, {family} min {:.1}%)",
        from_email.unwrap_or("none"),
        candidate.email,
        candidate.tier(),
        candidate
            .quota
            .as_ref()
            .map(|q| q.min_remaining_for_family(family))
            .unwrap_or(0.0)
    );

    match switcher::switch_to_account_with_refresh(client, candidate, from_email, auto_resume).await
    {
        Ok((sr, updated_account)) => {
            if let Err(e) = db::save_account_state(db_path, &updated_account) {
                eprintln!(
                    "[{ts}] Failed to save refreshed token for {}: {e}",
                    updated_account.email
                );
            }
            if let Err(e) = db::set_active_account(db_path, &updated_account.id) {
                eprintln!("[{ts}] Switch succeeded on disk/keychain, but DB active update failed: {e}");
            }
            eprintln!(
                "[{ts}] Switched to {} in {}ms ({})",
                sr.switched_to, sr.elapsed_ms, sr.message
            );
            true
        }
        Err(e) => {
            eprintln!("[{ts}] Switch to {} failed: {e}", candidate.email);
            false
        }
    }
}

fn apply_active_email_override(accounts: &mut [Account], app_email: Option<&str>) {
    let Some(email) = app_email.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let found = accounts
        .iter()
        .any(|a| a.email.eq_ignore_ascii_case(email));
    for a in accounts {
        a.is_active = found && a.email.eq_ignore_ascii_case(email);
    }
}

fn build_excluded_emails_with_static_and_pin(
    accounts: &[Account],
    failed_cooldowns: &mut HashMap<String, Instant>,
    drained_cooldowns: &mut HashMap<String, Instant>,
    static_excluded: &[String],
    pinned_proxy_email: Option<&str>,
) -> Vec<String> {
    let now = Instant::now();
    failed_cooldowns.retain(|_, t| now.duration_since(*t).as_secs() < FAILED_COOLDOWN_SECS);
    drained_cooldowns.retain(|_, t| now.duration_since(*t).as_secs() < DRAINED_COOLDOWN_SECS);

    let mut excluded_emails: Vec<String> = Vec::new();
    let mut push_unique = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        if !excluded_emails
            .iter()
            .any(|e| e.eq_ignore_ascii_case(trimmed))
        {
            excluded_emails.push(trimmed.to_ascii_lowercase());
        }
    };

    for email in drained_cooldowns.keys() {
        push_unique(email);
    }
    for acc in accounts {
        if failed_cooldowns.contains_key(&acc.id) {
            push_unique(&acc.email);
        }
    }
    for email in static_excluded {
        push_unique(email);
    }
    if let Some(pinned) = pinned_proxy_email {
        push_unique(pinned);
    }
    excluded_emails
}

fn prune_and_build_excluded_emails(
    db_path: &Path,
    accounts: &[Account],
    failed_cooldowns: &mut HashMap<String, Instant>,
    drained_cooldowns: &mut HashMap<String, Instant>,
    static_excluded: &[String],
) -> Vec<String> {
    let pinned_proxy_email = db::get_proxy_pin(db_path).ok().and_then(|(email, _)| email);
    build_excluded_emails_with_static_and_pin(
        accounts,
        failed_cooldowns,
        drained_cooldowns,
        static_excluded,
        pinned_proxy_email.as_deref(),
    )
}

#[allow(clippy::too_many_arguments)]
async fn switch_to_best_from_pool(
    client: &reqwest::Client,
    db_path: &Path,
    pool: &[Account],
    active: &Account,
    config: &DaemonConfig,
    strategy: SwitchStrategy,
    failed_cooldowns: &mut HashMap<String, Instant>,
    drained_cooldowns: &mut HashMap<String, Instant>,
    excluded_emails: &mut Vec<String>,
    reason: &str,
) -> bool {
    while let Some(best) = pick_best_candidate_with_strategy(
        pool,
        Some(&active.id),
        config.prefer_pro,
        config.switch_threshold_pct,
        config.watch_family,
        strategy,
        excluded_emails,
    ) {
        if perform_switch(
            client,
            db_path,
            Some(&active.email),
            best,
            config.auto_resume,
            config.watch_family,
            reason,
        )
        .await
        {
            drained_cooldowns.insert(active.email.to_ascii_lowercase(), Instant::now());
            return true;
        }
        failed_cooldowns.insert(best.id.clone(), Instant::now());
        excluded_emails.push(best.email.clone());
    }

    let ts = Local::now().format("%H:%M:%S");
    eprintln!(
        "[{ts}] Auto-switch needed ({reason}) but no READY {} candidate > {:.1}% found",
        config.watch_family, config.switch_threshold_pct
    );
    false
}

/// Instant auto-switch:
/// 1. Pick best cached READY candidate (skipping failed & drained cooldowns, static excludes, and pinned proxy account).
/// 2. Live-verify ONLY that single candidate (~250-400ms) and switch immediately if READY.
/// 3. Only poll the full pool if the top candidate is stale/blocked or cache is empty.
#[allow(clippy::too_many_arguments)]
async fn try_instant_auto_switch(
    client: &reqwest::Client,
    db_path: &Path,
    cached_accounts: &[Account],
    active: &Account,
    config: &DaemonConfig,
    strategy: SwitchStrategy,
    static_excluded: &[String],
    failed_cooldowns: &mut HashMap<String, Instant>,
    drained_cooldowns: &mut HashMap<String, Instant>,
    reason: &str,
) {
    let mut excluded_emails = prune_and_build_excluded_emails(
        db_path,
        cached_accounts,
        failed_cooldowns,
        drained_cooldowns,
        static_excluded,
    );

    // Fast path: live-verify only the top cached candidate(s).
    while let Some(cand) = pick_best_candidate_with_strategy(
        cached_accounts,
        Some(&active.id),
        config.prefer_pro,
        config.switch_threshold_pct,
        config.watch_family,
        strategy,
        &excluded_emails,
    ) {
        let verified = quota::poll_account(client, cand).await;
        let _ = db::save_account_state(db_path, &verified);

        let still_ok = verified.status.is_ready()
            && verified
                .quota
                .as_ref()
                .map(|q| {
                    !q.is_forbidden.unwrap_or(false)
                        && q.min_remaining_for_family(config.watch_family)
                            > config.switch_threshold_pct
                })
                .unwrap_or(false);

        if !still_ok {
            excluded_emails.push(verified.email.clone());
            break;
        }

        if perform_switch(
            client,
            db_path,
            Some(&active.email),
            &verified,
            config.auto_resume,
            config.watch_family,
            reason,
        )
        .await
        {
            drained_cooldowns.insert(active.email.to_ascii_lowercase(), Instant::now());
            return;
        }

        failed_cooldowns.insert(verified.id.clone(), Instant::now());
        excluded_emails.push(verified.email.clone());
    }

    // Fallback: poll full pool concurrently and pick best READY candidate.
    let fresh_pool = quota::poll_all_accounts(client, cached_accounts).await;
    let _ = db::save_accounts_batch(db_path, &fresh_pool);

    if let Some(current_app_email) = switcher::read_active_email_from_app_storage() {
        if !current_app_email.eq_ignore_ascii_case(&active.email) {
            return;
        }
    }

    // Re-read proxy pin after the async pool poll in case the user pinned an account mid-poll.
    if let Ok((Some(pinned), _)) = db::get_proxy_pin(db_path) {
        if !excluded_emails
            .iter()
            .any(|e| e.eq_ignore_ascii_case(&pinned))
        {
            excluded_emails.push(pinned.to_ascii_lowercase());
        }
    }

    switch_to_best_from_pool(
        client,
        db_path,
        &fresh_pool,
        active,
        config,
        strategy,
        failed_cooldowns,
        drained_cooldowns,
        &mut excluded_emails,
        reason,
    )
    .await;
}

/// Run the background monitor loop with default strategy (`HighestQuota`) and no extra excludes.
pub async fn run_daemon(db_path: PathBuf, config: DaemonConfig) -> Result<()> {
    run_daemon_with_options(db_path, config, SwitchStrategy::HighestQuota, Vec::new()).await
}

/// Run the background monitor loop:
/// - Active account polled every `config.active_poll_secs` (default 5s)
/// - Full pool polled every `config.pool_poll_secs` (default 60s)
/// - Always excludes any dedicated proxy-pinned account from desktop auto-switching.
pub async fn run_daemon_with_options(
    db_path: PathBuf,
    config: DaemonConfig,
    strategy: SwitchStrategy,
    excluded_emails: Vec<String>,
) -> Result<()> {
    let _lock = acquire_daemon_lock(&db_path)?;

    if let Some(app_email) = switcher::read_active_email_from_app_storage() {
        if let Ok(true) = db::set_active_by_email(&db_path, &app_email) {
            eprintln!("Synced active account from app_storage.json: {app_email}");
        }
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;

    let mut active_tick = tokio::time::interval(Duration::from_secs(config.active_poll_secs.max(1)));
    let mut pool_tick = tokio::time::interval(Duration::from_secs(config.pool_poll_secs.max(5)));
    active_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    pool_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut failed_cooldowns: HashMap<String, Instant> = HashMap::new();
    let mut drained_cooldowns: HashMap<String, Instant> = HashMap::new();

    eprintln!(
        "gravity-switch daemon started (active={}s, pool={}s, threshold={:.1}%, family={}, strategy={}, excluded={}, auto_switch={}, auto_resume={})",
        config.active_poll_secs,
        config.pool_poll_secs,
        config.switch_threshold_pct,
        config.watch_family,
        strategy,
        excluded_emails.len(),
        config.auto_switch,
        config.auto_resume
    );

    // Consume immediate first active_tick so pool_tick runs first on startup.
    active_tick.tick().await;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("Received Ctrl-C, stopping gravity-switch daemon.");
                break;
            }
            _ = pool_tick.tick() => {
                let start = Instant::now();
                let accounts = match db::load_accounts(&db_path) {
                    Ok(a) => a,
                    Err(e) => {
                        eprintln!("Failed to load accounts: {e}");
                        continue;
                    }
                };
                let mut updated = quota::poll_all_accounts(&client, &accounts).await;
                if let Err(e) = db::save_accounts_batch(&db_path, &updated) {
                    eprintln!("Failed to save pool poll results: {e}");
                }
                apply_active_email_override(
                    &mut updated,
                    switcher::read_active_email_from_app_storage().as_deref(),
                );
                let ready = updated.iter().filter(|a| a.status.is_ready()).count();
                let blocked = updated.iter().filter(|a| a.status.is_blocked()).count();
                let ts = Local::now().format("%H:%M:%S");
                eprintln!(
                    "[{ts}] Pool poll: {} accounts ({ready} READY, {blocked} BLOCKED) in {}ms",
                    updated.len(),
                    start.elapsed().as_millis()
                );

                if config.auto_switch {
                    if let Some(active) = updated.iter().find(|a| a.is_active) {
                        if let Some(reason) = should_auto_switch(active, config.switch_threshold_pct, config.watch_family) {
                            let mut effective_excluded = prune_and_build_excluded_emails(
                                &db_path,
                                &updated,
                                &mut failed_cooldowns,
                                &mut drained_cooldowns,
                                &excluded_emails,
                            );
                            switch_to_best_from_pool(
                                &client,
                                &db_path,
                                &updated,
                                active,
                                &config,
                                strategy,
                                &mut failed_cooldowns,
                                &mut drained_cooldowns,
                                &mut effective_excluded,
                                &reason,
                            )
                            .await;
                        }
                    }
                }
            }
            _ = active_tick.tick() => {
                let mut accounts = match db::load_accounts(&db_path) {
                    Ok(a) => a,
                    Err(e) => {
                        eprintln!("Failed to load accounts: {e}");
                        continue;
                    }
                };
                apply_active_email_override(
                    &mut accounts,
                    switcher::read_active_email_from_app_storage().as_deref(),
                );
                let Some(active) = accounts.iter().find(|a| a.is_active).cloned() else {
                    continue;
                };
                let start = Instant::now();
                let polled = quota::poll_account(&client, &active).await;
                if let Err(e) = db::save_account_state(&db_path, &polled) {
                    eprintln!("Failed to save active account state: {e}");
                }
                let ts = Local::now().format("%H:%M:%S");
                eprintln!(
                    "[{ts}] Active poll {}: {} ({} min {:.1}%) in {}ms",
                    polled.email,
                    polled.status,
                    config.watch_family,
                    polled.quota.as_ref().map(|q| q.min_remaining_for_family(config.watch_family)).unwrap_or(0.0),
                    start.elapsed().as_millis()
                );

                if config.auto_switch {
                    if let Some(reason) = should_auto_switch(&polled, config.switch_threshold_pct, config.watch_family) {
                        if let Some(current_app_email) = switcher::read_active_email_from_app_storage() {
                            if !current_app_email.eq_ignore_ascii_case(&polled.email) {
                                continue;
                            }
                        }
                        try_instant_auto_switch(
                            &client,
                            &db_path,
                            &accounts,
                            &polled,
                            &config,
                            strategy,
                            &excluded_emails,
                            &mut failed_cooldowns,
                            &mut drained_cooldowns,
                            &reason,
                        ).await;
                    }
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AccountTier, QuotaSnapshot, TokenData};

    fn make_acc(
        id: &str,
        email: &str,
        tier: AccountTier,
        status: AccountStatus,
        g5: f64,
        gw: f64,
        cw: f64,
    ) -> Account {
        Account {
            id: id.to_string(),
            email: email.to_string(),
            token: TokenData::default(),
            quota: Some(QuotaSnapshot {
                tier,
                status: status.clone(),
                gemini_5h_pct: Some(g5),
                gemini_weekly_pct: Some(gw),
                claude_weekly_pct: Some(cw),
                ..Default::default()
            }),
            status,
            status_reason: None,
            is_active: false,
        }
    }

    #[test]
    fn test_should_auto_switch_triggers_and_family_filter() {
        let low_gem = make_acc("1", "a@x.com", AccountTier::Pro, AccountStatus::Ready, 4.5, 90.0, 95.0);
        assert!(should_auto_switch(&low_gem, 5.0, WatchFamily::Both).is_some());
        assert!(should_auto_switch(&low_gem, 5.0, WatchFamily::Gemini).is_some());
        // Claude is 95%, so watching Claude only does not trigger.
        assert!(should_auto_switch(&low_gem, 5.0, WatchFamily::Claude).is_none());

        let val = make_acc(
            "3",
            "c@x.com",
            AccountTier::Pro,
            AccountStatus::ValidationRequired,
            100.0,
            100.0,
            100.0,
        );
        assert_eq!(
            should_auto_switch(&val, 5.0, WatchFamily::Both).as_deref(),
            Some("VALIDATION_REQUIRED")
        );

        // Ready account with cleared/missing quota buckets must NOT false-trigger auto-switch.
        let mut empty_ready = make_acc("4", "d@x.com", AccountTier::Pro, AccountStatus::Ready, 0.0, 0.0, 0.0);
        empty_ready.quota = Some(QuotaSnapshot::default());
        assert!(should_auto_switch(&empty_ready, 5.0, WatchFamily::Both).is_none());
        assert!(should_auto_switch(&empty_ready, 5.0, WatchFamily::Gemini).is_none());
        assert!(should_auto_switch(&empty_ready, 5.0, WatchFamily::Claude).is_none());
    }

    #[test]
    fn test_pick_best_candidate_prefers_pro_and_family() {
        let pool = vec![
            make_acc("1", "active@x.com", AccountTier::Pro, AccountStatus::Ready, 2.0, 80.0, 80.0),
            make_acc(
                "2",
                "blocked@x.com",
                AccountTier::Pro,
                AccountStatus::ValidationRequired,
                100.0,
                100.0,
                100.0,
            ),
            make_acc("3", "free@x.com", AccountTier::Free, AccountStatus::Ready, 100.0, 100.0, 100.0),
            make_acc("4", "pro_claude@x.com", AccountTier::Pro, AccountStatus::Ready, 40.0, 40.0, 99.0),
            make_acc("5", "pro_gemini@x.com", AccountTier::Pro, AccountStatus::Ready, 95.0, 90.0, 20.0),
        ];

        let best_gem = pick_best_candidate(&pool, Some("1"), true, 5.0, WatchFamily::Gemini).unwrap();
        assert_eq!(best_gem.email, "pro_gemini@x.com");

        let best_claude = pick_best_candidate(&pool, Some("1"), true, 5.0, WatchFamily::Claude).unwrap();
        assert_eq!(best_claude.email, "pro_claude@x.com");
    }

    #[test]
    fn test_pick_best_candidate_with_strategy_soonest_reset_and_excludes() {
        let now = Utc::now();
        let in_2h = (now + chrono::Duration::hours(2)).to_rfc3339();
        let in_24h = (now + chrono::Duration::hours(24)).to_rfc3339();

        let mut soon = make_acc("1", "soon@x.com", AccountTier::Pro, AccountStatus::Ready, 60.0, 60.0, 60.0);
        soon.quota.as_mut().unwrap().gemini_weekly_reset = Some(in_2h);

        let mut later = make_acc("2", "later@x.com", AccountTier::Pro, AccountStatus::Ready, 95.0, 95.0, 95.0);
        later.quota.as_mut().unwrap().gemini_weekly_reset = Some(in_24h);

        let no_reset = make_acc("3", "none@x.com", AccountTier::Pro, AccountStatus::Ready, 100.0, 100.0, 100.0);

        let pool = vec![later, soon, no_reset];

        let picked = pick_best_candidate_with_strategy(
            &pool,
            None,
            true,
            5.0,
            WatchFamily::Gemini,
            SwitchStrategy::SoonestReset,
            &[],
        )
        .unwrap();
        assert_eq!(picked.email, "soon@x.com");

        // Excluding soon@x.com (case-insensitive) falls back to later@x.com.
        let picked_excl = pick_best_candidate_with_strategy(
            &pool,
            None,
            true,
            5.0,
            WatchFamily::Gemini,
            SwitchStrategy::SoonestReset,
            &["SOON@x.com".to_string()],
        )
        .unwrap();
        assert_eq!(picked_excl.email, "later@x.com");
    }

    #[test]
    fn test_daemon_lock_rejects_double_acquire_and_releases_on_drop() {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "gravity_switch_lock_test_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("cloud_accounts.db");

        let guard1 = acquire_daemon_lock(&db_path).unwrap();
        let err = acquire_daemon_lock(&db_path).err().unwrap();
        assert!(err.to_string().contains("already running"));

        drop(guard1);
        let guard2 = acquire_daemon_lock(&db_path).unwrap();
        drop(guard2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_apply_active_email_override_syncs_and_handles_missing_or_empty() {
        let mut stale = make_acc("1", "old@x.com", AccountTier::Pro, AccountStatus::Ready, 0.0, 80.0, 80.0);
        stale.is_active = true;
        let fresh = make_acc("2", "new@x.com", AccountTier::Pro, AccountStatus::Ready, 90.0, 90.0, 90.0);
        let mut accounts = vec![stale, fresh];

        // Case-insensitive override switches active flag away from stale DB entry.
        apply_active_email_override(&mut accounts, Some("  NEW@X.COM "));
        assert!(!accounts[0].is_active);
        assert!(accounts[1].is_active);
        let active = accounts.iter().find(|a| a.is_active).unwrap();
        assert!(should_auto_switch(active, 5.0, WatchFamily::Both).is_none());

        // None or blank app_storage email leaves existing DB flags untouched.
        apply_active_email_override(&mut accounts, None);
        assert!(accounts[1].is_active);
        apply_active_email_override(&mut accounts, Some("   "));
        assert!(accounts[1].is_active);

        // Untracked non-empty email clears all flags so daemon won't falsely switch another account.
        apply_active_email_override(&mut accounts, Some("untracked@x.com"));
        assert!(accounts.iter().all(|a| !a.is_active));
    }

    #[test]
    fn test_prune_and_build_excluded_emails_expires_and_collects_cooldowns() {
        let accounts = vec![
            make_acc("1", "fresh_fail@x.com", AccountTier::Pro, AccountStatus::Ready, 90.0, 90.0, 90.0),
            make_acc("2", "expired_fail@x.com", AccountTier::Pro, AccountStatus::Ready, 90.0, 90.0, 90.0),
        ];
        let now = Instant::now();
        let mut failed = HashMap::new();
        failed.insert("1".to_string(), now);
        failed.insert(
            "2".to_string(),
            now.checked_sub(Duration::from_secs(FAILED_COOLDOWN_SECS + 5))
                .unwrap_or(now),
        );

        let mut drained = HashMap::new();
        drained.insert("fresh_drained@x.com".to_string(), now);
        drained.insert(
            "expired_drained@x.com".to_string(),
            now.checked_sub(Duration::from_secs(DRAINED_COOLDOWN_SECS + 5))
                .unwrap_or(now),
        );

        let excluded = build_excluded_emails_with_static_and_pin(
            &accounts,
            &mut failed,
            &mut drained,
            &[],
            None,
        );
        assert!(failed.contains_key("1"));
        assert!(drained.contains_key("fresh_drained@x.com"));
        assert!(excluded.iter().any(|e| e == "fresh_fail@x.com"));
        assert!(excluded.iter().any(|e| e == "fresh_drained@x.com"));
        if now.checked_sub(Duration::from_secs(DRAINED_COOLDOWN_SECS + 5)).is_some() {
            assert!(!failed.contains_key("2"));
            assert!(!drained.contains_key("expired_drained@x.com"));
            assert!(!excluded.iter().any(|e| e == "expired_fail@x.com"));
            assert!(!excluded.iter().any(|e| e == "expired_drained@x.com"));
        }
    }

    #[test]
    fn test_pinned_proxy_account_excluded_from_auto_switch_even_at_100_pct() {
        let active = make_acc("1", "active@x.com", AccountTier::Pro, AccountStatus::Ready, 1.0, 1.0, 1.0);
        let pinned_proxy = make_acc("2", "proxy@x.com", AccountTier::Ultra, AccountStatus::Ready, 100.0, 100.0, 100.0);
        let backup = make_acc("3", "backup@x.com", AccountTier::Pro, AccountStatus::Ready, 60.0, 60.0, 60.0);
        let accounts = vec![active.clone(), pinned_proxy, backup];

        let mut failed = HashMap::new();
        let mut drained = HashMap::new();
        let excluded = build_excluded_emails_with_static_and_pin(
            &accounts,
            &mut failed,
            &mut drained,
            &[],
            Some("PROXY@X.COM"),
        );
        assert!(excluded.iter().any(|e| e == "proxy@x.com"));

        let picked = pick_best_candidate_with_strategy(
            &accounts,
            Some(&active.id),
            true,
            5.0,
            WatchFamily::Both,
            SwitchStrategy::HighestQuota,
            &excluded,
        )
        .unwrap();
        assert_eq!(picked.email, "backup@x.com");

        // Also confirm static CLI excludes are honored alongside the pinned proxy account.
        let excluded_with_static = build_excluded_emails_with_static_and_pin(
            &accounts,
            &mut failed,
            &mut drained,
            &["BACKUP@x.com".to_string()],
            Some("proxy@x.com"),
        );
        assert!(pick_best_candidate_with_strategy(
            &accounts,
            Some(&active.id),
            true,
            5.0,
            WatchFamily::Both,
            SwitchStrategy::HighestQuota,
            &excluded_with_static,
        )
        .is_none());
    }
}
