use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

/// Daemon discovery file stored in `~/.gemini/antigravity/daemon/*.json`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonInfo {
    pub pid: u32,
    pub https_port: u16,
    #[serde(default)]
    pub http_port: Option<u16>,
    #[serde(default)]
    pub ls_version: Option<String>,
    pub csrf_token: String,
}

/// Effective modification time for `<uuid>.db`, taking `<uuid>.db-wal` into account
/// since SQLite WAL mode often updates `-wal` without bumping the main `.db` mtime.
fn effective_db_mtime(db_path: &Path) -> Option<SystemTime> {
    let db_mtime = db_path.metadata().and_then(|m| m.modified()).ok()?;
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let wal_mtime = wal_path.metadata().and_then(|m| m.modified()).ok();
    Some(match wal_mtime {
        Some(wm) if wm > db_mtime => wm,
        _ => db_mtime,
    })
}

/// Find the most recently modified `.db` conversation file within `max_age`,
/// ignoring `-wal`, `-shm`, and `-journal` sidecar entries as standalone results
/// while still factoring matching `-wal` mtimes into the `.db` timestamp.
pub fn find_recent_conversation_in_dir(
    conversations_dir: &Path,
    max_age: Duration,
) -> Result<Option<String>> {
    if !conversations_dir.exists() {
        return Ok(None);
    }

    let now = SystemTime::now();
    let mut best: Option<(SystemTime, String)> = None;

    for entry in std::fs::read_dir(conversations_dir)
        .with_context(|| format!("failed to read {}", conversations_dir.display()))?
    {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !file_name.ends_with(".db")
            || file_name.contains("-wal")
            || file_name.contains("-shm")
            || file_name.contains("-journal")
        {
            continue;
        }

        let Some(modified) = effective_db_mtime(&path) else {
            continue;
        };

        // Treat future mtimes (clock skew) as age=0, but keep comparing all files.
        if let Ok(age) = now.duration_since(modified) {
            if age > max_age {
                continue;
            }
        }

        let stem = file_name.trim_end_matches(".db").to_string();
        match &best {
            Some((best_time, _)) if modified <= *best_time => {}
            _ => best = Some((modified, stem)),
        }
    }

    Ok(best.map(|(_, id)| id))
}

/// Default conversations directory: `~/.gemini/antigravity/conversations`.
pub fn default_conversations_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME environment variable not set")?;
    Ok(PathBuf::from(home).join(".gemini/antigravity/conversations"))
}

/// Default daemon discovery directory: `~/.gemini/antigravity/daemon`.
pub fn default_daemon_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME environment variable not set")?;
    Ok(PathBuf::from(home).join(".gemini/antigravity/daemon"))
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

/// Parse `ps -o state=,comm=` output and return true only if non-zombie and `language_server`.
pub fn is_ps_row_live_language_server(ps_output: &str) -> bool {
    let trimmed = ps_output.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut parts = trimmed.split_whitespace();
    let Some(state) = parts.next() else {
        return false;
    };
    if state.starts_with('Z') {
        return false;
    }
    let rest = trimmed[state.len()..].trim();
    rest.contains("language_server")
}

/// Check if a process ID is alive, non-zombie, AND actually a `language_server` process.
/// Checks `kill(pid, 0)` first so dead PIDs never spawn `ps -p`.
pub fn is_pid_alive(pid: u32) -> bool {
    if !is_pid_running_fast(pid) {
        return false;
    }
    let Ok(out) = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "state=,comm="])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    is_ps_row_live_language_server(&String::from_utf8_lossy(&out.stdout))
}

/// Read valid `DaemonInfo` entries from `daemon_dir` whose mtime >= `min_mtime`
/// (checked BEFORE reading/parsing JSON), sorted newest-first.
pub fn read_daemon_infos_since(
    daemon_dir: &Path,
    min_mtime: Option<SystemTime>,
) -> Vec<(SystemTime, DaemonInfo)> {
    let Ok(entries) = std::fs::read_dir(daemon_dir) else {
        return Vec::new();
    };
    let mut infos = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        if let Some(cutoff) = min_mtime {
            if mtime < cutoff {
                continue;
            }
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(info) = serde_json::from_str::<DaemonInfo>(&raw) else {
            continue;
        };
        if info.https_port == 0 || info.csrf_token.is_empty() {
            continue;
        }
        infos.push((mtime, info));
    }
    infos.sort_by(|a, b| b.0.cmp(&a.0));
    infos
}

/// Read all valid `DaemonInfo` entries from `daemon_dir`, sorted newest-first.
pub fn read_daemon_infos(daemon_dir: &Path) -> Vec<(SystemTime, DaemonInfo)> {
    read_daemon_infos_since(daemon_dir, None)
}

/// Poll `~/.gemini/antigravity/daemon/*.json` for a live `language_server` matching
/// `target_pid` (if provided), excluding `excluded_pids`, and optionally requiring
/// `mtime >= min_mtime`.
pub async fn wait_for_daemon_info(
    daemon_dir: &Path,
    target_pid: Option<u32>,
    excluded_pids: &[u32],
    min_mtime: Option<SystemTime>,
    timeout: Duration,
) -> Result<Option<DaemonInfo>> {
    let start = tokio::time::Instant::now();
    // Allow 1s filesystem timestamp granularity tolerance before min_mtime.
    let cutoff = min_mtime.map(|t| t.checked_sub(Duration::from_secs(1)).unwrap_or(t));

    loop {
        let infos = read_daemon_infos_since(daemon_dir, cutoff);
        for (_mtime, info) in infos {
            if let Some(pid) = target_pid {
                if info.pid == pid && is_pid_alive(info.pid) {
                    return Ok(Some(info));
                }
            } else if !excluded_pids.contains(&info.pid) && is_pid_alive(info.pid) {
                return Ok(Some(info));
            }
        }

        if start.elapsed() >= timeout {
            if target_pid.is_none() {
                for (_mtime, info) in read_daemon_infos_since(daemon_dir, cutoff) {
                    if !excluded_pids.contains(&info.pid) && is_pid_alive(info.pid) {
                        return Ok(Some(info));
                    }
                }
            }
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

static LOCAL_TLS_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// Return a shared HTTP client that accepts the language_server's self-signed localhost cert.
fn get_insecure_local_client() -> Result<&'static reqwest::Client> {
    if let Some(c) = LOCAL_TLS_CLIENT.get() {
        return Ok(c);
    }
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(10))
        .build()
        .context("failed to build localhost TLS client")?;
    let _ = LOCAL_TLS_CLIENT.set(client);
    Ok(LOCAL_TLS_CLIENT.get().expect("client just initialized"))
}

async fn post_ls_rpc(
    client: &reqwest::Client,
    port: u16,
    csrf_token: &str,
    method: &str,
    body: Value,
) -> Result<Value> {
    let url = format!(
        "https://127.0.0.1:{}/exa.language_server_pb.LanguageServerService/{}",
        port, method
    );
    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Cookie", format!("csrfToken={}", csrf_token))
        .header("x-codeium-csrf-token", csrf_token)
        .header("Connect-Protocol-Version", "1")
        .json(&body)
        .send()
        .await
        .with_context(|| format!("RPC {} request failed", method))?;

    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("RPC {} returned {}: {}", method, status, text);
    }
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&text).with_context(|| format!("invalid JSON from {}", method))
}

fn collect_emails(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                if k.to_ascii_lowercase().contains("email") {
                    if let Some(s) = v.as_str() {
                        let trimmed = s.trim();
                        if trimmed.contains('@') {
                            out.push(trimmed.to_string());
                        }
                    }
                }
                collect_emails(v, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_emails(item, out);
            }
        }
        _ => {}
    }
}

/// Verify `GetAuthStatus` response: reject if `hasValidAuth == false` or if an email
/// field is present and mismatches `expected_email`. Allows responses without email
/// when `hasValidAuth` is not `false` (Antigravity 2.36.0 `GetAuthStatus` omits email).
pub fn verify_auth_status_matches_email(auth: &Value, expected_email: &str) -> Result<()> {
    let has_valid_auth = auth
        .get("authResult")
        .and_then(|r| r.get("hasValidAuth"))
        .and_then(|v| v.as_bool())
        .or_else(|| auth.get("hasValidAuth").and_then(|v| v.as_bool()));

    if has_valid_auth == Some(false) {
        anyhow::bail!(
            "language_server GetAuthStatus reported hasValidAuth=false (expected {})",
            expected_email
        );
    }

    let mut found = Vec::new();
    collect_emails(auth, &mut found);
    if !found.is_empty()
        && !found
            .iter()
            .any(|e| e.eq_ignore_ascii_case(expected_email))
    {
        anyhow::bail!(
            "language_server GetAuthStatus reported {:?}, expected {}",
            found,
            expected_email
        );
    }
    Ok(())
}

/// Detect the most recent conversation (within 15 minutes), locate the new `language_server`
/// daemon endpoint, verify auth status matches `target_email` (if provided), resolve
/// outstanding steps, and send a continuation message (`continue_execution: true`).
pub async fn resume_latest_conversation_for_email(
    target_email: Option<&str>,
    target_pid: Option<u32>,
    excluded_pids: &[u32],
    min_mtime: Option<SystemTime>,
) -> Result<Option<String>> {
    let conv_dir = default_conversations_dir()?;
    let Some(cascade_id) =
        find_recent_conversation_in_dir(&conv_dir, Duration::from_secs(15 * 60))?
    else {
        return Ok(None);
    };

    let daemon_dir = default_daemon_dir()?;
    let Some(daemon) = wait_for_daemon_info(
        &daemon_dir,
        target_pid,
        excluded_pids,
        min_mtime,
        Duration::from_secs(10),
    )
    .await?
    else {
        anyhow::bail!(
            "timed out waiting for language_server daemon info in {}",
            daemon_dir.display()
        );
    };

    let client = get_insecure_local_client()?;

    // 1. Verify auth status on the new language_server instance.
    let auth = post_ls_rpc(
        client,
        daemon.https_port,
        &daemon.csrf_token,
        "GetAuthStatus",
        json!({}),
    )
    .await?;

    if let Some(expected) = target_email {
        verify_auth_status_matches_email(&auth, expected)?;
    }

    // 2. Resolve any outstanding tool/confirmation steps if present.
    let _ = post_ls_rpc(
        client,
        daemon.https_port,
        &daemon.csrf_token,
        "ResolveOutstandingSteps",
        json!({ "cascade_id": cascade_id }),
    )
    .await;

    // 3. Resume Cascade execution.
    post_ls_rpc(
        client,
        daemon.https_port,
        &daemon.csrf_token,
        "SendUserCascadeMessage",
        json!({
            "cascade_id": cascade_id,
            "message_text": "Account rotation completed. Continue previous task.",
            "continue_execution": true
        }),
    )
    .await?;

    Ok(Some(cascade_id))
}

/// Backward-compatible wrapper for `resume_latest_conversation_for_email`.
pub async fn resume_latest_conversation(
    target_pid: Option<u32>,
    excluded_pids: &[u32],
) -> Result<Option<String>> {
    resume_latest_conversation_for_email(None, target_pid, excluded_pids, None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("gravity_switch_resume_{}_{}", label, nanos));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn finds_most_recent_db_ignoring_sidecars() {
        let dir = make_temp_dir("conv");
        let uuid_old = "11111111-1111-1111-1111-111111111111";
        let uuid_new = "22222222-2222-2222-2222-222222222222";

        File::create(dir.join(format!("{}.db", uuid_old))).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        File::create(dir.join(format!("{}.db", uuid_new))).unwrap();
        // Sidecar -shm/-journal on uuid_old should not make uuid_old win.
        File::create(dir.join(format!("{}.db-shm", uuid_old))).unwrap();
        File::create(dir.join(format!("{}.db-journal", uuid_old))).unwrap();
        File::create(dir.join("notes.pb")).unwrap();

        let found = find_recent_conversation_in_dir(&dir, Duration::from_secs(60)).unwrap();
        assert_eq!(found.as_deref(), Some(uuid_new));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_most_recent_db_via_wal_and_future_mtime() {
        let dir = make_temp_dir("wal_future");
        let uuid_a = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let uuid_b = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";

        let db_a = dir.join(format!("{}.db", uuid_a));
        let db_b = dir.join(format!("{}.db", uuid_b));
        File::create(&db_a).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        File::create(&db_b).unwrap();

        // Bump uuid_a's -wal to +30s in the future and uuid_b's .db to +90s in the future.
        // Without short-circuiting on the first future mtime, uuid_b (+90s) must win over uuid_a (+30s).
        let now = SystemTime::now();
        let wal_a = dir.join(format!("{}.db-wal", uuid_a));
        File::create(&wal_a)
            .unwrap()
            .set_modified(now + Duration::from_secs(30))
            .unwrap();
        OpenOptions::new()
            .write(true)
            .open(&db_b)
            .unwrap()
            .set_modified(now + Duration::from_secs(90))
            .unwrap();

        let found = find_recent_conversation_in_dir(&dir, Duration::from_secs(60)).unwrap();
        assert_eq!(found.as_deref(), Some(uuid_b));

        // Now bump uuid_a's -wal to +180s; uuid_a should win via its -wal mtime.
        OpenOptions::new()
            .write(true)
            .open(&wal_a)
            .unwrap()
            .set_modified(now + Duration::from_secs(180))
            .unwrap();
        let found2 = find_recent_conversation_in_dir(&dir, Duration::from_secs(60)).unwrap();
        assert_eq!(found2.as_deref(), Some(uuid_a));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn returns_none_for_missing_dir() {
        let dir = std::env::temp_dir().join("gravity_switch_nonexistent_dir_12345");
        let found = find_recent_conversation_in_dir(&dir, Duration::from_secs(60)).unwrap();
        assert!(found.is_none());
    }

    #[test]
    fn parses_daemon_json_files() {
        let dir = make_temp_dir("daemon");
        let mut f = File::create(dir.join("hub_59011.json")).unwrap();
        writeln!(
            f,
            r#"{{"pid": 1412, "httpsPort": 59010, "httpPort": 59011, "lsVersion": "2.36.0", "csrfToken": "abc-123"}}"#
        )
        .unwrap();

        let mut bad = File::create(dir.join("hub_0.json")).unwrap();
        writeln!(bad, r#"{{"pid": 9999, "httpsPort": 0, "csrfToken": "x"}}"#).unwrap();

        let infos = read_daemon_infos(&dir);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].1.pid, 1412);
        assert_eq!(infos[0].1.https_port, 59010);
        assert_eq!(infos[0].1.csrf_token, "abc-123");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verifies_auth_status_email() {
        let with_email = json!({"userStatus": {"email": "Alice@Example.com"}});
        assert!(verify_auth_status_matches_email(&with_email, "alice@example.com").is_ok());
        assert!(verify_auth_status_matches_email(&with_email, "bob@example.com").is_err());

        let valid_no_email = json!({"authResult": {"hasValidAuth": true, "grantedScopes": ["email"]}});
        assert!(verify_auth_status_matches_email(&valid_no_email, "bob@example.com").is_ok());

        let invalid_auth = json!({"authResult": {"hasValidAuth": false}});
        assert!(verify_auth_status_matches_email(&invalid_auth, "bob@example.com").is_err());

        assert!(verify_auth_status_matches_email(&json!({}), "bob@example.com").is_ok());
    }

    #[test]
    fn rejects_zombie_language_server_in_ps_output() {
        assert!(!is_ps_row_live_language_server("Z   /Applications/Antigravity.app/Contents/Resources/bin/language_server"));
        assert!(!is_ps_row_live_language_server("Z+  language_server"));
        assert!(is_ps_row_live_language_server("S   /Applications/Antigravity.app/Contents/Resources/bin/language_server"));
        assert!(!is_ps_row_live_language_server("S   /usr/bin/python3"));
        assert!(!is_ps_row_live_language_server(""));
    }
}
