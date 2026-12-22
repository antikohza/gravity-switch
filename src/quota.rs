use anyhow::{Context, Result};
use chrono::Utc;
use futures::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::time::Duration;

use crate::oauth::{ensure_fresh_token, is_invalid_grant_error, url_encode};
use crate::types::{
    Account, AccountStatus, AccountTier, ModelQuota, QuotaBucket, QuotaGroup, QuotaSnapshot,
};

pub const ANTIGRAVITY_USER_AGENT: &str = "antigravity/2.36.0 darwin/arm64";
pub const CLOUDCODE_PRIMARY_BASE: &str = "https://cloudcode-pa.googleapis.com";
pub const CLOUDCODE_FALLBACK_BASE: &str = "https://daily-cloudcode-pa.googleapis.com";
const MAX_ERROR_BODY_BYTES: usize = 512;

#[derive(Debug, Clone)]
pub(crate) struct EndpointConfig {
    pub primary_base: String,
    pub fallback_base: String,
}

impl Default for EndpointConfig {
    fn default() -> Self {
        Self {
            primary_base: CLOUDCODE_PRIMARY_BASE.to_string(),
            fallback_base: CLOUDCODE_FALLBACK_BASE.to_string(),
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TierInfo {
    #[serde(default)]
    id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct IneligibleTier {
    #[serde(default)]
    reason_code: Option<String>,
    #[serde(default)]
    reason_message: Option<String>,
    #[serde(default)]
    tier_id: Option<String>,
    #[serde(default)]
    validation_url: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LoadCodeAssistResponse {
    #[serde(default)]
    current_tier: Option<TierInfo>,
    #[serde(default)]
    paid_tier: Option<TierInfo>,
    #[serde(default)]
    cloudaicompanion_project: Option<Value>,
    #[serde(default)]
    ineligible_tiers: Vec<IneligibleTier>,
}

#[derive(Debug, Clone)]
struct HttpApiError {
    status: u16,
    body: String,
    retry_after_secs: Option<u64>,
}

impl std::fmt::Display for HttpApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.status, self.body)
    }
}

impl std::error::Error for HttpApiError {}

/// Fetches the account's `validationUrl` from `loadCodeAssist` (`ineligibleTiers[].validationUrl`),
/// returning `Ok(None)` when the account is eligible or no validation URL is present.
pub async fn fetch_validation_url(
    client: &reqwest::Client,
    token: &crate::types::TokenData,
) -> Result<Option<String>> {
    fetch_validation_url_with_config(client, token, &EndpointConfig::default()).await
}

pub(crate) async fn fetch_validation_url_with_config(
    client: &reqwest::Client,
    token: &crate::types::TokenData,
    cfg: &EndpointConfig,
) -> Result<Option<String>> {
    let body = json!({ "metadata": { "ideType": "ANTIGRAVITY" } });
    let val = post_with_fallback(
        client,
        cfg,
        "/v1internal:loadCodeAssist",
        &token.access_token,
        &body,
    )
    .await?;
    Ok(extract_validation_url(&val))
}

pub(crate) fn extract_validation_url(val: &Value) -> Option<String> {
    let parsed: LoadCodeAssistResponse = serde_json::from_value(val.clone()).ok()?;
    parsed
        .ineligible_tiers
        .into_iter()
        .filter_map(|t| t.validation_url)
        .map(|u| u.trim().to_string())
        .find(|u| !u.is_empty())
}

/// Wraps `target_url` in Google's AccountChooser URL pre-selecting `email`.
pub fn wrap_account_chooser_url(email: &str, target_url: &str) -> String {
    format!(
        "https://accounts.google.com/AccountChooser?Email={}&continue={}",
        url_encode(email),
        url_encode(target_url)
    )
}

const MAX_POLL_CONCURRENCY: usize = 6;

/// Concurrently poll all accounts for fresh tokens, tiers, eligibility, and quotas.
pub async fn poll_all_accounts(client: &reqwest::Client, accounts: &[Account]) -> Vec<Account> {
    poll_all_accounts_with_config(client, accounts, &EndpointConfig::default(), true).await
}

pub(crate) async fn poll_all_accounts_with_config(
    client: &reqwest::Client,
    accounts: &[Account],
    cfg: &EndpointConfig,
    refresh_oauth: bool,
) -> Vec<Account> {
    let mut indexed: Vec<(usize, Account)> = stream::iter(accounts.iter().cloned().enumerate())
        .map(|(idx, acc)| async move {
            (
                idx,
                poll_account_with_config(client, &acc, cfg, refresh_oauth).await,
            )
        })
        .buffer_unordered(MAX_POLL_CONCURRENCY)
        .collect()
        .await;
    indexed.sort_by_key(|(idx, _)| *idx);
    indexed.into_iter().map(|(_, acc)| acc).collect()
}

/// Poll a single account for OAuth refresh, `loadCodeAssist`, `fetchAvailableModels`,
/// and `retrieveUserQuotaSummary`.
pub async fn poll_account(client: &reqwest::Client, account: &Account) -> Account {
    poll_account_with_config(client, account, &EndpointConfig::default(), true).await
}

pub(crate) fn classify_oauth_refresh_error(err: &anyhow::Error) -> (AccountStatus, String) {
    let err_msg = err.to_string();
    let lower = err_msg.to_ascii_lowercase();
    let is_auth_expired = is_invalid_grant_error(err) || err_msg.contains("(401)");
    if is_auth_expired {
        (AccountStatus::Expired, format!("OAuth expired: {}", err))
    } else if lower.contains("unauthorized_client") || lower.contains("invalid_client") {
        (
            AccountStatus::Unknown,
            format!(
                "OAuth client mismatch (imported from another client): {}",
                err
            ),
        )
    } else {
        (
            AccountStatus::Unknown,
            format!("OAuth refresh error: {}", err),
        )
    }
}

pub(crate) async fn poll_account_with_config(
    client: &reqwest::Client,
    account: &Account,
    cfg: &EndpointConfig,
    refresh_oauth: bool,
) -> Account {
    let mut updated = account.clone();
    let mut snapshot = updated.quota.clone().unwrap_or_default();

    if refresh_oauth {
        match ensure_fresh_token(client, &updated.token).await {
            Ok((new_token, _refreshed)) => {
                updated.token = new_token;
            }
            Err(err) => {
                let (st, reason) = classify_oauth_refresh_error(&err);
                updated.status = st.clone();
                updated.status_reason = Some(reason.clone());
                snapshot.status = st;
                snapshot.status_reason = Some(reason);
                snapshot.checked_at_ms = Some(Utc::now().timestamp_millis());
                updated.quota = Some(snapshot);
                return updated;
            }
        }
    }

    let access_token = updated.token.access_token.clone();
    let cached_project_id = updated
        .token
        .project_id
        .clone()
        .or_else(|| snapshot.project_id.clone())
        .filter(|s| !s.trim().is_empty());

    let load_body = json!({ "metadata": { "ideType": "ANTIGRAVITY" } });
    let initial_req_body = match &cached_project_id {
        Some(pid) => json!({ "project": pid }),
        None => json!({}),
    };

    // Always fire all 3 RPCs concurrently in one tokio::join!
    let (load_res, mut models_res, mut summary_res) = tokio::join!(
        post_with_fallback(
            client,
            cfg,
            "/v1internal:loadCodeAssist",
            &access_token,
            &load_body
        ),
        post_with_fallback(
            client,
            cfg,
            "/v1internal:fetchAvailableModels",
            &access_token,
            &initial_req_body
        ),
        post_with_fallback(
            client,
            cfg,
            "/v1internal:retrieveUserQuotaSummary",
            &access_token,
            &initial_req_body
        )
    );

    // Parse loadCodeAssist once without cloning `val` twice.
    let parsed_load_opt: Option<LoadCodeAssistResponse> = load_res
        .as_ref()
        .ok()
        .and_then(|val| serde_json::from_value::<LoadCodeAssistResponse>(val.clone()).ok());

    let mut pre_parsed_models: Option<Vec<ModelQuota>> = None;
    let mut pre_parsed_groups: Option<Vec<QuotaGroup>> = None;

    // Only re-fetch models/summary if loadCodeAssist newly discovered a project_id AND the initial `{}` call failed or returned empty.
    if cached_project_id.is_none() {
        if let Some(ref parsed) = parsed_load_opt {
            if let Some(pid) = extract_project_id(parsed.cloudaicompanion_project.as_ref()) {
                let parsed_m = models_res.as_ref().ok().map(parse_available_models);
                let parsed_g = summary_res.as_ref().ok().map(parse_quota_groups);
                let need_models = parsed_m.as_ref().map_or(true, |m| m.is_empty());
                let need_summary = parsed_g.as_ref().map_or(true, |g| g.is_empty());

                if !need_models {
                    pre_parsed_models = parsed_m;
                }
                if !need_summary {
                    pre_parsed_groups = parsed_g;
                }

                if need_models || need_summary {
                    let pid_body = json!({ "project": pid });
                    match (need_models, need_summary) {
                        (true, true) => {
                            let (m2, s2) = tokio::join!(
                                post_with_fallback(
                                    client,
                                    cfg,
                                    "/v1internal:fetchAvailableModels",
                                    &access_token,
                                    &pid_body
                                ),
                                post_with_fallback(
                                    client,
                                    cfg,
                                    "/v1internal:retrieveUserQuotaSummary",
                                    &access_token,
                                    &pid_body
                                )
                            );
                            models_res = m2;
                            summary_res = s2;
                        }
                        (true, false) => {
                            models_res = post_with_fallback(
                                client,
                                cfg,
                                "/v1internal:fetchAvailableModels",
                                &access_token,
                                &pid_body,
                            )
                            .await;
                        }
                        (false, true) => {
                            summary_res = post_with_fallback(
                                client,
                                cfg,
                                "/v1internal:retrieveUserQuotaSummary",
                                &access_token,
                                &pid_body,
                            )
                            .await;
                        }
                        (false, false) => {}
                    }
                }
            }
        }
    }

    let mut blocked_status: Option<(AccountStatus, String)> = None;
    let mut any_rpc_ok = false;
    let mut first_rpc_err: Option<String> = None;

    match load_res {
        Ok(_) => {
            any_rpc_ok = true;
            let parsed = parsed_load_opt.unwrap_or_default();

            if let Some(pid) = extract_project_id(parsed.cloudaicompanion_project.as_ref()) {
                updated.token.project_id = Some(pid.clone());
                snapshot.project_id = Some(pid);
            }

            let tier_id = parsed
                .paid_tier
                .as_ref()
                .and_then(|t| t.id.as_deref())
                .or_else(|| parsed.current_tier.as_ref().and_then(|t| t.id.as_deref()));

            if let Some(tid) = tier_id {
                snapshot.subscription_tier = Some(tid.to_string());
                snapshot.tier = AccountTier::from_tier_id(tid);
            }

            for inel in &parsed.ineligible_tiers {
                let code = inel.reason_code.as_deref().unwrap_or("");
                let msg = inel.reason_message.as_deref().unwrap_or(code);
                if code.to_ascii_uppercase().contains("VALIDATION_REQUIRED") {
                    let reason = if let Some(tid) = &inel.tier_id {
                        format!("VALIDATION_REQUIRED ({}): {}", tid, msg)
                    } else {
                        format!("VALIDATION_REQUIRED: {}", msg)
                    };
                    blocked_status = Some((AccountStatus::ValidationRequired, reason));
                    break;
                }
            }
            snapshot.is_forbidden = Some(false);
        }
        Err(err) => {
            if first_rpc_err.is_none() {
                first_rpc_err = Some(err.to_string());
            }
            if let Some(http_err) = err.downcast_ref::<HttpApiError>() {
                if let Some((st, reason)) = classify_http_api_error(http_err) {
                    if st == AccountStatus::Forbidden {
                        snapshot.is_forbidden = Some(true);
                    }
                    blocked_status = Some((st, reason));
                }
            }
        }
    }

    let models_ok = models_res.is_ok();
    match models_res {
        Ok(val) => {
            any_rpc_ok = true;
            let ids = extract_live_model_ids(&val);
            if !ids.is_empty() {
                crate::proxy_translate::update_live_models(ids);
            }
            let parsed_models = pre_parsed_models
                .take()
                .unwrap_or_else(|| parse_available_models(&val));
            if !parsed_models.is_empty() {
                snapshot.models = parsed_models;
            }
        }
        Err(err) => {
            if first_rpc_err.is_none() {
                first_rpc_err = Some(err.to_string());
            }
            if blocked_status.is_none() {
                if let Some(http_err) = err.downcast_ref::<HttpApiError>() {
                    if let Some((st, reason)) = classify_http_api_error(http_err) {
                        blocked_status = Some((st, reason));
                    }
                }
            }
        }
    }

    let summary_ok = summary_res.is_ok();
    match summary_res {
        Ok(val) => {
            any_rpc_ok = true;
            let groups = pre_parsed_groups
                .take()
                .unwrap_or_else(|| parse_quota_groups(&val));
            snapshot.quota_groups = groups;
            // Reset summary fields before repopulating from fresh groups (even if empty).
            snapshot.gemini_5h_pct = None;
            snapshot.gemini_weekly_pct = None;
            snapshot.claude_5h_pct = None;
            snapshot.claude_weekly_pct = None;
            snapshot.gemini_5h_reset = None;
            snapshot.gemini_weekly_reset = None;
            snapshot.claude_5h_reset = None;
            snapshot.claude_weekly_reset = None;
            if !snapshot.quota_groups.is_empty() {
                snapshot.populate_summaries_from_groups();
            }
        }
        Err(err) => {
            if first_rpc_err.is_none() {
                first_rpc_err = Some(err.to_string());
            }
            // Clear stale summary percentages so old DB values never masquerade as fresh.
            snapshot.quota_groups.clear();
            snapshot.gemini_5h_pct = None;
            snapshot.gemini_weekly_pct = None;
            snapshot.claude_5h_pct = None;
            snapshot.claude_weekly_pct = None;
            snapshot.gemini_5h_reset = None;
            snapshot.gemini_weekly_reset = None;
            snapshot.claude_5h_reset = None;
            snapshot.claude_weekly_reset = None;
            if blocked_status.is_none() {
                if let Some(http_err) = err.downcast_ref::<HttpApiError>() {
                    if let Some((st, reason)) = classify_http_api_error(http_err) {
                        blocked_status = Some((st, reason));
                    }
                }
            }
        }
    }

    // Fallback: only infer from models when `quota_groups` is empty (avoids mixing 5h/weekly buckets).
    let inferred_from_models = if snapshot.quota_groups.is_empty() {
        populate_summaries_from_models_if_missing(&mut snapshot)
    } else {
        false
    };

    if let Some((st, reason)) = blocked_status {
        updated.status = st.clone();
        updated.status_reason = Some(reason.clone());
        snapshot.status = st;
        snapshot.status_reason = Some(reason);
    } else if !any_rpc_ok
        || (!models_ok && !summary_ok)
        || (!summary_ok
            && (snapshot.gemini_weekly_pct.is_none() || snapshot.claude_weekly_pct.is_none()))
    {
        let reason = first_rpc_err.unwrap_or_else(|| "quota summary unavailable".to_string());
        updated.status = AccountStatus::Unknown;
        updated.status_reason = Some(reason.clone());
        snapshot.status = AccountStatus::Unknown;
        snapshot.status_reason = Some(reason);
    } else {
        let note = if inferred_from_models {
            Some("quota summary inferred from available models".to_string())
        } else {
            None
        };
        updated.status = AccountStatus::Ready;
        updated.status_reason = note.clone();
        snapshot.status = AccountStatus::Ready;
        snapshot.status_reason = note;
    }

    snapshot.checked_at_ms = Some(Utc::now().timestamp_millis());
    updated.quota = Some(snapshot);
    updated
}

async fn post_with_fallback(
    client: &reqwest::Client,
    cfg: &EndpointConfig,
    path: &str,
    access_token: &str,
    body: &Value,
) -> Result<Value> {
    let primary_url = format!("{}{}", cfg.primary_base.trim_end_matches('/'), path);
    match post_json(client, &primary_url, access_token, body).await {
        Ok(val) => Ok(val),
        Err(err) => {
            if let Some(http_err) = err.downcast_ref::<HttpApiError>() {
                // Do not retry auth/validation errors on fallback; only retry 404 or 5xx.
                if http_err.status != 404 && http_err.status < 500 {
                    return Err(err);
                }
            }
            let fallback_url = format!("{}{}", cfg.fallback_base.trim_end_matches('/'), path);
            if fallback_url == primary_url {
                return Err(err);
            }
            post_json(client, &fallback_url, access_token, body).await
        }
    }
}

pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes <= 3 {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return s[..end].to_string();
    }
    let mut end = max_bytes - 3;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    access_token: &str,
    body: &Value,
) -> Result<Value> {
    let resp = client
        .post(url)
        .timeout(Duration::from_secs(15))
        .header("User-Agent", ANTIGRAVITY_USER_AGENT)
        .bearer_auth(access_token)
        .json(body)
        .send()
        .await
        .with_context(|| format!("POST {}", url))?;

    let status = resp.status().as_u16();
    let retry_after_secs = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after_secs);
    let text = resp.text().await.unwrap_or_default();

    if !(200..300).contains(&status) {
        return Err(anyhow::Error::new(HttpApiError {
            status,
            body: truncate_utf8(&text, MAX_ERROR_BODY_BYTES),
            retry_after_secs,
        }));
    }

    let val: Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid JSON from {}", url))?;
    Ok(val)
}

pub(crate) fn parse_retry_after_secs(raw: &str) -> Option<u64> {
    raw.trim()
        .parse::<u64>()
        .ok()
        .map(|s| s.clamp(1, 60))
}

fn classify_http_api_error(err: &HttpApiError) -> Option<(AccountStatus, String)> {
    let upper = err.body.to_ascii_uppercase();
    if upper.contains("VALIDATION_REQUIRED") {
        return Some((
            AccountStatus::ValidationRequired,
            "VALIDATION_REQUIRED".to_string(),
        ));
    }
    match err.status {
        401 => Some((AccountStatus::Expired, "HTTP 401 Unauthorized".to_string())),
        403 => Some((AccountStatus::Forbidden, "HTTP 403 Forbidden".to_string())),
        429 => {
            let reason = match err.retry_after_secs {
                Some(secs) => format!("HTTP 429 Rate Limited (retry after {secs}s)"),
                None => "HTTP 429 Rate Limited".to_string(),
            };
            Some((AccountStatus::RateLimited, reason))
        }
        _ => None,
    }
}

fn extract_project_id(val: Option<&Value>) -> Option<String> {
    let v = val?;
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Object(map) => map
            .get("id")
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        _ => None,
    }
}

fn normalize_window(window: &str, bucket_id: &str) -> String {
    let w = window.to_ascii_lowercase();
    let b = bucket_id.to_ascii_lowercase();
    if w.contains("5h") || w.contains("five_hour") || b.contains("5h") {
        "5h".to_string()
    } else if w.contains("week") || w.contains("7d") || b.contains("weekly") {
        "weekly".to_string()
    } else {
        window.to_string()
    }
}

pub(crate) fn parse_quota_groups(val: &Value) -> Vec<QuotaGroup> {
    let arr = val
        .get("groups")
        .or_else(|| val.get("quotaGroups"))
        .or_else(|| val.get("quota_groups"))
        .and_then(|v| v.as_array());

    let Some(items) = arr else {
        return Vec::new();
    };

    items
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let display_name = obj
                .get("displayName")
                .or_else(|| obj.get("display_name"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let description = obj
                .get("description")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let buckets = obj
                .get("buckets")
                .and_then(|v| v.as_array())
                .map(|b_arr| {
                    b_arr
                        .iter()
                        .filter_map(|b| {
                            let bo = b.as_object()?;
                            let bucket_id = bo
                                .get("bucketId")
                                .or_else(|| bo.get("bucket_id"))
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string();
                            let raw_window = bo
                                .get("window")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default();
                            let window = normalize_window(raw_window, &bucket_id);
                            let remaining_fraction = bo
                                .get("remainingFraction")
                                .or_else(|| bo.get("remaining_fraction"))
                                .and_then(|v| v.as_f64());
                            let reset_time = bo
                                .get("resetTime")
                                .or_else(|| bo.get("reset_time"))
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            let b_display = bo
                                .get("displayName")
                                .or_else(|| bo.get("display_name"))
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());

                            Some(QuotaBucket {
                                bucket_id,
                                window,
                                remaining_fraction,
                                reset_time,
                                display_name: b_display,
                                extra: Map::new(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            Some(QuotaGroup {
                display_name,
                description,
                buckets,
                extra: Map::new(),
            })
        })
        .collect()
}

pub(crate) fn extract_live_model_ids(val: &Value) -> Vec<String> {
    let Some(map) = val.get("models").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    map.iter()
        .filter(|(k, v)| {
            !k.to_ascii_lowercase().contains("disabled")
                && v.get("isExhausted").and_then(|x| x.as_bool()) != Some(true)
                && v.get("recommended").and_then(|x| x.as_bool()) != Some(false)
        })
        .map(|(k, _)| k.clone())
        .collect()
}

pub(crate) fn parse_available_models(val: &Value) -> Vec<ModelQuota> {
    let mut out = Vec::new();
    let Some(models_val) = val.get("models") else {
        return out;
    };

    if let Some(map) = models_val.as_object() {
        for (model_id, info) in map {
            let Some(obj) = info.as_object() else {
                continue;
            };
            let quota_info = obj
                .get("quotaInfo")
                .or_else(|| obj.get("quota_info"))
                .and_then(|v| v.as_object());
            let frac = quota_info
                .and_then(|q| {
                    q.get("remainingFraction")
                        .or_else(|| q.get("remaining_fraction"))
                        .and_then(|v| v.as_f64())
                })
                .or_else(|| obj.get("percentage").and_then(|v| v.as_f64()).map(|p| p / 100.0));

            let Some(remaining_frac) = frac else {
                continue;
            };

            let reset_time = quota_info
                .and_then(|q| {
                    q.get("resetTime")
                        .or_else(|| q.get("reset_time"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                });

            let name = obj
                .get("displayName")
                .or_else(|| obj.get("display_name"))
                .and_then(|v| v.as_str())
                .unwrap_or(model_id)
                .to_string();

            out.push(ModelQuota {
                name,
                percentage: (remaining_frac * 100.0).clamp(0.0, 100.0),
                reset_time,
                extra: Map::new(),
            });
        }
    } else if let Some(arr) = models_val.as_array() {
        for item in arr {
            if let Ok(m) = serde_json::from_value::<ModelQuota>(item.clone()) {
                out.push(m);
            }
        }
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn populate_summaries_from_models_if_missing(snapshot: &mut QuotaSnapshot) -> bool {
    if !snapshot.quota_groups.is_empty() {
        return false;
    }
    if snapshot.gemini_5h_pct.is_some() && snapshot.claude_weekly_pct.is_some() {
        return false;
    }

    let mut gemini_min: Option<f64> = None;
    let mut gemini_reset: Option<String> = None;
    let mut claude_min: Option<f64> = None;
    let mut claude_reset: Option<String> = None;

    for m in &snapshot.models {
        let lower = m.name.to_ascii_lowercase();
        if lower.contains("gemini") {
            if gemini_min.map_or(true, |cur| m.percentage < cur) {
                gemini_min = Some(m.percentage);
                gemini_reset = m.reset_time.clone();
            }
        } else if lower.contains("claude") || lower.contains("gpt") {
            if claude_min.map_or(true, |cur| m.percentage < cur) {
                claude_min = Some(m.percentage);
                claude_reset = m.reset_time.clone();
            }
        }
    }

    let mut changed = false;
    if snapshot.gemini_5h_pct.is_none() && gemini_min.is_some() {
        snapshot.gemini_5h_pct = gemini_min;
        if snapshot.gemini_5h_reset.is_none() {
            snapshot.gemini_5h_reset = gemini_reset;
        }
        changed = true;
    }
    if snapshot.claude_weekly_pct.is_none() && claude_min.is_some() {
        snapshot.claude_weekly_pct = claude_min;
        if snapshot.claude_weekly_reset.is_none() {
            snapshot.claude_weekly_reset = claude_reset;
        }
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TokenData;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_cloudcode_server(
        load_status: &str,
        load_body: &str,
        models_body: &str,
        summary_body: &str,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let load_status = Arc::new(load_status.to_string());
        let load_body = Arc::new(load_body.to_string());
        let models_body = Arc::new(models_body.to_string());
        let summary_body = Arc::new(summary_body.to_string());

        tokio::spawn(async move {
            for _ in 0..6 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let load_status = load_status.clone();
                let load_body = load_body.clone();
                let models_body = models_body.clone();
                let summary_body = summary_body.clone();

                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");

                    let (status, body) = if first_line.contains("loadCodeAssist") {
                        (load_status.as_str(), load_body.as_str())
                    } else if first_line.contains("fetchAvailableModels") {
                        ("200 OK", models_body.as_str())
                    } else if first_line.contains("retrieveUserQuotaSummary") {
                        ("200 OK", summary_body.as_str())
                    } else {
                        ("404 Not Found", "{}")
                    };

                    let resp = format!(
                        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status,
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        format!("http://{}", addr)
    }

    fn dummy_account() -> Account {
        Account {
            id: "acc-1".to_string(),
            email: "pro@example.com".to_string(),
            token: TokenData {
                access_token: "ya29.test".to_string(),
                refresh_token: "1//rt".to_string(),
                expiry_timestamp: Some(Utc::now().timestamp() + 3600),
                ..Default::default()
            },
            quota: None,
            status: AccountStatus::Unknown,
            status_reason: None,
            is_active: false,
        }
    }

    #[tokio::test]
    async fn polls_pro_account_and_extracts_quotas() {
        let base = spawn_mock_cloudcode_server(
            "200 OK",
            r#"{
                "currentTier": {"id": "standard-tier"},
                "paidTier": {"id": "g1-pro-tier"},
                "cloudaicompanionProject": "projects/my-proj-123",
                "ineligibleTiers": []
            }"#,
            r#"{
                "models": {
                    "gemini-3-pro": {
                        "displayName": "Gemini 3 Pro",
                        "quotaInfo": {"remainingFraction": 0.9, "resetTime": "2026-12-23T00:00:00Z"}
                    }
                }
            }"#,
            r#"{
                "quotaGroups": [
                    {
                        "displayName": "Gemini Models",
                        "buckets": [
                            {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.85, "resetTime": "2026-12-22T20:00:00Z"},
                            {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.95, "resetTime": "2026-12-28T00:00:00Z"}
                        ]
                    },
                    {
                        "displayName": "Claude and GPT models",
                        "buckets": [
                            {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.70, "resetTime": "2026-12-22T20:00:00Z"},
                            {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.60, "resetTime": "2026-12-28T00:00:00Z"}
                        ]
                    }
                ]
            }"#,
        )
        .await;

        let cfg = EndpointConfig {
            primary_base: base.clone(),
            fallback_base: base,
        };
        let client = reqwest::Client::new();
        let acc = dummy_account();

        let polled = poll_account_with_config(&client, &acc, &cfg, false).await;
        assert_eq!(polled.status, AccountStatus::Ready);
        assert_eq!(polled.tier(), AccountTier::Pro);
        assert_eq!(polled.token.project_id.as_deref(), Some("projects/my-proj-123"));
        assert_eq!(polled.gemini_5h(), Some(85.0));
        assert_eq!(polled.gemini_weekly(), Some(95.0));
        assert_eq!(polled.claude_5h(), Some(70.0));
        assert_eq!(polled.claude_weekly(), Some(60.0));
        assert_eq!(polled.quota.as_ref().unwrap().models.len(), 1);
    }

    #[tokio::test]
    async fn marks_validation_required_from_ineligible_tiers() {
        let base = spawn_mock_cloudcode_server(
            "200 OK",
            r#"{
                "currentTier": {"id": "g1-pro-tier"},
                "ineligibleTiers": [
                    {
                        "reasonCode": "VALIDATION_REQUIRED",
                        "reasonMessage": "Verify your account",
                        "tierId": "g1-pro-tier"
                    }
                ]
            }"#,
            r#"{"models":{}}"#,
            r#"{"quotaGroups":[]}"#,
        )
        .await;

        let cfg = EndpointConfig {
            primary_base: base.clone(),
            fallback_base: base,
        };
        let client = reqwest::Client::new();
        let acc = dummy_account();

        let polled = poll_account_with_config(&client, &acc, &cfg, false).await;
        assert_eq!(polled.status, AccountStatus::ValidationRequired);
        assert!(polled.status.is_blocked());
        assert!(polled
            .status_reason
            .as_deref()
            .unwrap_or("")
            .contains("VALIDATION_REQUIRED"));
    }

    #[tokio::test]
    async fn falls_back_from_primary_500_to_fallback_200() {
        let bad_base = spawn_mock_cloudcode_server("500 Internal Server Error", "err", "{}", "{}").await;
        let good_base = spawn_mock_cloudcode_server(
            "200 OK",
            r#"{"paidTier":{"id":"g1-ultra-tier"},"cloudaicompanionProject":{"id":"proj-obj"}}"#,
            r#"{"models":{}}"#,
            r#"{"quotaGroups":[]}"#,
        )
        .await;

        let cfg = EndpointConfig {
            primary_base: bad_base,
            fallback_base: good_base,
        };
        let client = reqwest::Client::new();
        let acc = dummy_account();

        let polled = poll_account_with_config(&client, &acc, &cfg, false).await;
        assert_eq!(polled.status, AccountStatus::Ready);
        assert_eq!(polled.tier(), AccountTier::Ultra);
        assert_eq!(polled.token.project_id.as_deref(), Some("proj-obj"));
    }

    #[tokio::test]
    async fn parses_top_level_groups_from_retrieve_user_quota_summary() {
        let base = spawn_mock_cloudcode_server(
            "200 OK",
            r#"{"paidTier":{"id":"g1-pro-tier"}}"#,
            r#"{"models":{}}"#,
            r#"{
                "groups": [
                    {
                        "displayName": "Gemini Models",
                        "buckets": [
                            {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.42, "resetTime": "2026-12-22T20:00:00Z"},
                            {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.685, "resetTime": "2026-12-28T00:00:00Z"}
                        ]
                    },
                    {
                        "displayName": "Claude and GPT models",
                        "buckets": [
                            {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.91, "resetTime": "2026-12-22T20:00:00Z"},
                            {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.55, "resetTime": "2026-12-28T00:00:00Z"}
                        ]
                    }
                ]
            }"#,
        )
        .await;

        let cfg = EndpointConfig {
            primary_base: base.clone(),
            fallback_base: base,
        };
        let client = reqwest::Client::new();
        let mut acc = dummy_account();
        acc.token.project_id = Some("cached-proj".to_string());

        let polled = poll_account_with_config(&client, &acc, &cfg, false).await;
        assert_eq!(polled.status, AccountStatus::Ready);
        assert!((polled.gemini_5h().unwrap() - 42.0).abs() < 1e-6);
        assert!((polled.gemini_weekly().unwrap() - 68.5).abs() < 1e-6);
        assert!((polled.claude_5h().unwrap() - 91.0).abs() < 1e-6);
        assert!((polled.claude_weekly().unwrap() - 55.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn marks_unknown_when_all_rpcs_fail_with_500_or_network_error() {
        let bad_base = spawn_mock_cloudcode_server("500 Internal Server Error", "down", "down", "down").await;
        let cfg = EndpointConfig {
            primary_base: bad_base.clone(),
            fallback_base: bad_base,
        };
        let client = reqwest::Client::new();
        let acc = dummy_account();

        let polled = poll_account_with_config(&client, &acc, &cfg, false).await;
        assert_eq!(polled.status, AccountStatus::Unknown);
        assert!(polled.status_reason.is_some());
    }

    #[tokio::test]
    async fn test_wrap_account_chooser_and_extract_validation_url() {
        let wrapped = wrap_account_chooser_url(
            "user+test@example.com",
            "https://accounts.google.com/signin/continue?foo=bar&baz=1",
        );
        assert_eq!(
            wrapped,
            "https://accounts.google.com/AccountChooser?Email=user%2Btest%40example.com&continue=https%3A%2F%2Faccounts.google.com%2Fsignin%2Fcontinue%3Ffoo%3Dbar%26baz%3D1"
        );

        let base = spawn_mock_cloudcode_server(
            "200 OK",
            r#"{
                "ineligibleTiers": [
                    {
                        "reasonCode": "VALIDATION_REQUIRED",
                        "reasonMessage": "Verify",
                        "tierId": "g1-pro-tier",
                        "validationUrl": "https://accounts.google.com/verify?token=abc&x=1"
                    }
                ]
            }"#,
            "{}",
            "{}",
        )
        .await;

        let client = reqwest::Client::new();
        let token = TokenData {
            access_token: "ya29.test".to_string(),
            ..Default::default()
        };
        let cfg = EndpointConfig {
            primary_base: base.clone(),
            fallback_base: base,
        };
        let url = fetch_validation_url_with_config(&client, &token, &cfg)
            .await
            .unwrap();
        assert_eq!(
            url.as_deref(),
            Some("https://accounts.google.com/verify?token=abc&x=1")
        );

        let eligible_val = json!({ "paidTier": { "id": "g1-pro-tier" }, "ineligibleTiers": [] });
        assert_eq!(extract_validation_url(&eligible_val), None);
    }

    #[tokio::test]
    async fn transient_oauth_failure_marks_unknown_not_expired() {
        // An account with missing access_token and unreachable/non-existent refresh endpoint or missing refresh_token:
        // missing refresh_token is not invalid_grant or HTTP 400/401, so it should mark Unknown (not Expired).
        let client = reqwest::Client::new();
        let mut acc = dummy_account();
        acc.token.access_token.clear();
        acc.token.refresh_token.clear();
        let cfg = EndpointConfig::default();

        let polled = poll_account_with_config(&client, &acc, &cfg, true).await;
        assert_eq!(polled.status, AccountStatus::Unknown);
        assert!(polled
            .status_reason
            .as_deref()
            .unwrap_or("")
            .contains("OAuth refresh error"));
    }

    #[tokio::test]
    async fn partial_rpc_failure_marks_unknown_when_models_and_summary_fail() {
        let base = spawn_mock_cloudcode_server(
            "200 OK",
            r#"{"paidTier":{"id":"g1-pro-tier"}}"#,
            "bad gateway",
            "bad gateway",
        )
        .await;
        // spawn_mock_cloudcode_server returns 200 for models/summary; use a custom 500 server for models/summary:
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (status, body) = if req.contains("loadCodeAssist") {
                        ("200 OK", r#"{"paidTier":{"id":"g1-pro-tier"}}"#)
                    } else {
                        ("500 Internal Server Error", "upstream error")
                    };
                    let resp = format!(
                        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status,
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        drop(base);

        let url = format!("http://{}", addr);
        let cfg = EndpointConfig {
            primary_base: url.clone(),
            fallback_base: url,
        };
        let client = reqwest::Client::new();
        let acc = dummy_account();
        let polled = poll_account_with_config(&client, &acc, &cfg, false).await;
        assert_eq!(polled.status, AccountStatus::Unknown);
    }

    #[test]
    fn truncates_error_body_on_utf8_boundary() {
        let s = "🚀".repeat(200); // 800 bytes
        let t = truncate_utf8(&s, 512);
        assert!(t.len() <= 512);
        assert!(t.ends_with("..."));
    }

    #[test]
    fn http_400_non_invalid_grant_marks_unknown_not_expired() {
        let err = anyhow::anyhow!("OAuth2 refresh failed (400): invalid_request Clock skew");
        let (st, reason) = classify_oauth_refresh_error(&err);
        assert_eq!(st, AccountStatus::Unknown);
        assert!(reason.contains("OAuth refresh error"));

        let err_revoked =
            anyhow::anyhow!("OAuth2 refresh failed (400): invalid_grant Token has been expired or revoked.");
        let (st2, _) = classify_oauth_refresh_error(&err_revoked);
        assert_eq!(st2, AccountStatus::Expired);
    }

    #[tokio::test]
    async fn no_redundant_refetch_when_initial_rpcs_succeed() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..5 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits_req = hits_srv.clone();
                tokio::spawn(async move {
                    hits_req.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.contains("loadCodeAssist") {
                        r#"{"paidTier":{"id":"g1-pro-tier"},"cloudaicompanionProject":"aicode-consumers"}"#
                    } else if req.contains("fetchAvailableModels") {
                        r#"{"models":{"gemini-3-pro":{"displayName":"Gemini 3 Pro","quotaInfo":{"remainingFraction":0.8}}}}"#
                    } else {
                        r#"{"groups":[{"displayName":"Gemini Models","buckets":[{"bucketId":"gemini-5h","window":"5h","remainingFraction":0.8}]}]}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let base = format!("http://{}", addr);
        let cfg = EndpointConfig {
            primary_base: base.clone(),
            fallback_base: base,
        };
        let client = reqwest::Client::new();
        let acc = dummy_account(); // project_id is None
        let polled = poll_account_with_config(&client, &acc, &cfg, false).await;

        assert_eq!(polled.status, AccountStatus::Ready);
        assert_eq!(polled.token.project_id.as_deref(), Some("aicode-consumers"));
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn clears_stale_summary_pcts_when_summary_rpc_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (status, body) = if req.contains("loadCodeAssist") {
                        ("200 OK", r#"{"paidTier":{"id":"g1-pro-tier"}}"#)
                    } else if req.contains("fetchAvailableModels") {
                        (
                            "200 OK",
                            r#"{"models":{"gemini-3-pro":{"displayName":"Gemini 3 Pro","quotaInfo":{"remainingFraction":0.5}}}}"#,
                        )
                    } else {
                        ("500 Internal Server Error", "summary down")
                    };
                    let resp = format!(
                        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status,
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let base = format!("http://{}", addr);
        let cfg = EndpointConfig {
            primary_base: base.clone(),
            fallback_base: base,
        };
        let client = reqwest::Client::new();
        let mut acc = dummy_account();
        acc.token.project_id = Some("cached-proj".to_string());
        acc.quota = Some(QuotaSnapshot {
            gemini_5h_pct: Some(99.0),
            gemini_weekly_pct: Some(99.0),
            claude_5h_pct: Some(99.0),
            claude_weekly_pct: Some(99.0),
            ..Default::default()
        });

        let polled = poll_account_with_config(&client, &acc, &cfg, false).await;
        assert_eq!(polled.status, AccountStatus::Unknown);
        assert!(polled.status_reason.is_some());
        assert_eq!(polled.gemini_5h(), Some(50.0)); // inferred from models, not stale 99.0
        assert_eq!(polled.gemini_weekly(), None); // stale 99.0 cleared
        assert_eq!(polled.claude_5h(), None);
        assert_eq!(polled.claude_weekly(), None);
    }

    #[tokio::test]
    async fn explicit_empty_groups_clears_stale_pcts() {
        let base = spawn_mock_cloudcode_server(
            "200 OK",
            r#"{"paidTier":{"id":"g1-pro-tier"}}"#,
            r#"{"models":{}}"#,
            r#"{"groups":[]}"#,
        )
        .await;
        let cfg = EndpointConfig {
            primary_base: base.clone(),
            fallback_base: base,
        };
        let client = reqwest::Client::new();
        let mut acc = dummy_account();
        acc.token.project_id = Some("cached-proj".to_string());
        acc.quota = Some(QuotaSnapshot {
            gemini_5h_pct: Some(88.0),
            gemini_weekly_pct: Some(88.0),
            claude_5h_pct: Some(88.0),
            claude_weekly_pct: Some(88.0),
            ..Default::default()
        });

        let polled = poll_account_with_config(&client, &acc, &cfg, false).await;
        assert_eq!(polled.gemini_5h(), None);
        assert_eq!(polled.gemini_weekly(), None);
        assert_eq!(polled.claude_5h(), None);
        assert_eq!(polled.claude_weekly(), None);
    }

    #[test]
    fn unauthorized_client_error_has_clear_mismatch_hint() {
        let err = anyhow::anyhow!(
            "OAuth2 refresh failed (400): unauthorized_client Unauthorized"
        );
        let (st, reason) = classify_oauth_refresh_error(&err);
        assert_eq!(st, AccountStatus::Unknown);
        assert!(reason.contains("OAuth client mismatch"));
    }

    #[test]
    fn skips_model_fallback_when_quota_groups_already_present() {
        let mut snap = QuotaSnapshot {
            quota_groups: vec![QuotaGroup {
                display_name: "Gemini Models".to_string(),
                buckets: vec![QuotaBucket {
                    bucket_id: "gemini-weekly".to_string(),
                    window: "weekly".to_string(),
                    remaining_fraction: Some(0.8),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            models: vec![ModelQuota {
                name: "Gemini 3 Pro".to_string(),
                percentage: 10.0,
                ..Default::default()
            }],
            gemini_weekly_pct: Some(80.0),
            ..Default::default()
        };
        assert!(!populate_summaries_from_models_if_missing(&mut snap));
        assert_eq!(snap.gemini_5h_pct, None);
    }

    #[tokio::test]
    async fn bounded_poll_preserves_input_account_order() {
        let base = spawn_mock_cloudcode_server(
            "200 OK",
            r#"{"paidTier":{"id":"g1-pro-tier"}}"#,
            r#"{"models":{}}"#,
            r#"{"groups":[]}"#,
        )
        .await;
        let cfg = EndpointConfig {
            primary_base: base.clone(),
            fallback_base: base,
        };
        let client = reqwest::Client::new();
        let accounts: Vec<Account> = (0..8)
            .map(|i| {
                let mut a = dummy_account();
                a.id = format!("id-{i}");
                a.email = format!("user{i}@example.com");
                a.token.project_id = Some("cached".to_string());
                a
            })
            .collect();

        let polled = poll_all_accounts_with_config(&client, &accounts, &cfg, false).await;
        let emails: Vec<&str> = polled.iter().map(|a| a.email.as_str()).collect();
        let expected: Vec<String> = (0..8).map(|i| format!("user{i}@example.com")).collect();
        assert_eq!(emails, expected.iter().map(String::as_str).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn models_rpc_failure_preserves_summary_quotas() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (status, body) = if req.contains("loadCodeAssist") {
                        ("200 OK", r#"{"paidTier":{"id":"g1-pro-tier"}}"#)
                    } else if req.contains("fetchAvailableModels") {
                        ("500 Internal Server Error", "models down")
                    } else {
                        (
                            "200 OK",
                            r#"{"groups":[{"displayName":"Gemini Models","buckets":[{"bucketId":"gemini-5h","window":"5h","remainingFraction":0.75},{"bucketId":"gemini-weekly","window":"weekly","remainingFraction":0.85}]},{"displayName":"Claude and GPT models","buckets":[{"bucketId":"3p-5h","window":"5h","remainingFraction":0.9},{"bucketId":"3p-weekly","window":"weekly","remainingFraction":0.95}]}]}"#,
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        status,
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let base = format!("http://{}", addr);
        let cfg = EndpointConfig {
            primary_base: base.clone(),
            fallback_base: base,
        };
        let client = reqwest::Client::new();
        let mut acc = dummy_account();
        acc.token.project_id = Some("cached-proj".to_string());

        let polled = poll_account_with_config(&client, &acc, &cfg, false).await;
        assert_eq!(polled.status, AccountStatus::Ready);
        assert_eq!(polled.gemini_5h(), Some(75.0));
        assert_eq!(polled.gemini_weekly(), Some(85.0));
        assert_eq!(polled.claude_5h(), Some(90.0));
        assert_eq!(polled.claude_weekly(), Some(95.0));
    }

    #[tokio::test]
    async fn parses_retry_after_header_on_429() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = "rate limited";
                    let resp = format!(
                        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 120\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let base = format!("http://{}", addr);
        let cfg = EndpointConfig {
            primary_base: base.clone(),
            fallback_base: base,
        };
        let client = reqwest::Client::new();
        let mut acc = dummy_account();
        acc.token.project_id = Some("cached-proj".to_string());

        let polled = poll_account_with_config(&client, &acc, &cfg, false).await;
        assert_eq!(polled.status, AccountStatus::RateLimited);
        assert_eq!(
            polled.status_reason.as_deref(),
            Some("HTTP 429 Rate Limited (retry after 60s)")
        );
    }

    #[test]
    fn filters_exhausted_and_non_recommended_models_from_live_cache() {
        let val = json!({
            "models": {
                "gemini-3-flash": {"displayName": "Gemini 3 Flash", "quotaInfo": {"remainingFraction": 0.9}},
                "exhausted-model": {"displayName": "Exhausted", "isExhausted": true, "quotaInfo": {"remainingFraction": 0.0}},
                "hidden-model": {"displayName": "Hidden", "recommended": false, "quotaInfo": {"remainingFraction": 0.9}},
                "some-disabled-model": {"displayName": "Disabled", "quotaInfo": {"remainingFraction": 0.9}}
            }
        });
        let ids = extract_live_model_ids(&val);
        assert!(ids.contains(&"gemini-3-flash".to_string()));
        assert!(!ids.contains(&"exhausted-model".to_string()));
        assert!(!ids.contains(&"hidden-model".to_string()));
        assert!(!ids.contains(&"some-disabled-model".to_string()));
    }
}
