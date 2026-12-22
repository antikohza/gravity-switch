use crate::oauth;
use crate::resume;
use crate::types::{Account, SwitchResult, TokenData};
use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const KEYCHAIN_SERVICE: &str = "gemini";
const KEYCHAIN_ACCOUNT: &str = "antigravity";
const DEFAULT_OAUTH_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile openid";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Format token expiry as RFC3339 string for `antigravity-oauth-token` / Keychain.
fn format_expiry_rfc3339(token: &TokenData) -> String {
    let ts = token
        .expiry_timestamp
        .unwrap_or_else(|| Utc::now().timestamp() + token.expires_in.unwrap_or(3600));
    DateTime::<Utc>::from_timestamp(ts, 0)
        .unwrap_or_else(Utc::now)
        .to_rfc3339()
}

/// Format token expiry in milliseconds since epoch for `~/.gemini/oauth_creds.json`.
fn expiry_millis(token: &TokenData) -> i64 {
    let ts = token
        .expiry_timestamp
        .unwrap_or_else(|| Utc::now().timestamp() + token.expires_in.unwrap_or(3600));
    ts.saturating_mul(1000)
}

/// Build the JSON payload used by both macOS Keychain (`go-keyring-base64:`)
/// and `~/.gemini/antigravity-cli/antigravity-oauth-token`.
pub fn build_antigravity_cli_payload(token: &TokenData) -> Value {
    let token_type = token
        .token_type
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Bearer");

    let mut obj = Map::new();
    obj.insert(
        "token".to_string(),
        json!({
            "access_token": token.access_token,
            "token_type": token_type,
            "refresh_token": token.refresh_token,
            "expiry": format_expiry_rfc3339(token),
        }),
    );
    obj.insert("auth_method".to_string(), Value::String("consumer".to_string()));
    if let Some(ref id_token) = token.id_token {
        if !id_token.is_empty() {
            obj.insert("id_token".to_string(), Value::String(id_token.clone()));
        }
    }
    Value::Object(obj)
}

/// Encode the Keychain secret in `go-keyring-base64:<base64>` format.
pub fn encode_keychain_secret(payload: &Value) -> Result<String> {
    let raw = serde_json::to_string(payload).context("failed to serialize keychain payload")?;
    Ok(format!("go-keyring-base64:{}", STANDARD.encode(raw.as_bytes())))
}

/// Build the JSON payload for `~/.gemini/oauth_creds.json`, preserving `scope` if already present.
pub fn build_oauth_creds_payload(token: &TokenData, existing_scope: Option<&str>) -> Value {
    let token_type = token
        .token_type
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("Bearer");
    let scope = existing_scope
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_OAUTH_SCOPE);

    let mut obj = Map::new();
    obj.insert(
        "access_token".to_string(),
        Value::String(token.access_token.clone()),
    );
    obj.insert(
        "refresh_token".to_string(),
        Value::String(token.refresh_token.clone()),
    );
    obj.insert("token_type".to_string(), Value::String(token_type.to_string()));
    obj.insert("expiry_date".to_string(), Value::Number(expiry_millis(token).into()));
    if let Some(ref id_token) = token.id_token {
        if !id_token.is_empty() {
            obj.insert("id_token".to_string(), Value::String(id_token.clone()));
        }
    }
    obj.insert("scope".to_string(), Value::String(scope.to_string()));
    Value::Object(obj)
}

/// Generate a collision-free temporary file path next to `path`.
pub fn unique_temp_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(
        ".{}.tmp.{}.{}.{}",
        file_name,
        std::process::id(),
        nanos,
        seq
    ))
}

/// Atomically write `contents` to `path` with optional Unix file mode (e.g. `0o600`).
/// Resolves symlinks so symlinked targets are updated in-place rather than clobbered,
/// and cleans up the temporary file if `rename` fails.
pub fn write_atomic(path: &Path, contents: &[u8], mode: Option<u32>) -> Result<()> {
    let resolved_target = if fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };

    if let Some(parent) = resolved_target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    let tmp_path = unique_temp_path(&resolved_target);

    let write_res: Result<()> = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| format!("failed to open temp file {}", tmp_path.display()))?;
        if let Some(m) = mode {
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(m))
                .with_context(|| format!("failed to chmod {}", tmp_path.display()))?;
        }
        file.write_all(contents)
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to sync {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, &resolved_target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to rename {} -> {}",
                tmp_path.display(),
                resolved_target.display()
            )
        });
    }

    Ok(())
}

/// Update `~/Library/Application Support/Antigravity/app_storage.json` atomically,
/// setting `agy.onboarding.lastLoginUsername` and `agy.onboarding.lastLoginIsGcpTos = "false"`
/// while preserving all other keys.
pub fn update_app_storage_at(path: &Path, email: &str) -> Result<()> {
    let mut map: Map<String, Value> = if path.exists() {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if raw.trim().is_empty() {
            Map::new()
        } else {
            serde_json::from_str(&raw)
                .with_context(|| format!("failed to parse JSON in {}", path.display()))?
        }
    } else {
        Map::new()
    };

    map.insert(
        "agy.onboarding.lastLoginUsername".to_string(),
        Value::String(email.to_string()),
    );
    map.insert(
        "agy.onboarding.lastLoginIsGcpTos".to_string(),
        Value::String("false".to_string()),
    );

    let serialized = serde_json::to_string(&Value::Object(map))
        .context("failed to serialize app_storage.json")?;
    write_atomic(path, serialized.as_bytes(), None)
}

/// Read `agy.onboarding.lastLoginUsername` from a specific `app_storage.json` path.
pub fn read_active_email_from_app_storage_at(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.get("agy.onboarding.lastLoginUsername")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Read `agy.onboarding.lastLoginUsername` from
/// `~/Library/Application Support/Antigravity/app_storage.json`.
pub fn read_active_email_from_app_storage() -> Option<String> {
    let home = std::env::var_os("HOME")?;
    let path = PathBuf::from(home).join("Library/Application Support/Antigravity/app_storage.json");
    read_active_email_from_app_storage_at(&path)
}

/// Read a generic password from macOS Keychain using `/usr/bin/security`.
/// Using the Apple-signed `security` tool with `-A` items avoids ad-hoc CDHash
/// ACL invalidation and password prompts across rebuilds.
pub fn read_keychain_secret_for(service: &str, account: &str) -> Result<Option<String>> {
    let output = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .output()
        .context("failed to execute /usr/bin/security find-generic-password")?;

    if output.status.success() {
        let val = String::from_utf8_lossy(&output.stdout)
            .trim_end_matches(&['\r', '\n'][..])
            .to_string();
        return Ok(Some(val));
    }

    if output.status.code() == Some(44) {
        return Ok(None);
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    anyhow::bail!(
        "/usr/bin/security find-generic-password failed (exit {:?}): {}",
        output.status.code(),
        stderr
    );
}

/// Write/replace a generic password in macOS Keychain using `/usr/bin/security`
/// with `-A` (allow all apps, matching Antigravity Manager and `go-keyring`).
/// Uses direct argv (no `-i` 4096-byte line limit) and verifies readback.
pub fn write_keychain_secret_for(service: &str, account: &str, encoded_secret: &str) -> Result<()> {
    let backup = read_keychain_secret_for(service, account).ok().flatten();

    let _ = Command::new("/usr/bin/security")
        .args(["delete-generic-password", "-s", service, "-a", account])
        .output();

    let add_out = Command::new("/usr/bin/security")
        .args([
            "add-generic-password",
            "-s",
            service,
            "-a",
            account,
            "-w",
            encoded_secret,
            "-A",
        ])
        .output()
        .context("failed to execute /usr/bin/security add-generic-password")?;

    if !add_out.status.success() {
        if let Some(ref prev) = backup {
            let _ = Command::new("/usr/bin/security")
                .args([
                    "add-generic-password",
                    "-s",
                    service,
                    "-a",
                    account,
                    "-w",
                    prev,
                    "-A",
                ])
                .output();
        }
        let stderr = String::from_utf8_lossy(&add_out.stderr).trim().to_string();
        anyhow::bail!(
            "/usr/bin/security add-generic-password failed (exit {:?}): {}",
            add_out.status.code(),
            stderr
        );
    }

    match read_keychain_secret_for(service, account)? {
        Some(actual) if actual == encoded_secret => Ok(()),
        Some(_) => {
            if let Some(ref prev) = backup {
                let _ = delete_keychain_secret_for(service, account);
                let _ = Command::new("/usr/bin/security")
                    .args([
                        "add-generic-password",
                        "-s",
                        service,
                        "-a",
                        account,
                        "-w",
                        prev,
                        "-A",
                    ])
                    .output();
            }
            anyhow::bail!("Keychain readback mismatch after write");
        }
        None => {
            if let Some(ref prev) = backup {
                let _ = Command::new("/usr/bin/security")
                    .args([
                        "add-generic-password",
                        "-s",
                        service,
                        "-a",
                        account,
                        "-w",
                        prev,
                        "-A",
                    ])
                    .output();
            }
            anyhow::bail!("Keychain readback returned empty after write");
        }
    }
}

/// Delete a generic password from macOS Keychain using `/usr/bin/security`.
pub fn delete_keychain_secret_for(service: &str, account: &str) -> Result<()> {
    let out = Command::new("/usr/bin/security")
        .args(["delete-generic-password", "-s", service, "-a", account])
        .output()
        .context("failed to execute /usr/bin/security delete-generic-password")?;

    if out.status.success() || out.status.code() == Some(44) {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    anyhow::bail!(
        "/usr/bin/security delete-generic-password failed (exit {:?}): {}",
        out.status.code(),
        stderr
    );
}

/// Write the credential to macOS Keychain (`gemini` / `antigravity`).
fn write_macos_keychain(encoded_secret: &str) -> Result<()> {
    write_keychain_secret_for(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT, encoded_secret)
}

/// Sync `~/.gemini/antigravity-cli/antigravity-oauth-token` and `~/.gemini/oauth_creds.json`
/// with `0600` permissions.
pub fn sync_credential_files_in_home(
    home: &Path,
    token: &TokenData,
    cli_payload: &Value,
) -> Result<()> {
    let cli_path = home.join(".gemini/antigravity-cli/antigravity-oauth-token");
    let cli_json = serde_json::to_string_pretty(cli_payload)?;
    write_atomic(&cli_path, cli_json.as_bytes(), Some(0o600))?;

    let creds_path = home.join(".gemini/oauth_creds.json");
    let existing_scope = fs::read_to_string(&creds_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.get("scope").and_then(|s| s.as_str()).map(str::to_string));

    let creds_payload = build_oauth_creds_payload(token, existing_scope.as_deref());
    let creds_json = serde_json::to_string_pretty(&creds_payload)?;
    write_atomic(&creds_path, creds_json.as_bytes(), Some(0o600))?;

    Ok(())
}

#[derive(Debug, Clone)]
struct RunningAntigravityApp {
    bundle_path: PathBuf,
    app_name: String,
    pids: Vec<u32>,
}

const KNOWN_APP_BUNDLES: [&str; 2] = [
    "/Applications/Antigravity.app",
    "/Applications/Antigravity IDE.app",
];

fn extract_app_bundle_from_command(cmd: &str) -> Option<PathBuf> {
    for bundle in KNOWN_APP_BUNDLES {
        if cmd.contains(bundle) {
            return Some(PathBuf::from(bundle));
        }
    }
    None
}

fn find_running_apps_and_servers() -> (Vec<RunningAntigravityApp>, Vec<u32>) {
    let Ok(out) = Command::new("ps")
        .args(["-ax", "-o", "pid=,command="])
        .output()
    else {
        return (Vec::new(), Vec::new());
    };
    if !out.status.success() {
        return (Vec::new(), Vec::new());
    }

    let mut by_bundle: std::collections::BTreeMap<PathBuf, Vec<u32>> =
        std::collections::BTreeMap::new();
    let mut ls_pids = Vec::new();

    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let trimmed = line.trim();
        let Some((pid_str, cmd)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_str.trim().parse::<u32>() else {
            continue;
        };
        let cmd = cmd.trim();
        if cmd.contains(".app/Contents/MacOS/") {
            if let Some(bundle) = extract_app_bundle_from_command(cmd) {
                by_bundle.entry(bundle).or_default().push(pid);
            }
        }
        if !cmd.contains("Antigravity Manager.app")
            && !cmd.contains("Antigravity Vertex.app")
            && (cmd.contains("Antigravity.app/Contents/Resources/bin/language_server")
                || cmd.contains("Antigravity IDE.app/Contents/Resources/bin/language_server"))
        {
            ls_pids.push(pid);
        }
    }

    let apps = by_bundle
        .into_iter()
        .map(|(bundle_path, pids)| {
            let app_name = bundle_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Antigravity")
                .to_string();
            RunningAntigravityApp {
                bundle_path,
                app_name,
                pids,
            }
        })
        .collect();

    (apps, ls_pids)
}

#[allow(dead_code)]
fn find_running_antigravity_apps() -> Vec<RunningAntigravityApp> {
    find_running_apps_and_servers().0
}

/// Return PIDs of running `language_server` processes belonging to any Antigravity bundle.
fn find_language_server_pids() -> Vec<u32> {
    find_running_apps_and_servers().1
}

extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn is_pid_running_fast(pid: u32) -> bool {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    if pid_i32 <= 0 {
        return false;
    }
    // SAFETY: signal 0 performs only existence/permission check.
    let rc = unsafe { kill(pid_i32, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1) // EPERM
}

fn any_pid_alive(pids: &[u32]) -> bool {
    pids.iter().copied().any(is_pid_running_fast)
}

fn wait_for_pids_exit(pids: &[u32], timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !any_pid_alive(pids) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !any_pid_alive(pids)
}

fn run_osascript_quit_with_timeout(app_name: &str, timeout: Duration) -> bool {
    let script = format!(r#"quit app "{}""#, app_name);
    let Ok(mut child) = Command::new("osascript").args(["-e", &script]).spawn() else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn stop_running_antigravity_apps_and_servers() -> (Vec<PathBuf>, Vec<u32>) {
    let (apps, old_ls_pids) = find_running_apps_and_servers();
    let mut bundles_to_relaunch: BTreeSet<PathBuf> = BTreeSet::new();

    for app in &apps {
        bundles_to_relaunch.insert(app.bundle_path.clone());
        let _ = run_osascript_quit_with_timeout(&app.app_name, Duration::from_millis(2500));
    }

    if !apps.is_empty() {
        let all_app_pids: Vec<u32> = apps.iter().flat_map(|a| a.pids.iter().copied()).collect();
        if !wait_for_pids_exit(&all_app_pids, Duration::from_secs(3)) {
            for pid in &all_app_pids {
                let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).output();
            }
            if !wait_for_pids_exit(&all_app_pids, Duration::from_millis(1500)) {
                for pid in &all_app_pids {
                    let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).output();
                }
                let _ = wait_for_pids_exit(&all_app_pids, Duration::from_millis(500));
            }
        }
    }

    // Ensure any leftover language_server processes are stopped before credential write
    // (always check after app PIDs exit in case a helper spawned late).
    let remaining_ls = find_language_server_pids();
    if !remaining_ls.is_empty() {
        for pid in &remaining_ls {
            let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).output();
        }
        if !wait_for_pids_exit(&remaining_ls, Duration::from_millis(1500)) {
            for pid in &remaining_ls {
                let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).output();
            }
            let _ = wait_for_pids_exit(&remaining_ls, Duration::from_millis(500));
        }
    }

    (bundles_to_relaunch.into_iter().collect(), old_ls_pids)
}

fn relaunch_antigravity_bundles(bundles: &[PathBuf]) -> Result<bool> {
    if bundles.is_empty() {
        return Ok(false);
    }
    let mut any_ok = false;
    for bundle in bundles {
        let status = Command::new("open")
            .arg("-a")
            .arg(bundle)
            .status()
            .with_context(|| format!("failed to relaunch {}", bundle.display()))?;
        if status.success() {
            any_ok = true;
        }
    }
    Ok(any_ok)
}

/// Outcome of blocking credential injection and runtime restart.
#[derive(Debug, Clone)]
pub struct InjectOutcome {
    pub keychain_updated: bool,
    pub files_synced: bool,
    pub app_storage_updated: bool,
    pub restarted: bool,
    pub old_pids: Vec<u32>,
    pub switch_started: SystemTime,
}

/// Blocking step:
/// 1. Stop running Antigravity `.app` bundle(s) and `language_server` processes FIRST so
///    Electron cannot flush stale `app_storage.json` on shutdown.
/// 2. Write macOS Keychain via `security -i` stdin (`-U` update + backup/rollback).
/// 3. Sync `~/.gemini/antigravity-cli/antigravity-oauth-token` and `~/.gemini/oauth_creds.json` (0600).
/// 4. Atomically update `app_storage.json` and verify the target email persisted.
/// 5. Relaunch the stopped Antigravity `.app` bundle(s).
pub fn inject_and_restart_blocking(account: &Account) -> Result<InjectOutcome> {
    let switch_started = SystemTime::now();
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME environment variable not set")?);

    // 1. Stop running Antigravity app / language_server BEFORE mutating app_storage.json.
    let (bundles_to_relaunch, old_pids) = stop_running_antigravity_apps_and_servers();

    // 2. Inject credentials into Keychain & CLI files.
    let cli_payload = build_antigravity_cli_payload(&account.token);
    let encoded_secret = encode_keychain_secret(&cli_payload)?;
    write_macos_keychain(&encoded_secret)?;
    sync_credential_files_in_home(&home, &account.token, &cli_payload)?;

    // 3. Atomically update app_storage.json and verify target email wrote cleanly.
    let app_storage_path = home.join("Library/Application Support/Antigravity/app_storage.json");
    update_app_storage_at(&app_storage_path, &account.email)?;
    let verified_email = read_active_email_from_app_storage_at(&app_storage_path);
    if verified_email.as_deref() != Some(account.email.as_str()) {
        anyhow::bail!(
            "app_storage.json verification mismatch: expected {}, got {:?}",
            account.email,
            verified_email
        );
    }

    // 4. Relaunch detected Antigravity app bundle(s).
    let relaunched = relaunch_antigravity_bundles(&bundles_to_relaunch)?;
    let restarted = relaunched || !old_pids.is_empty();

    Ok(InjectOutcome {
        keychain_updated: true,
        files_synced: true,
        app_storage_updated: true,
        restarted,
        old_pids,
        switch_started,
    })
}

/// Refresh the account's OAuth token if needed, stop Antigravity, inject credentials into
/// macOS Keychain & files, update `app_storage.json`, relaunch Antigravity, and optionally
/// auto-resume the latest Cascade conversation.
/// Returns `(SwitchResult, updated_account)` so callers can persist any refreshed token.
pub async fn switch_to_account_with_refresh(
    client: &reqwest::Client,
    account: &Account,
    from_email: Option<&str>,
    auto_resume: bool,
) -> Result<(SwitchResult, Account)> {
    let started = Instant::now();

    let (fresh_token, _refreshed) = oauth::ensure_fresh_token(client, &account.token).await?;
    let mut updated_account = account.clone();
    updated_account.token = fresh_token;

    let account_for_blocking = updated_account.clone();
    let outcome =
        tokio::task::spawn_blocking(move || inject_and_restart_blocking(&account_for_blocking))
            .await
            .context("inject_and_restart_blocking task panicked")??;

    let mut resumed_conversation = None;
    let mut resume_note = String::new();
    if auto_resume && outcome.restarted {
        match resume::resume_latest_conversation_for_email(
            Some(&updated_account.email),
            None,
            &outcome.old_pids,
            Some(outcome.switch_started),
        )
        .await
        {
            Ok(Some(cid)) => {
                resume_note = format!("; resumed {}", cid);
                resumed_conversation = Some(cid);
            }
            Ok(None) => {}
            Err(e) => {
                resume_note = format!("; resume skipped ({})", e);
            }
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let message = format!(
        "Switched to {} in {}ms{}",
        updated_account.email, elapsed_ms, resume_note
    );

    let result = SwitchResult {
        switched_from: from_email.map(str::to_string),
        switched_to: updated_account.email.clone(),
        keychain_updated: outcome.keychain_updated,
        files_synced: outcome.files_synced,
        app_storage_updated: outcome.app_storage_updated,
        restarted: outcome.restarted,
        resumed_conversation,
        elapsed_ms,
        message,
    };

    Ok((result, updated_account))
}

/// Thin synchronous wrapper that injects `account.token` without OAuth refresh.
/// Prefer `switch_to_account_with_refresh` in async callers.
pub fn switch_to_account(
    account: &Account,
    from_email: Option<&str>,
    auto_resume: bool,
) -> Result<SwitchResult> {
    let started = Instant::now();
    let outcome = inject_and_restart_blocking(account)?;

    let mut resumed_conversation = None;
    let mut resume_note = String::new();
    if auto_resume && outcome.restarted {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            match handle.block_on(resume::resume_latest_conversation_for_email(
                Some(&account.email),
                None,
                &outcome.old_pids,
                Some(outcome.switch_started),
            )) {
                Ok(Some(cid)) => {
                    resume_note = format!("; resumed {}", cid);
                    resumed_conversation = Some(cid);
                }
                Ok(None) => {}
                Err(e) => {
                    resume_note = format!("; resume skipped ({})", e);
                }
            }
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let message = format!(
        "Switched to {} in {}ms{}",
        account.email, elapsed_ms, resume_note
    );

    Ok(SwitchResult {
        switched_from: from_email.map(str::to_string),
        switched_to: account.email.clone(),
        keychain_updated: outcome.keychain_updated,
        files_synced: outcome.files_synced,
        app_storage_updated: outcome.app_storage_updated,
        restarted: outcome.restarted,
        resumed_conversation,
        elapsed_ms,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("gravity_switch_switcher_{}_{}", label, nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_token() -> TokenData {
        TokenData {
            access_token: "ya29.test_access".to_string(),
            refresh_token: "1//test_refresh".to_string(),
            expires_in: Some(3600),
            expiry_timestamp: Some(1_800_000_000),
            token_type: Some("Bearer".to_string()),
            email: Some("user@example.com".to_string()),
            id_token: Some("eyJ.test.id".to_string()),
            project_id: None,
            extra: Map::new(),
        }
    }

    #[test]
    fn builds_and_encodes_keychain_payload() {
        let tok = sample_token();
        let payload = build_antigravity_cli_payload(&tok);
        assert_eq!(payload["auth_method"], "consumer");
        assert_eq!(payload["id_token"], "eyJ.test.id");
        assert_eq!(payload["token"]["access_token"], "ya29.test_access");
        assert_eq!(payload["token"]["token_type"], "Bearer");
        assert_eq!(payload["token"]["refresh_token"], "1//test_refresh");
        assert!(payload["token"]["expiry"].as_str().unwrap().contains('T'));

        let encoded = encode_keychain_secret(&payload).unwrap();
        assert!(encoded.starts_with("go-keyring-base64:"));
        let b64 = encoded.trim_start_matches("go-keyring-base64:");
        let decoded_bytes = STANDARD.decode(b64).unwrap();
        let decoded: Value = serde_json::from_slice(&decoded_bytes).unwrap();
        assert_eq!(decoded["token"]["refresh_token"], "1//test_refresh");
    }

    #[test]
    fn syncs_credential_files_with_0600_perms() {
        let home = make_temp_dir("creds");
        let tok = sample_token();
        let payload = build_antigravity_cli_payload(&tok);

        sync_credential_files_in_home(&home, &tok, &payload).unwrap();

        let cli_path = home.join(".gemini/antigravity-cli/antigravity-oauth-token");
        let creds_path = home.join(".gemini/oauth_creds.json");
        assert!(cli_path.exists());
        assert!(creds_path.exists());

        let cli_mode = fs::metadata(&cli_path).unwrap().permissions().mode() & 0o777;
        let creds_mode = fs::metadata(&creds_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(cli_mode, 0o600);
        assert_eq!(creds_mode, 0o600);

        let creds: Value =
            serde_json::from_str(&fs::read_to_string(&creds_path).unwrap()).unwrap();
        assert_eq!(creds["access_token"], "ya29.test_access");
        assert_eq!(creds["expiry_date"], 1_800_000_000_000_i64);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn updates_app_storage_preserving_existing_keys() {
        let dir = make_temp_dir("storage");
        let path = dir.join("app_storage.json");
        fs::write(
            &path,
            r#"{"onboardingPersonaId":"engineering","agy.onboarding.lastLoginUsername":"old@example.com","customKey":42}"#,
        )
        .unwrap();

        update_app_storage_at(&path, "new@example.com").unwrap();

        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains('\n'));
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["onboardingPersonaId"], "engineering");
        assert_eq!(parsed["customKey"], 42);
        assert_eq!(parsed["agy.onboarding.lastLoginUsername"], "new@example.com");
        assert_eq!(parsed["agy.onboarding.lastLoginIsGcpTos"], "false");
        assert_eq!(
            read_active_email_from_app_storage_at(&path).as_deref(),
            Some("new@example.com")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_temp_path_is_distinct_across_calls() {
        let target = PathBuf::from("/tmp/gravity_switch_unique_test.json");
        let a = unique_temp_path(&target);
        let b = unique_temp_path(&target);
        assert_ne!(a, b);
        assert!(a.file_name().unwrap().to_str().unwrap().contains(".tmp."));
    }

    #[test]
    fn write_atomic_preserves_symlink_and_cleans_temp_on_error() {
        let dir = make_temp_dir("symlink");
        let real_file = dir.join("real.json");
        let link_file = dir.join("link.json");
        fs::write(&real_file, b"old").unwrap();
        std::os::unix::fs::symlink(&real_file, &link_file).unwrap();

        write_atomic(&link_file, b"new", Some(0o600)).unwrap();
        assert!(fs::symlink_metadata(&link_file)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&real_file).unwrap(), "new");

        // Renaming onto an existing directory fails; temp file must be cleaned up.
        let subdir = dir.join("occupied_dir");
        fs::create_dir(&subdir).unwrap();
        assert!(write_atomic(&subdir, b"secret", Some(0o600)).is_err());
        let leftover_tmps: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftover_tmps.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn updates_empty_zero_byte_app_storage() {
        let dir = make_temp_dir("empty_storage");
        let path = dir.join("app_storage.json");
        fs::write(&path, b"").unwrap();

        update_app_storage_at(&path, "fresh@example.com").unwrap();
        assert_eq!(
            read_active_email_from_app_storage_at(&path).as_deref(),
            Some("fresh@example.com")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keychain_ffi_handles_over_4096_bytes_roundtrip() {
        let service = "com.example.gravity-switch.test";
        let account = "test-account-6000";
        let _ = delete_keychain_secret_for(service, account);

        let missing = read_keychain_secret_for(service, account).unwrap();
        assert!(missing.is_none());

        let payload_6k = format!("go-keyring-base64:{}", "A".repeat(6000));
        write_keychain_secret_for(service, account, &payload_6k).unwrap();
        let readback = read_keychain_secret_for(service, account).unwrap();
        assert_eq!(readback.as_deref(), Some(payload_6k.as_str()));

        // Also verify updating existing item with another >4KB value.
        let payload_6k_v2 = format!("go-keyring-base64:{}", "B".repeat(6100));
        write_keychain_secret_for(service, account, &payload_6k_v2).unwrap();
        let readback_v2 = read_keychain_secret_for(service, account).unwrap();
        assert_eq!(readback_v2.as_deref(), Some(payload_6k_v2.as_str()));

        delete_keychain_secret_for(service, account).unwrap();
        assert!(read_keychain_secret_for(service, account).unwrap().is_none());
    }
}
