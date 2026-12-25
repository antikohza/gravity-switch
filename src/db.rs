use crate::types::{Account, AccountStatus, QuotaSnapshot, TokenData};
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

static INITIALIZED_DBS: OnceLock<Mutex<HashSet<(PathBuf, u64)>>> = OnceLock::new();

#[cfg(unix)]
fn file_inode(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.ino())
}

#[cfg(not(unix))]
fn file_inode(_path: &Path) -> Option<u64> {
    None
}

fn db_cache_key(path: &Path) -> Option<(PathBuf, u64)> {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    file_inode(path).map(|ino| (canon, ino))
}

fn has_required_tables(conn: &Connection) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN ('accounts', 'settings')",
        [],
        |r| r.get(0),
    )?;
    Ok(count == 2)
}

/// Default path to GravitySwitch's standalone SQLite account database.
pub fn default_db_path() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME environment variable not set")?;
    let home_dir = PathBuf::from(home);
    let new_path = home_dir.join(".gravity-switch").join("accounts.db");
    let legacy_path = home_dir
        .join(".antigravity-agent")
        .join("cloud_accounts.db");
    if let Err(e) = migrate_legacy_db_if_needed(&new_path, &legacy_path) {
        eprintln!(
            "Warning: legacy DB migration {} -> {} failed: {e:#}",
            legacy_path.display(),
            new_path.display()
        );
    }
    Ok(new_path)
}

/// One-time safe online copy of legacy Antigravity Manager DB into GravitySwitch's own DB.
pub fn migrate_legacy_db_if_needed(target: &Path, legacy: &Path) -> Result<bool> {
    if target.exists() || !legacy.exists() {
        return Ok(false);
    }
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create DB parent directory {}", parent.display())
            })?;
        }
    }
    let tmp = target.with_extension(format!("db.migrating.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let src = Connection::open_with_flags(
        legacy,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Failed to open legacy DB {}", legacy.display()))?;
    src.busy_timeout(Duration::from_secs(5))?;
    let tmp_str = tmp
        .to_str()
        .context("Non-UTF-8 migration target path")?
        .replace('\'', "''");
    src.execute_batch(&format!("VACUUM INTO '{tmp_str}';"))
        .with_context(|| format!("Failed to snapshot legacy DB into {}", tmp.display()))?;
    drop(src);
    if target.exists() {
        let _ = std::fs::remove_file(&tmp);
        return Ok(false);
    }
    std::fs::rename(&tmp, target).with_context(|| {
        format!(
            "Failed to finalize migrated DB {} -> {}",
            tmp.display(),
            target.display()
        )
    })?;
    Ok(true)
}

/// Open the SQLite database with a 5-second busy timeout and ensure the `accounts` table exists (cached once per path).
pub fn open_db(path: &Path) -> Result<Connection> {
    let existed = path.exists();
    if !existed {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create DB parent directory {}", parent.display())
                })?;
            }
        }
    }
    let conn = Connection::open(path)
        .with_context(|| format!("Failed to open SQLite DB at {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;

    let key = db_cache_key(path);
    let cache = INITIALIZED_DBS.get_or_init(|| Mutex::new(HashSet::new()));
    let cached = match &key {
        Some(k) => cache.lock().unwrap().contains(k),
        None => false,
    };
    let needs_init = if !existed || !cached {
        true
    } else {
        !has_required_tables(&conn)?
    };

    if needs_init {
        let _ = conn.execute_batch("PRAGMA journal_mode = WAL;");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS accounts (
                id TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                email TEXT NOT NULL,
                name TEXT,
                avatar_url TEXT,
                token_json TEXT NOT NULL,
                quota_json TEXT,
                health_json TEXT,
                device_profile_json TEXT,
                device_history_json TEXT,
                created_at INTEGER NOT NULL,
                last_used INTEGER NOT NULL,
                status TEXT DEFAULT 'active',
                status_reason TEXT,
                is_active INTEGER DEFAULT 0,
                proxy_url TEXT,
                proxy_priority INTEGER NOT NULL DEFAULT 50,
                proxy_gemini_priority INTEGER,
                proxy_claude_priority INTEGER,
                proxy_enabled INTEGER NOT NULL DEFAULT 1,
                lifecycle_generation TEXT,
                google_usage_identity_json TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_accounts_email ON accounts(email);
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )?;
        let has_lifecycle_col: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(accounts)")?;
            let mut rows = stmt.query([])?;
            let mut found = false;
            while let Some(row) = rows.next()? {
                let name: String = row.get(1)?;
                if name == "lifecycle_generation" {
                    found = true;
                    break;
                }
            }
            found
        };
        if has_lifecycle_col {
            conn.execute_batch(
                "CREATE TRIGGER IF NOT EXISTS accounts_assign_lifecycle_generation
                 AFTER INSERT ON accounts WHEN NEW.lifecycle_generation IS NULL
                 BEGIN
                     UPDATE accounts SET lifecycle_generation = lower(hex(randomblob(16)))
                         WHERE id = NEW.id;
                 END;",
            )?;
        }
        if let Some(new_key) = db_cache_key(path) {
            let mut guard = cache.lock().unwrap();
            guard.retain(|(p, _)| p != &new_key.0);
            guard.insert(new_key);
        }
    }
    Ok(conn)
}

type RawAccountRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
);

fn map_raw_account_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawAccountRow> {
    let id: String = row.get(0)?;
    let email: String = row.get(1)?;
    let token_json: String = row.get(2)?;
    let quota_json: Option<String> = row.get(3)?;
    let status_str: Option<String> = row.get(4)?;
    let status_reason: Option<String> = row.get(5)?;
    let is_active_int: i64 = row.get::<_, Option<i64>>(6)?.unwrap_or(0);
    Ok((
        id,
        email,
        token_json,
        quota_json,
        status_str,
        status_reason,
        is_active_int != 0,
    ))
}

fn build_account_from_raw(raw: RawAccountRow) -> Account {
    let (id, email, token_json, quota_json, status_str, mut status_reason, is_active) = raw;
    let (token, token_corrupt) = match serde_json::from_str::<TokenData>(&token_json) {
        Ok(t) => (t, None),
        Err(e) => {
            eprintln!("Warning: corrupt token_json for account {email}: {e}");
            let mut t = TokenData::default();
            t.extra.insert(
                "__gravity_switch_corrupt_token".to_string(),
                serde_json::Value::Bool(true),
            );
            (t, Some(format!("Corrupt token_json: {e}")))
        }
    };

    let mut quota: Option<QuotaSnapshot> = match quota_json {
        Some(ref q) if !q.trim().is_empty() => match serde_json::from_str(q) {
            Ok(parsed) => Some(parsed),
            Err(e) => {
                eprintln!("Warning: failed to parse quota_json for account {email}: {e}");
                None
            }
        },
        _ => None,
    };

    if let Some(ref mut q) = quota {
        q.populate_summaries_from_groups();
    }

    let status = if let Some(err_msg) = token_corrupt {
        if status_reason.is_none() {
            status_reason = Some(err_msg);
        }
        AccountStatus::Expired
    } else {
        let db_status = AccountStatus::from_db_str(
            status_str.as_deref().unwrap_or("active"),
            status_reason.as_deref(),
        );
        match &quota {
            Some(q) if q.status != AccountStatus::Unknown => q.status.clone(),
            Some(q) if q.is_forbidden.unwrap_or(false) => AccountStatus::Forbidden,
            _ => db_status,
        }
    };

    Account {
        id,
        email,
        token,
        quota,
        status,
        status_reason,
        is_active,
    }
}

/// Load all accounts from the `accounts` table without mutating existing schema or rows.
pub fn load_accounts(path: &Path) -> Result<Vec<Account>> {
    let conn = open_db(path)?;
    let mut stmt = conn.prepare(
        "SELECT id, email, token_json, quota_json, status, status_reason, is_active
         FROM accounts
         ORDER BY is_active DESC, email ASC",
    )?;
    let rows = stmt.query_map([], map_raw_account_row)?;
    let mut accounts = Vec::new();
    for row in rows {
        accounts.push(build_account_from_raw(row?));
    }
    Ok(accounts)
}

/// Load only the currently active account (`WHERE is_active = 1 ORDER BY last_used DESC LIMIT 1`) without parsing the entire pool.
pub fn load_active_account(path: &Path) -> Result<Option<Account>> {
    let conn = open_db(path)?;
    let mut stmt = conn.prepare(
        "SELECT id, email, token_json, quota_json, status, status_reason, is_active
         FROM accounts
         WHERE is_active = 1
         ORDER BY last_used DESC
         LIMIT 1",
    )?;
    let mut rows = stmt.query_map([], map_raw_account_row)?;
    if let Some(row) = rows.next() {
        Ok(Some(build_account_from_raw(row?)))
    } else {
        Ok(None)
    }
}

/// Count proxy-eligible accounts using SQL matching `proxy::select_candidates`
/// (valid JSON object with non-empty `refresh_token`, non-blocked `status`,
/// and `quota_json` not marked forbidden/blocked).
pub fn count_eligible_accounts(path: &Path) -> Result<usize> {
    let conn = open_db(path)?;
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM accounts
         WHERE CASE
                 WHEN json_valid(token_json) THEN
                   CASE
                     WHEN json_type(token_json) = 'object'
                       AND json_type(token_json, '$.refresh_token') = 'text'
                       THEN length(trim(json_extract(token_json, '$.refresh_token'))) > 0
                     ELSE 0
                   END
                 ELSE 0
               END = 1
           AND lower(coalesce(status, 'active'))
               NOT IN ('validation_required', 'forbidden', 'expired', 'rate_limited')
           AND CASE
                 WHEN quota_json IS NOT NULL AND json_valid(quota_json) THEN
                   CASE
                     WHEN json_type(quota_json) = 'object'
                       THEN coalesce(json_extract(quota_json, '$.is_forbidden'), 0) != 1
                            AND lower(coalesce(json_extract(quota_json, '$.status'), 'unknown'))
                                NOT IN ('validation_required', 'forbidden', 'expired', 'rate_limited')
                     ELSE 1
                   END
                 ELSE 1
               END = 1",
        [],
        |r| r.get(0),
    )?;
    Ok(count.max(0) as usize)
}

/// Persist updated token, quota, status, and status_reason for a batch of accounts in one transaction.
/// Skips executing `UPDATE` for rows whose stored values already match.
pub fn save_accounts_batch(path: &Path, accounts: &[Account]) -> Result<()> {
    if accounts.is_empty() {
        return Ok(());
    }
    let mut conn = open_db(path)?;
    let tx = conn.transaction()?;
    {
        let mut existing_map: std::collections::HashMap<
            String,
            (String, Option<String>, Option<String>, Option<String>),
        > = std::collections::HashMap::with_capacity(accounts.len());
        {
            let mut sel = tx.prepare(
                "SELECT id, token_json, quota_json, status, status_reason FROM accounts",
            )?;
            let mut rows = sel.query([])?;
            while let Some(row) = rows.next()? {
                existing_map.insert(
                    row.get(0)?,
                    (row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?),
                );
            }
        }

        let mut stmt_full = tx.prepare(
            "UPDATE accounts
             SET token_json = ?1,
                 quota_json = ?2,
                 status = ?3,
                 status_reason = ?4
             WHERE id = ?5",
        )?;
        let mut stmt_no_tok = tx.prepare(
            "UPDATE accounts
             SET quota_json = ?1,
                 status = ?2,
                 status_reason = ?3
             WHERE id = ?4",
        )?;

        for acc in accounts {
            let quota_json = match &acc.quota {
                Some(q) => Some(serde_json::to_string(q)?),
                None => None,
            };
            let status_str = acc.status.as_db_status();
            let corrupt = acc.is_token_corrupt();
            let token_json_opt = if corrupt {
                None
            } else {
                Some(serde_json::to_string(&acc.token)?)
            };

            if let Some((cur_tok, cur_quota, cur_status, cur_reason)) = existing_map.get(&acc.id) {
                let tok_same = token_json_opt.as_ref().is_none_or(|t| t == cur_tok);
                if tok_same
                    && &quota_json == cur_quota
                    && cur_status.as_deref() == Some(status_str)
                    && cur_reason == &acc.status_reason
                {
                    continue;
                }
            }

            if corrupt {
                stmt_no_tok.execute(params![quota_json, status_str, acc.status_reason, acc.id])?;
            } else if let Some(ref token_json) = token_json_opt {
                stmt_full.execute(params![
                    token_json,
                    quota_json,
                    status_str,
                    acc.status_reason,
                    acc.id
                ])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

/// Persist a single account's updated token, quota, and status.
pub fn save_account_state(path: &Path, account: &Account) -> Result<()> {
    save_accounts_batch(path, std::slice::from_ref(account))
}

/// Persist ONLY `token_json` for a single account (used to cache refreshed OAuth tokens on read-only polls).
pub fn save_account_token(path: &Path, account_id: &str, token: &TokenData) -> Result<()> {
    if token
        .extra
        .get("__gravity_switch_corrupt_token")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Ok(());
    }
    let conn = open_db(path)?;
    let token_json = serde_json::to_string(token)?;
    conn.execute(
        "UPDATE accounts SET token_json = ?1 WHERE id = ?2",
        params![token_json, account_id],
    )?;
    Ok(())
}

/// Mark `account_id` as the sole active account (`is_active = 1`) and update `last_used`.
pub fn set_active_account(path: &Path, account_id: &str) -> Result<()> {
    let mut conn = open_db(path)?;
    let tx = conn.transaction()?;
    let now = chrono::Utc::now().timestamp();
    tx.execute("UPDATE accounts SET is_active = 0 WHERE is_active != 0", [])?;
    let updated = tx.execute(
        "UPDATE accounts SET is_active = 1, last_used = ?1 WHERE id = ?2",
        params![now, account_id],
    )?;
    if updated == 0 {
        anyhow::bail!("Account id '{account_id}' not found in DB");
    }
    tx.commit()?;
    Ok(())
}

/// Mark the account matching `email` (case-insensitive) as active (`is_active = 1`).
/// Returns `Ok(true)` if an account matched and was updated, `Ok(false)` if not found.
pub fn set_active_by_email(path: &Path, email: &str) -> Result<bool> {
    let mut conn = open_db(path)?;
    let tx = conn.transaction()?;
    let target_id: Option<String> = {
        let mut stmt = tx.prepare("SELECT id FROM accounts WHERE lower(email) = lower(?1) LIMIT 1")?;
        let mut rows = stmt.query(params![email])?;
        if let Some(row) = rows.next()? {
            Some(row.get(0)?)
        } else {
            None
        }
    };
    let Some(id) = target_id else {
        return Ok(false);
    };
    let now = chrono::Utc::now().timestamp();
    tx.execute("UPDATE accounts SET is_active = 0 WHERE is_active != 0", [])?;
    tx.execute(
        "UPDATE accounts SET is_active = 1, last_used = ?1 WHERE id = ?2",
        params![now, id],
    )?;
    tx.commit()?;
    Ok(true)
}

fn generate_uuid_v4() -> String {
    let mut b = [0u8; 16];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b))
        .is_ok();
    if !ok {
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u128;
        let pid = std::process::id() as u128;
        b = (nanos ^ (pid << 64) ^ 0x517c_c1b7_2722_0a95).to_be_bytes();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3],
        b[4], b[5],
        b[6], b[7],
        b[8], b[9],
        b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Insert a new Google account or update an existing one matching `email` (case-insensitive).
/// Returns `(account, updated_existing)`.
pub fn upsert_account(
    path: &Path,
    email: &str,
    name: Option<&str>,
    avatar_url: Option<&str>,
    token: &TokenData,
) -> Result<(Account, bool)> {
    let mut conn = open_db(path)?;
    let tx = conn.transaction()?;
    let now = chrono::Utc::now().timestamp();
    let token_json = serde_json::to_string(token)?;

    let existing: Option<(String, Option<String>, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT id, quota_json, is_active FROM accounts WHERE lower(email) = lower(?1) LIMIT 1",
        )?;
        let mut rows = stmt.query(params![email])?;
        if let Some(row) = rows.next()? {
            Some((
                row.get(0)?,
                row.get(1)?,
                row.get::<_, Option<i64>>(2)?.unwrap_or(0),
            ))
        } else {
            None
        }
    };

    let (id, quota_json, is_active, updated_existing) = match existing {
        Some((id, quota_json, is_active)) => {
            tx.execute(
                "UPDATE accounts
                 SET token_json = ?1,
                     name = COALESCE(?2, name),
                     avatar_url = COALESCE(?3, avatar_url),
                     status = 'active',
                     status_reason = NULL,
                     last_used = ?4
                 WHERE id = ?5",
                params![token_json, name, avatar_url, now, id],
            )?;
            (id, quota_json, is_active != 0, true)
        }
        None => {
            let new_id = generate_uuid_v4();
            tx.execute(
                "INSERT INTO accounts (
                    id, provider, email, name, avatar_url, token_json,
                    created_at, last_used, status, status_reason, is_active,
                    proxy_priority, proxy_enabled
                 ) VALUES (?1, 'google', ?2, ?3, ?4, ?5, ?6, ?6, 'active', NULL, 0, 50, 1)",
                params![new_id, email, name, avatar_url, token_json, now],
            )?;
            (new_id, None, false, false)
        }
    };

    tx.commit()?;

    let mut quota: Option<QuotaSnapshot> = match quota_json {
        Some(ref q) if !q.trim().is_empty() => serde_json::from_str(q).ok(),
        _ => None,
    };
    if let Some(ref mut q) = quota {
        q.populate_summaries_from_groups();
    }

    Ok((
        Account {
            id,
            email: email.to_string(),
            token: token.clone(),
            quota,
            status: AccountStatus::Ready,
            status_reason: None,
            is_active,
        },
        updated_existing,
    ))
}

/// Remove an account matching `email_or_id` (`lower(email) = lower(?1) OR id = ?1`).
/// Returns `Ok(Some(deleted_email))` if a row was deleted, or `Ok(None)` if not found.
pub fn remove_account(path: &Path, email_or_id: &str) -> Result<Option<String>> {
    let mut conn = open_db(path)?;
    let tx = conn.transaction()?;
    let target: Option<(String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, email FROM accounts WHERE lower(email) = lower(?1) OR id = ?1 LIMIT 1",
        )?;
        let mut rows = stmt.query(params![email_or_id])?;
        if let Some(row) = rows.next()? {
            Some((row.get(0)?, row.get(1)?))
        } else {
            None
        }
    };
    let Some((id, email)) = target else {
        return Ok(None);
    };
    tx.execute("DELETE FROM accounts WHERE id = ?1", params![id])?;
    let pinned: Option<String> = {
        let mut stmt = tx.prepare("SELECT value FROM settings WHERE key = 'proxy_pinned_email' LIMIT 1")?;
        let mut rows = stmt.query([])?;
        if let Some(row) = rows.next()? {
            Some(row.get(0)?)
        } else {
            None
        }
    };
    if pinned
        .as_deref()
        .is_some_and(|p| p.trim().eq_ignore_ascii_case(email.trim()))
    {
        tx.execute("DELETE FROM settings WHERE key = 'proxy_pinned_email'", [])?;
        tx.execute(
            "INSERT INTO settings (key, value) VALUES ('proxy_strict_pin', 'false')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )?;
    }
    tx.commit()?;
    Ok(Some(email))
}

/// Read the dedicated proxy account pin `(pinned_email, strict_pin)` from the `settings` table.
pub fn get_proxy_pin(path: &Path) -> Result<(Option<String>, bool)> {
    let conn = open_db(path)?;
    let pinned_raw: Option<String> = match conn.query_row(
        "SELECT value FROM settings WHERE key = 'proxy_pinned_email' LIMIT 1",
        [],
        |r| r.get(0),
    ) {
        Ok(v) => Some(v),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(e.into()),
    };
    let pinned = pinned_raw
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let strict: bool = match conn.query_row(
        "SELECT value FROM settings WHERE key = 'proxy_strict_pin' LIMIT 1",
        [],
        |r| r.get::<_, String>(0),
    ) {
        Ok(v) => v.trim().eq_ignore_ascii_case("true"),
        Err(rusqlite::Error::QueryReturnedNoRows) => false,
        Err(e) => return Err(e.into()),
    };
    Ok((pinned, strict))
}

/// Persist or clear the dedicated proxy account pin `(pinned_email, strict_pin)` in the `settings` table.
pub fn set_proxy_pin(path: &Path, email: Option<&str>, strict: bool) -> Result<()> {
    let mut conn = open_db(path)?;
    let tx = conn.transaction()?;
    let normalized = email
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    match normalized {
        Some(addr) => {
            tx.execute(
                "INSERT INTO settings (key, value) VALUES ('proxy_pinned_email', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![addr],
            )?;
            let strict_str = if strict { "true" } else { "false" };
            tx.execute(
                "INSERT INTO settings (key, value) VALUES ('proxy_strict_pin', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![strict_str],
            )?;
        }
        None => {
            tx.execute("DELETE FROM settings WHERE key = 'proxy_pinned_email'", [])?;
            tx.execute(
                "INSERT INTO settings (key, value) VALUES ('proxy_strict_pin', 'false')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AccountTier;

    fn create_test_db() -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut p = std::env::temp_dir();
        p.push(format!(
            "gravity_switch_test_{}_{}_{}.db",
            std::process::id(),
            seq,
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let conn = Connection::open(&p).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                email TEXT NOT NULL,
                name TEXT,
                avatar_url TEXT,
                token_json TEXT NOT NULL,
                quota_json TEXT,
                health_json TEXT,
                device_profile_json TEXT,
                device_history_json TEXT,
                created_at INTEGER NOT NULL,
                last_used INTEGER NOT NULL,
                status TEXT DEFAULT 'active',
                status_reason TEXT,
                is_active INTEGER DEFAULT 0,
                proxy_priority INTEGER NOT NULL DEFAULT 50,
                proxy_enabled INTEGER NOT NULL DEFAULT 1
            );",
        )
        .unwrap();

        let token_json = r#"{"access_token":"ya29.test","refresh_token":"1//test","expires_in":3600,"expiry_timestamp":1800000000,"token_type":"Bearer","email":"user@example.com","oauth_client_key":"custom-key","is_gcp_tos":false}"#;
        let quota_json = r#"{"models":{"gemini-2.5-pro":{"percentage":100,"resetTime":"2026-12-03T04:04:34Z","display_name":"Gemini 2.5 Pro"}},"subscription_tier":"pro","is_forbidden":false,"quota_groups":[{"display_name":"Gemini Models","buckets":[{"bucket_id":"gemini-5h","window":"5h","remaining_fraction":0.85},{"bucket_id":"gemini-weekly","window":"weekly","remaining_fraction":0.75}]}],"ai_credits":{"credits":0}}"#;

        conn.execute(
            "INSERT INTO accounts (id, provider, email, token_json, quota_json, created_at, last_used, status, is_active)
             VALUES (?1, 'google', ?2, ?3, ?4, 1000, 1000, 'active', 1)",
            params!["acc-1", "user@example.com", token_json, quota_json],
        )
        .unwrap();
        p
    }

    #[test]
    fn test_load_save_preserves_unknown_fields() {
        let path = create_test_db();
        let accounts = load_accounts(&path).unwrap();
        assert_eq!(accounts.len(), 1);
        let acc = &accounts[0];
        assert_eq!(acc.email, "user@example.com");
        assert!(acc.is_active);
        assert_eq!(acc.tier(), AccountTier::Pro);
        assert_eq!(acc.gemini_5h(), Some(85.0));
        assert_eq!(acc.gemini_weekly(), Some(75.0));
        let q = acc.quota.as_ref().unwrap();
        assert_eq!(q.models.len(), 1);
        assert_eq!(q.models[0].name, "gemini-2.5-pro");
        assert_eq!(q.models[0].percentage, 100.0);
        assert_eq!(q.models[0].reset_time.as_deref(), Some("2026-12-03T04:04:34Z"));
        assert_eq!(
            acc.token.extra.get("oauth_client_key").and_then(|v| v.as_str()),
            Some("custom-key")
        );

        let mut updated = acc.clone();
        updated.status = AccountStatus::ValidationRequired;
        updated.status_reason = Some("VALIDATION_REQUIRED".to_string());
        save_account_state(&path, &updated).unwrap();

        let reloaded = load_accounts(&path).unwrap();
        assert_eq!(reloaded[0].status, AccountStatus::ValidationRequired);
        assert_eq!(
            reloaded[0]
                .token
                .extra
                .get("oauth_client_key")
                .and_then(|v| v.as_str()),
            Some("custom-key")
        );
        assert!(reloaded[0]
            .quota
            .as_ref()
            .unwrap()
            .extra
            .contains_key("ai_credits"));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn test_upsert_account_insert_and_update() {
        let path = create_test_db();
        let new_tok = TokenData {
            access_token: "ya29.new".to_string(),
            refresh_token: "1//new".to_string(),
            email: Some("new@example.com".to_string()),
            ..Default::default()
        };

        let (inserted, updated_existing) = upsert_account(
            &path,
            "new@example.com",
            Some("New User"),
            Some("https://example.com/a.png"),
            &new_tok,
        )
        .unwrap();
        assert!(!updated_existing);
        assert!(!inserted.is_active);
        assert_eq!(inserted.email, "new@example.com");

        let all = load_accounts(&path).unwrap();
        assert_eq!(all.len(), 2);

        // Update existing active account (case-insensitive) and verify id & is_active are preserved.
        let upd_tok = TokenData {
            access_token: "ya29.refreshed".to_string(),
            refresh_token: "1//refreshed".to_string(),
            email: Some("user@example.com".to_string()),
            ..Default::default()
        };
        let (updated, was_existing) =
            upsert_account(&path, "USER@example.com", Some("Updated"), None, &upd_tok).unwrap();
        assert!(was_existing);
        assert_eq!(updated.id, "acc-1");
        assert!(updated.is_active);
        assert_eq!(updated.token.access_token, "ya29.refreshed");
        assert!(updated.quota.is_some());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn test_remove_account_by_email_and_id() {
        let path = create_test_db();
        let removed = remove_account(&path, "USER@example.com").unwrap();
        assert_eq!(removed.as_deref(), Some("user@example.com"));
        assert!(load_accounts(&path).unwrap().is_empty());
        assert_eq!(remove_account(&path, "missing@example.com").unwrap(), None);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn test_fresh_db_schema_save_token_and_corrupt_row_resilience() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "gravity_switch_fresh_{}_{}.db",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));

        // Fresh DB should initialize schema cleanly and load 0 accounts.
        assert!(load_accounts(&path).unwrap().is_empty());

        let tok = TokenData {
            access_token: "ya29.init".to_string(),
            refresh_token: "1//init".to_string(),
            ..Default::default()
        };
        let (acc, _) = upsert_account(&path, "good@example.com", None, None, &tok).unwrap();

        let mut updated_tok = tok.clone();
        updated_tok.access_token = "ya29.refreshed".to_string();
        save_account_token(&path, &acc.id, &updated_tok).unwrap();

        // Insert a second row with corrupt token_json.
        let conn = open_db(&path).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, provider, email, token_json, created_at, last_used, status, is_active)
             VALUES ('bad-1', 'google', 'bad@example.com', '{not-json', 1000, 1000, 'active', 0)",
            [],
        )
        .unwrap();
        drop(conn);

        let loaded = load_accounts(&path).unwrap();
        assert_eq!(loaded.len(), 2);
        let good = loaded.iter().find(|a| a.email == "good@example.com").unwrap();
        assert_eq!(good.token.access_token, "ya29.refreshed");
        assert_eq!(good.status, AccountStatus::Ready);

        let bad = loaded.iter().find(|a| a.email == "bad@example.com").unwrap();
        assert_eq!(bad.status, AccountStatus::Expired);
        assert!(bad
            .status_reason
            .as_deref()
            .unwrap_or("")
            .contains("Corrupt token_json"));
        assert!(bad.is_token_corrupt());

        // Saving accounts batch must NOT overwrite original corrupt token_json in SQLite.
        save_accounts_batch(&path, &loaded).unwrap();
        let conn = open_db(&path).unwrap();
        let raw_tok: String = conn
            .query_row(
                "SELECT token_json FROM accounts WHERE id = 'bad-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw_tok, "{not-json");

        // Second identical save_accounts_batch should diff-skip all rows (0 SQLite changes).
        let before_changes = conn.total_changes();
        drop(conn);
        save_accounts_batch(&path, &loaded).unwrap();
        let conn2 = open_db(&path).unwrap();
        assert_eq!(conn2.total_changes(), before_changes);
        drop(conn2);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn test_migrate_legacy_db_if_needed_copies_once() {
        let dir = std::env::temp_dir().join(format!("gs_migrate_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("cloud_accounts.db");
        let target = dir.join("new_dir").join("accounts.db");

        let conn = open_db(&legacy).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, provider, email, token_json, created_at, last_used, status, is_active)
             VALUES ('m1', 'google', 'mig@example.com', '{\"access_token\":\"a\",\"refresh_token\":\"r\"}', 1, 1, 'active', 1)",
            [],
        )
        .unwrap();
        drop(conn);

        assert!(migrate_legacy_db_if_needed(&target, &legacy).unwrap());
        assert!(target.exists());
        assert!(!migrate_legacy_db_if_needed(&target, &legacy).unwrap());

        let loaded = load_accounts(&target).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].email, "mig@example.com");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_count_eligible_and_load_active_account() {
        let path = create_test_db();
        let conn = open_db(&path).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, provider, email, token_json, created_at, last_used, status, is_active)
             VALUES ('acc-2', 'google', 'blocked@example.com', '{\"access_token\":\"a\",\"refresh_token\":\"r\"}', 1000, 1000, 'validation_required', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts (id, provider, email, token_json, created_at, last_used, status, is_active)
             VALUES ('acc-3', 'google', 'ready2@example.com', '{\"access_token\":\"a\",\"refresh_token\":\"r\"}', 1000, 1000, 'active', 0)",
            [],
        )
        .unwrap();
        drop(conn);

        assert_eq!(count_eligible_accounts(&path).unwrap(), 2);
        let active = load_active_account(&path).unwrap().unwrap();
        assert_eq!(active.id, "acc-1");
        assert_eq!(active.email, "user@example.com");
        assert!(active.is_active);

        let _ = std::fs::remove_file(path);
    }

    fn cleanup_sqlite_files(path: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[test]
    fn test_open_db_reinitializes_after_delete_recreate_and_drop() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "gravity_switch_recreate_{}_{}.db",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        cleanup_sqlite_files(&path);

        // First open initializes and caches (path, inode).
        let tok = TokenData {
            access_token: "ya29.a".to_string(),
            refresh_token: "1//a".to_string(),
            ..Default::default()
        };
        upsert_account(&path, "first@example.com", None, None, &tok).unwrap();
        assert_eq!(load_accounts(&path).unwrap().len(), 1);

        // Externally delete and recreate an empty SQLite file at the same path.
        cleanup_sqlite_files(&path);
        let empty = Connection::open(&path).unwrap();
        drop(empty);

        // Schema must be recreated transparently rather than failing with "no such table: accounts".
        assert!(load_accounts(&path).unwrap().is_empty());
        upsert_account(&path, "second@example.com", None, None, &tok).unwrap();
        assert_eq!(load_accounts(&path).unwrap().len(), 1);

        // Same inode with table dropped in-place must also re-initialize cleanly.
        let conn = open_db(&path).unwrap();
        conn.execute_batch("DROP TABLE accounts;").unwrap();
        drop(conn);
        assert!(load_accounts(&path).unwrap().is_empty());

        cleanup_sqlite_files(&path);
    }

    #[test]
    fn test_count_eligible_accounts_excludes_ineligible_rows() {
        let path = create_test_db();
        let conn = open_db(&path).unwrap();
        let rows = [
            // Eligible: valid token, active status, explicit is_forbidden = false
            ("ok-1", "ok1@example.com", r#"{"access_token":"a","refresh_token":"1//ok"}"#, Some(r#"{"is_forbidden":false}"#), "active"),
            // Eligible: valid token, active status, corrupt quota_json falls back to db_status
            ("ok-corrupt-q", "ok2@example.com", r#"{"access_token":"a","refresh_token":"1//ok"}"#, Some("{bad-quota"), "active"),
            // Excluded: corrupt token_json
            ("bad-tok-json", "bt1@example.com", "{not-json", None, "active"),
            // Excluded: non-object token_json
            ("bad-tok-arr", "bt2@example.com", "[\"refresh_token\"]", None, "active"),
            // Excluded: missing refresh_token
            ("bad-tok-missing", "bt3@example.com", r#"{"access_token":"a"}"#, None, "active"),
            // Excluded: whitespace-only refresh_token
            ("bad-tok-empty", "bt4@example.com", r#"{"access_token":"a","refresh_token":"   "}"#, None, "active"),
            // Excluded: blocked statuses
            ("bad-val", "s1@example.com", r#"{"access_token":"a","refresh_token":"1//r"}"#, None, "validation_required"),
            ("bad-forb", "s2@example.com", r#"{"access_token":"a","refresh_token":"1//r"}"#, None, "forbidden"),
            ("bad-exp", "s3@example.com", r#"{"access_token":"a","refresh_token":"1//r"}"#, None, "expired"),
            ("bad-rl", "s4@example.com", r#"{"access_token":"a","refresh_token":"1//r"}"#, None, "rate_limited"),
            // Excluded: quota_json.is_forbidden == true
            ("bad-q-forb", "q1@example.com", r#"{"access_token":"a","refresh_token":"1//r"}"#, Some(r#"{"is_forbidden":true}"#), "active"),
            // Excluded: quota_json.status == FORBIDDEN
            ("bad-q-stat", "q2@example.com", r#"{"access_token":"a","refresh_token":"1//r"}"#, Some(r#"{"status":"FORBIDDEN"}"#), "active"),
        ];
        for (id, email, tok, quota, status) in rows {
            conn.execute(
                "INSERT INTO accounts (id, provider, email, token_json, quota_json, created_at, last_used, status, is_active)
                 VALUES (?1, 'google', ?2, ?3, ?4, 1000, 1000, ?5, 0)",
                params![id, email, tok, quota, status],
            )
            .unwrap();
        }
        drop(conn);

        // acc-1 from create_test_db() + ok-1 + ok-corrupt-q = 3 eligible
        assert_eq!(count_eligible_accounts(&path).unwrap(), 3);
        cleanup_sqlite_files(&path);
    }

    #[test]
    fn test_load_active_account_orders_by_last_used_desc() {
        let path = create_test_db();
        let conn = open_db(&path).unwrap();
        // acc-1 already has is_active = 1, last_used = 1000.
        conn.execute(
            "INSERT INTO accounts (id, provider, email, token_json, created_at, last_used, status, is_active)
             VALUES ('acc-newer', 'google', 'newer@example.com', '{\"access_token\":\"a\",\"refresh_token\":\"1//n\"}', 1000, 5000, 'active', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts (id, provider, email, token_json, created_at, last_used, status, is_active)
             VALUES ('acc-older', 'google', 'older@example.com', '{\"access_token\":\"a\",\"refresh_token\":\"1//o\"}', 1000, 2000, 'active', 1)",
            [],
        )
        .unwrap();
        drop(conn);

        let active = load_active_account(&path).unwrap().unwrap();
        assert_eq!(active.id, "acc-newer");
        assert_eq!(active.email, "newer@example.com");
        cleanup_sqlite_files(&path);
    }

    #[test]
    fn test_proxy_pin_crud_and_clear_on_remove() {
        let path = create_test_db();

        // Pre-existing DB without settings table should initialize cleanly.
        assert_eq!(get_proxy_pin(&path).unwrap(), (None, false));

        // Trim + lowercase normalization and strict flag persistence.
        set_proxy_pin(&path, Some("  User@Example.COM  "), true).unwrap();
        assert_eq!(
            get_proxy_pin(&path).unwrap(),
            (Some("user@example.com".to_string()), true)
        );

        // Removing a different account must preserve the pin.
        let tok = TokenData {
            access_token: "ya29.other".to_string(),
            refresh_token: "1//other".to_string(),
            ..Default::default()
        };
        upsert_account(&path, "other@example.com", None, None, &tok).unwrap();
        assert_eq!(
            remove_account(&path, "other@example.com").unwrap().as_deref(),
            Some("other@example.com")
        );
        assert_eq!(
            get_proxy_pin(&path).unwrap(),
            (Some("user@example.com".to_string()), true)
        );

        // Removing the pinned account (case-insensitive) clears pin and resets strict.
        assert_eq!(
            remove_account(&path, "USER@example.com").unwrap().as_deref(),
            Some("user@example.com")
        );
        assert_eq!(get_proxy_pin(&path).unwrap(), (None, false));

        // Blank/None clears pin and forces strict = false.
        set_proxy_pin(&path, Some("pin@example.com"), true).unwrap();
        set_proxy_pin(&path, Some("   "), true).unwrap();
        assert_eq!(get_proxy_pin(&path).unwrap(), (None, false));

        cleanup_sqlite_files(&path);
    }
}
