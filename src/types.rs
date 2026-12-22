use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fmt;

/// Which model quota family to monitor and optimize for when switching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum WatchFamily {
    Gemini,
    Claude,
    #[default]
    Both,
}

impl WatchFamily {
    pub fn cycle(self) -> Self {
        match self {
            Self::Both => Self::Gemini,
            Self::Gemini => Self::Claude,
            Self::Claude => Self::Both,
        }
    }
}

impl fmt::Display for WatchFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gemini => write!(f, "Gemini"),
            Self::Claude => write!(f, "Claude"),
            Self::Both => write!(f, "Both"),
        }
    }
}

/// Strategy for selecting the next READY account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SwitchStrategy {
    #[default]
    HighestQuota,
    SoonestReset,
}

impl fmt::Display for SwitchStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HighestQuota => write!(f, "highest-quota"),
            Self::SoonestReset => write!(f, "soonest-reset"),
        }
    }
}

/// Normalized subscription tier for an Antigravity account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AccountTier {
    Pro,
    Ultra,
    Free,
    #[default]
    Unknown,
}

impl AccountTier {
    pub fn from_tier_id(id: &str) -> Self {
        let lower = id.to_ascii_lowercase();
        if lower.contains("ultra") {
            Self::Ultra
        } else if lower.contains("pro") {
            Self::Pro
        } else if lower.contains("free") || lower.contains("standard") || lower.contains("legacy") {
            Self::Free
        } else {
            Self::Unknown
        }
    }

    pub fn is_paid(&self) -> bool {
        matches!(self, Self::Pro | Self::Ultra)
    }
}

impl fmt::Display for AccountTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pro => write!(f, "Pro"),
            Self::Ultra => write!(f, "Ultra"),
            Self::Free => write!(f, "Free"),
            Self::Unknown => write!(f, "Unknown"),
        }
    }
}

/// Live operational status of an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AccountStatus {
    Ready,
    ValidationRequired,
    RateLimited,
    Expired,
    Forbidden,
    #[default]
    Unknown,
}

impl AccountStatus {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    pub fn is_blocked(&self) -> bool {
        matches!(
            self,
            Self::ValidationRequired | Self::RateLimited | Self::Expired | Self::Forbidden
        )
    }

    pub fn from_db_str(status: &str, reason: Option<&str>) -> Self {
        if let Some(r) = reason {
            let ru = r.to_ascii_uppercase();
            if ru.contains("VALIDATION_REQUIRED") {
                return Self::ValidationRequired;
            }
            if ru.contains("RATE_LIMIT") || ru.contains("429") || ru.contains("EXHAUSTED") {
                return Self::RateLimited;
            }
            if ru.contains("EXPIRED") || ru.contains("INVALID_GRANT") {
                return Self::Expired;
            }
            if ru.contains("FORBIDDEN") || ru.contains("403") {
                return Self::Forbidden;
            }
        }
        match status.to_ascii_uppercase().as_str() {
            "ACTIVE" | "READY" => Self::Ready,
            "VALIDATION_REQUIRED" => Self::ValidationRequired,
            "RATE_LIMITED" => Self::RateLimited,
            "EXPIRED" => Self::Expired,
            "FORBIDDEN" => Self::Forbidden,
            _ => Self::Unknown,
        }
    }

    pub fn as_db_status(&self) -> &'static str {
        match self {
            Self::Ready | Self::Unknown => "active",
            Self::ValidationRequired => "validation_required",
            Self::RateLimited => "rate_limited",
            Self::Expired => "expired",
            Self::Forbidden => "forbidden",
        }
    }
}

impl fmt::Display for AccountStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ready => write!(f, "READY"),
            Self::ValidationRequired => write!(f, "VALIDATION_REQUIRED"),
            Self::RateLimited => write!(f, "RATE_LIMITED"),
            Self::Expired => write!(f, "EXPIRED"),
            Self::Forbidden => write!(f, "FORBIDDEN"),
            Self::Unknown => write!(f, "UNKNOWN"),
        }
    }
}

/// OAuth token payload stored in `accounts.token_json`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TokenData {
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_in: Option<i64>,
    #[serde(default)]
    pub expiry_timestamp: Option<i64>,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    /// Preserves unknown fields from existing DB rows (e.g., oauth_client_key, is_gcp_tos).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl TokenData {
    /// Returns true if the access token is missing or expires within `skew_secs`.
    pub fn is_expired_within(&self, skew_secs: i64) -> bool {
        if self.access_token.is_empty() {
            return true;
        }
        match self.expiry_timestamp {
            Some(ts) => {
                let ts_secs = if ts > 1_000_000_000_000 { ts / 1000 } else { ts };
                let now = chrono::Utc::now().timestamp();
                ts_secs <= now + skew_secs
            }
            None => true,
        }
    }
}

/// Individual model quota entry inside `quota_json.models`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelQuota {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub percentage: f64,
    #[serde(default, alias = "resetTime")]
    pub reset_time: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Deserialize `quota_json.models` from either a JSON array or a JSON object/map keyed by model ID.
fn deserialize_models_map_or_vec<'de, D>(deserializer: D) -> Result<Vec<ModelQuota>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ModelsField {
        Vec(Vec<ModelQuota>),
        Map(BTreeMap<String, ModelQuota>),
        Null,
    }

    match ModelsField::deserialize(deserializer)? {
        ModelsField::Vec(v) => Ok(v),
        ModelsField::Map(m) => Ok(m
            .into_iter()
            .map(|(k, mut v)| {
                if v.name.is_empty() {
                    v.name = k;
                }
                v
            })
            .collect()),
        ModelsField::Null => Ok(Vec::new()),
    }
}

/// Quota bucket inside a `quota_groups` entry (e.g., `gemini-5h`, `gemini-weekly`, `3p-weekly`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct QuotaBucket {
    #[serde(default)]
    pub bucket_id: String,
    #[serde(default)]
    pub window: String,
    #[serde(default)]
    pub remaining_fraction: Option<f64>,
    #[serde(default)]
    pub reset_time: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Quota group inside `quota_json.quota_groups`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct QuotaGroup {
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub buckets: Vec<QuotaBucket>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Full quota snapshot stored in `accounts.quota_json` and updated by `quota.rs`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct QuotaSnapshot {
    #[serde(default, deserialize_with = "deserialize_models_map_or_vec")]
    pub models: Vec<ModelQuota>,
    #[serde(default)]
    pub subscription_tier: Option<String>,
    #[serde(default)]
    pub is_forbidden: Option<bool>,
    #[serde(default)]
    pub quota_groups: Vec<QuotaGroup>,
    /// Normalized summary fields (0.0..=100.0).
    #[serde(default)]
    pub gemini_5h_pct: Option<f64>,
    #[serde(default)]
    pub gemini_weekly_pct: Option<f64>,
    #[serde(default)]
    pub claude_5h_pct: Option<f64>,
    #[serde(default)]
    pub claude_weekly_pct: Option<f64>,
    #[serde(default)]
    pub gemini_5h_reset: Option<String>,
    #[serde(default)]
    pub gemini_weekly_reset: Option<String>,
    #[serde(default)]
    pub claude_5h_reset: Option<String>,
    #[serde(default)]
    pub claude_weekly_reset: Option<String>,
    #[serde(default)]
    pub tier: AccountTier,
    #[serde(default)]
    pub status: AccountStatus,
    #[serde(default)]
    pub status_reason: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub checked_at_ms: Option<i64>,
    /// Preserves unknown fields from existing DB rows (e.g., subscription, ai_credits).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl QuotaSnapshot {
    /// Minimum remaining percentage across available 5h/weekly buckets for the given watch family.
    pub fn min_remaining_for_family(&self, family: WatchFamily) -> f64 {
        let candidates: [Option<f64>; 4] = match family {
            WatchFamily::Gemini => [self.gemini_5h_pct, self.gemini_weekly_pct, None, None],
            WatchFamily::Claude => [self.claude_5h_pct, self.claude_weekly_pct, None, None],
            WatchFamily::Both => [
                self.gemini_5h_pct,
                self.gemini_weekly_pct,
                self.claude_5h_pct,
                self.claude_weekly_pct,
            ],
        };

        let mut min_val = f64::INFINITY;
        let mut found = false;
        for v in candidates.into_iter().flatten() {
            found = true;
            if v < min_val {
                min_val = v;
            }
        }

        if !found && family == WatchFamily::Both {
            for g in &self.quota_groups {
                for b in &g.buckets {
                    if let Some(frac) = b.remaining_fraction {
                        found = true;
                        let pct = frac * 100.0;
                        if pct < min_val {
                            min_val = pct;
                        }
                    }
                }
            }
        }

        if found {
            min_val
        } else {
            0.0
        }
    }

    /// Minimum remaining percentage across available 5h/weekly buckets.
    pub fn min_remaining_pct(&self) -> f64 {
        self.min_remaining_for_family(WatchFamily::Both)
    }

    /// Extract 5h/weekly percentages from `quota_groups` or `models` if summary fields are None.
    pub fn populate_summaries_from_groups(&mut self) {
        for group in &self.quota_groups {
            let name_lower = group.display_name.to_ascii_lowercase();
            let is_gemini = name_lower.contains("gemini");
            let is_claude = name_lower.contains("claude") || name_lower.contains("gpt");
            for bucket in &group.buckets {
                let Some(frac) = bucket.remaining_fraction else {
                    continue;
                };
                let pct = (frac * 100.0).clamp(0.0, 100.0);
                let win = bucket.window.to_ascii_lowercase();
                let bid = bucket.bucket_id.to_ascii_lowercase();
                if is_gemini || bid.starts_with("gemini") {
                    if win == "5h" || bid.contains("5h") {
                        self.gemini_5h_pct = Some(self.gemini_5h_pct.map_or(pct, |cur| cur.min(pct)));
                        if self.gemini_5h_reset.is_none() {
                            self.gemini_5h_reset = bucket.reset_time.clone();
                        }
                    } else if win == "weekly" || bid.contains("weekly") {
                        self.gemini_weekly_pct =
                            Some(self.gemini_weekly_pct.map_or(pct, |cur| cur.min(pct)));
                        if self.gemini_weekly_reset.is_none() {
                            self.gemini_weekly_reset = bucket.reset_time.clone();
                        }
                    }
                } else if is_claude || bid.starts_with("3p") || bid.contains("claude") {
                    if win == "5h" || bid.contains("5h") {
                        self.claude_5h_pct = Some(self.claude_5h_pct.map_or(pct, |cur| cur.min(pct)));
                        if self.claude_5h_reset.is_none() {
                            self.claude_5h_reset = bucket.reset_time.clone();
                        }
                    } else if win == "weekly" || bid.contains("weekly") {
                        self.claude_weekly_pct =
                            Some(self.claude_weekly_pct.map_or(pct, |cur| cur.min(pct)));
                        if self.claude_weekly_reset.is_none() {
                            self.claude_weekly_reset = bucket.reset_time.clone();
                        }
                    }
                }
            }
        }
        if self.tier == AccountTier::Unknown {
            if let Some(ref st) = self.subscription_tier {
                self.tier = AccountTier::from_tier_id(st);
            }
        }
    }
}

/// Account record loaded from `~/.gravity-switch/accounts.db`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub email: String,
    pub token: TokenData,
    pub quota: Option<QuotaSnapshot>,
    pub status: AccountStatus,
    pub status_reason: Option<String>,
    pub is_active: bool,
}

impl Account {
    pub fn is_token_corrupt(&self) -> bool {
        self.token
            .extra
            .get("__gravity_switch_corrupt_token")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn tier(&self) -> AccountTier {
        self.quota
            .as_ref()
            .map(|q| {
                if q.tier != AccountTier::Unknown {
                    q.tier.clone()
                } else if let Some(ref st) = q.subscription_tier {
                    AccountTier::from_tier_id(st)
                } else {
                    AccountTier::Unknown
                }
            })
            .unwrap_or(AccountTier::Unknown)
    }

    pub fn gemini_5h(&self) -> Option<f64> {
        self.quota.as_ref().and_then(|q| q.gemini_5h_pct)
    }

    pub fn gemini_weekly(&self) -> Option<f64> {
        self.quota.as_ref().and_then(|q| q.gemini_weekly_pct)
    }

    pub fn claude_5h(&self) -> Option<f64> {
        self.quota.as_ref().and_then(|q| q.claude_5h_pct)
    }

    pub fn claude_weekly(&self) -> Option<f64> {
        self.quota.as_ref().and_then(|q| q.claude_weekly_pct)
    }

    pub fn score_for_family(&self, family: WatchFamily) -> f64 {
        let q = match &self.quota {
            Some(q) => q,
            None => return -1.0,
        };
        let items: [Option<f64>; 4] = match family {
            WatchFamily::Gemini => [q.gemini_5h_pct, q.gemini_weekly_pct, None, None],
            WatchFamily::Claude => [q.claude_5h_pct, q.claude_weekly_pct, None, None],
            WatchFamily::Both => [
                q.gemini_5h_pct,
                q.gemini_weekly_pct,
                q.claude_5h_pct,
                q.claude_weekly_pct,
            ],
        };
        let mut sum = 0.0;
        let mut cnt = 0.0;
        for v in items.into_iter().flatten() {
            sum += v;
            cnt += 1.0;
        }
        if cnt == 0.0 {
            return -1.0;
        }
        let min_pct = q.min_remaining_for_family(family);
        let tier_bonus = match self.tier() {
            AccountTier::Ultra => 2000.0,
            AccountTier::Pro => 1000.0,
            AccountTier::Free => 0.0,
            AccountTier::Unknown => 0.0,
        };
        let avg_pct = sum / cnt;
        tier_bonus + min_pct * 2.0 + avg_pct
    }

    pub fn score_for_switch(&self) -> f64 {
        self.score_for_family(WatchFamily::Both)
    }
}

/// Result of switching the active Antigravity account on macOS.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwitchResult {
    pub switched_from: Option<String>,
    pub switched_to: String,
    pub keychain_updated: bool,
    pub files_synced: bool,
    pub app_storage_updated: bool,
    pub restarted: bool,
    pub resumed_conversation: Option<String>,
    pub elapsed_ms: u64,
    pub message: String,
}

/// Configuration for the background auto-switch daemon and TUI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfig {
    pub active_poll_secs: u64,
    pub pool_poll_secs: u64,
    pub switch_threshold_pct: f64,
    pub auto_switch: bool,
    pub auto_resume: bool,
    pub prefer_pro: bool,
    #[serde(default)]
    pub watch_family: WatchFamily,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            active_poll_secs: 5,
            pool_poll_secs: 60,
            switch_threshold_pct: 5.0,
            auto_switch: true,
            auto_resume: true,
            prefer_pro: true,
            watch_family: WatchFamily::Both,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_min_remaining_for_family_empty_returns_zero() {
        let snap = QuotaSnapshot {
            gemini_5h_pct: Some(80.0),
            gemini_weekly_pct: Some(90.0),
            claude_5h_pct: None,
            claude_weekly_pct: None,
            ..Default::default()
        };
        assert_eq!(snap.min_remaining_for_family(WatchFamily::Gemini), 80.0);
        assert_eq!(snap.min_remaining_for_family(WatchFamily::Claude), 0.0);

        let empty = QuotaSnapshot::default();
        assert_eq!(empty.min_remaining_for_family(WatchFamily::Both), 0.0);
    }

    #[test]
    fn test_ms_expiry_normalization_and_min_duplicate_buckets() {
        let future_ms = (chrono::Utc::now().timestamp() + 3600) * 1000;
        let tok = TokenData {
            access_token: "ya29.ok".to_string(),
            expiry_timestamp: Some(future_ms),
            ..Default::default()
        };
        assert!(!tok.is_expired_within(300));

        let past_ms = (chrono::Utc::now().timestamp() - 60) * 1000;
        let tok_past = TokenData {
            access_token: "ya29.old".to_string(),
            expiry_timestamp: Some(past_ms),
            ..Default::default()
        };
        assert!(tok_past.is_expired_within(300));

        let mut snap = QuotaSnapshot {
            quota_groups: vec![QuotaGroup {
                display_name: "Gemini Models".to_string(),
                buckets: vec![
                    QuotaBucket {
                        bucket_id: "gemini-5h".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: Some(1.0),
                        ..Default::default()
                    },
                    QuotaBucket {
                        bucket_id: "gemini-5h-alt".to_string(),
                        window: "5h".to_string(),
                        remaining_fraction: Some(0.0),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        snap.populate_summaries_from_groups();
        assert_eq!(snap.gemini_5h_pct, Some(0.0));
    }

    #[test]
    fn test_score_for_family_returns_neg_one_when_family_missing() {
        let acc = Account {
            id: "1".to_string(),
            email: "pro@example.com".to_string(),
            token: TokenData::default(),
            quota: Some(QuotaSnapshot {
                tier: AccountTier::Pro,
                gemini_5h_pct: Some(90.0),
                gemini_weekly_pct: Some(90.0),
                claude_5h_pct: None,
                claude_weekly_pct: None,
                ..Default::default()
            }),
            status: AccountStatus::Ready,
            status_reason: None,
            is_active: false,
        };
        assert!(acc.score_for_family(WatchFamily::Gemini) > 1000.0);
        assert_eq!(acc.score_for_family(WatchFamily::Claude), -1.0);
    }
}
