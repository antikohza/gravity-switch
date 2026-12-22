use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::types::TokenData;

const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_LOOPBACK_REQ_BYTES: usize = 16 * 1024;

pub const GOOGLE_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
pub const GOOGLE_AUTH_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_USERINFO_ENDPOINT: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
pub const ANTIGRAVITY_SCOPES: &str = "openid https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile https://www.googleapis.com/auth/cclog https://www.googleapis.com/auth/experimentsandconfigs https://www.googleapis.com/auth/aicode";
pub const DEFAULT_EXPIRY_SKEW_SECS: i64 = 300;

fn parse_env_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let val = if let Some(quote) = trimmed.chars().next().filter(|&c| c == '"' || c == '\'') {
        let rest = &trimmed[quote.len_utf8()..];
        let mut inner = String::new();
        let mut end = None;
        let mut escaped = false;
        for (i, ch) in rest.char_indices() {
            if quote == '"' && escaped {
                if ch == '"' || ch == '\\' {
                    inner.push(ch);
                } else {
                    inner.push('\\');
                    inner.push(ch);
                }
                escaped = false;
                continue;
            }
            if quote == '"' && ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == quote {
                end = Some(i);
                break;
            }
            inner.push(ch);
        }
        let end_idx = end?;
        let trailing = rest[end_idx + quote.len_utf8()..].trim();
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return None;
        }
        inner
    } else {
        let mut cut = trimmed.len();
        let mut prev_ws = false;
        for (i, ch) in trimmed.char_indices() {
            if ch == '#' && prev_ws {
                cut = i;
                break;
            }
            prev_ws = ch.is_ascii_whitespace();
        }
        trimmed[..cut].trim().to_string()
    };

    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

fn parse_env_file_value(content: &str, key: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let trimmed_key = k.trim();
            let normalized_key = trimmed_key
                .strip_prefix("export")
                .filter(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace()))
                .map(str::trim)
                .unwrap_or(trimmed_key);
            if normalized_key == key {
                if let Some(val) = parse_env_value(v) {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn read_env_file_value(key: &str) -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let path = std::path::PathBuf::from(home)
        .join(".gravity-switch")
        .join("oauth.env");
    let content = std::fs::read_to_string(path).ok()?;
    parse_env_file_value(&content, key)
}

fn resolve_oauth_client_key() -> Option<String> {
    if let Ok(val) = std::env::var("ANTIGRAVITY_OAUTH_CLIENT_KEY") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(val) = option_env!("ANTIGRAVITY_OAUTH_CLIENT_KEY") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    read_env_file_value("ANTIGRAVITY_OAUTH_CLIENT_KEY")
}

pub fn resolve_client_id() -> Result<String> {
    if let Ok(val) = std::env::var("ANTIGRAVITY_CLIENT_ID") {
        if !val.trim().is_empty() {
            return Ok(val.trim().to_string());
        }
    }
    if let Some(val) = option_env!("ANTIGRAVITY_CLIENT_ID") {
        if !val.trim().is_empty() {
            return Ok(val.trim().to_string());
        }
    }
    if let Some(val) = read_env_file_value("ANTIGRAVITY_CLIENT_ID") {
        return Ok(val);
    }
    Err(anyhow!(
        "Missing ANTIGRAVITY_CLIENT_ID. Set it in your environment or ~/.gravity-switch/oauth.env"
    ))
}

pub fn resolve_client_secret() -> Result<String> {
    if let Ok(val) = std::env::var("ANTIGRAVITY_CLIENT_SECRET") {
        if !val.trim().is_empty() {
            return Ok(val.trim().to_string());
        }
    }
    if let Some(val) = option_env!("ANTIGRAVITY_CLIENT_SECRET") {
        if !val.trim().is_empty() {
            return Ok(val.trim().to_string());
        }
    }
    if let Some(val) = read_env_file_value("ANTIGRAVITY_CLIENT_SECRET") {
        return Ok(val);
    }
    Err(anyhow!(
        "Missing ANTIGRAVITY_CLIENT_SECRET. Set it in your environment or ~/.gravity-switch/oauth.env"
    ))
}

#[derive(Debug, Deserialize, Serialize)]
struct TokenRefreshResponse {
    access_token: String,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenErrorResponse {
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

/// Returns true if the error indicates the refresh token is revoked/expired (`invalid_grant`).
pub fn is_invalid_grant_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("invalid_grant") || msg.contains("token has been expired or revoked")
}

/// Ensures `token` has a valid non-expired `access_token`, refreshing via OAuth2 if needed.
/// Returns `(updated_token, refreshed)`.
pub async fn ensure_fresh_token(
    client: &reqwest::Client,
    token: &TokenData,
) -> Result<(TokenData, bool)> {
    ensure_fresh_token_with_endpoint(client, token, GOOGLE_TOKEN_ENDPOINT).await
}

pub(crate) async fn ensure_fresh_token_with_endpoint(
    client: &reqwest::Client,
    token: &TokenData,
    endpoint: &str,
) -> Result<(TokenData, bool)> {
    if !token.is_expired_within(DEFAULT_EXPIRY_SKEW_SECS) {
        return Ok((token.clone(), false));
    }

    if token.refresh_token.trim().is_empty() {
        return Err(anyhow!("cannot refresh token: missing refresh_token"));
    }

    let refreshed = refresh_access_token_at(client, token, endpoint).await?;
    Ok((refreshed, true))
}

async fn refresh_access_token_at(
    client: &reqwest::Client,
    token: &TokenData,
    endpoint: &str,
) -> Result<TokenData> {
    let client_id = resolve_client_id()?;
    let client_secret = resolve_client_secret()?;
    let params = [
        ("client_id", client_id.as_str()),
        ("client_secret", client_secret.as_str()),
        ("refresh_token", token.refresh_token.as_str()),
        ("grant_type", "refresh_token"),
    ];

    let resp = client
        .post(endpoint)
        .timeout(OAUTH_HTTP_TIMEOUT)
        .form(&params)
        .send()
        .await
        .context("sending OAuth2 token refresh request")?;

    let status = resp.status();
    let body = resp
        .text()
        .await
        .context("reading OAuth2 token refresh response")?;

    if !status.is_success() {
        if let Ok(err_body) = serde_json::from_str::<TokenErrorResponse>(&body) {
            let desc = err_body.error_description.unwrap_or_default();
            return Err(anyhow!(
                "OAuth2 refresh failed ({}): {} {}",
                status.as_u16(),
                err_body.error,
                desc
            ));
        }
        return Err(anyhow!(
            "OAuth2 refresh failed ({}): {}",
            status.as_u16(),
            body
        ));
    }

    let parsed: TokenRefreshResponse =
        serde_json::from_str(&body).context("parsing OAuth2 token refresh JSON")?;

    let expires_in = parsed.expires_in.unwrap_or(3600);
    let now = Utc::now().timestamp();

    let mut updated = token.clone();
    updated.access_token = parsed.access_token;
    updated.expires_in = Some(expires_in);
    updated.expiry_timestamp = Some(now + expires_in);
    updated.token_type = parsed
        .token_type
        .or_else(|| token.token_type.clone())
        .or_else(|| Some("Bearer".to_string()));
    if let Some(id_tok) = parsed.id_token {
        if !id_tok.is_empty() {
            updated.id_token = Some(id_tok);
        }
    }
    if let Some(new_rt) = parsed.refresh_token {
        if !new_rt.is_empty() {
            updated.refresh_token = new_rt;
        }
    }

    Ok(updated)
}

#[derive(Debug, Deserialize)]
struct GoogleUserInfo {
    email: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    picture: Option<String>,
}

fn random_hex_16() -> String {
    let mut buf = [0u8; 16];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut buf))
        .is_ok();
    if !ok {
        let nanos = Utc::now().timestamp_nanos_opt().unwrap_or(0) as u128;
        let pid = std::process::id() as u128;
        let mixed = nanos ^ (pid << 64) ^ 0x9e37_79b9_7f4a_7c15;
        buf = mixed.to_be_bytes();
    }
    let mut out = String::with_capacity(32);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub(crate) fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (
                    (bytes[i + 1] as char).to_digit(16),
                    (bytes[i + 2] as char).to_digit(16),
                ) {
                    out.push(((hi << 4) | lo) as u8);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn build_google_auth_url_with_client_id(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
) -> String {
    let params = [
        ("access_type", "offline"),
        ("prompt", "consent"),
        ("include_granted_scopes", "true"),
        ("response_type", "code"),
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("scope", ANTIGRAVITY_SCOPES),
        ("state", state),
    ];
    let query: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect();
    format!("{GOOGLE_AUTH_ENDPOINT}?{}", query.join("&"))
}

#[cfg(test)]
pub(crate) fn build_google_auth_url(redirect_uri: &str, state: &str) -> String {
    let client_id = resolve_client_id().unwrap_or_default();
    build_google_auth_url_with_client_id(&client_id, redirect_uri, state)
}

pub(crate) fn parse_query_params(query: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (url_decode(k), url_decode(v)),
            None => (url_decode(pair), String::new()),
        };
        map.insert(k, v);
    }
    map
}

fn callback_html(ok: bool, title: &str, detail: &str) -> String {
    let accent = if ok { "#3FB984" } else { "#E06C75" };
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>GravitySwitch</title>\
         <style>body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;\
         background:#111214;color:#ECEEF2;font-family:-apple-system,BlinkMacSystemFont,sans-serif;}}\
         .card{{background:#181A1D;border:1px solid rgba(255,255,255,0.08);border-radius:12px;\
         padding:28px 32px;max-width:420px;}}h1{{margin:0 0 8px;font-size:18px;color:{accent};}}\
         p{{margin:0;font-size:14px;color:#9CA3AF;line-height:1.5;}}</style></head>\
         <body><div class=\"card\"><h1>{title}</h1><p>{detail}</p></div></body></html>"
    )
}

async fn read_http_request_head(socket: &mut tokio::net::TcpStream) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    loop {
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let remaining = MAX_LOOPBACK_REQ_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = n.min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_LOOPBACK_REQ_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn handle_loopback_connection(
    socket: &mut tokio::net::TcpStream,
    expected_state: &str,
) -> Option<Result<String>> {
    use tokio::io::AsyncWriteExt;

    let req = match read_http_request_head(socket).await {
        Ok(r) if !r.is_empty() => r,
        _ => return None,
    };
    let first_line = req.lines().next().unwrap_or("");
    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };

    if path != "/oauth-callback" {
        let _ = socket
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await;
        return None;
    }

    let params = parse_query_params(query);
    if let Some(err) = params.get("error") {
        let desc = params
            .get("error_description")
            .cloned()
            .unwrap_or_else(|| err.clone());
        let body = callback_html(
            false,
            "Sign-in cancelled",
            "You can close this tab and return to GravitySwitch.",
        );
        let resp = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = socket.write_all(resp.as_bytes()).await;
        return Some(Err(anyhow!("Google OAuth error: {desc}")));
    }

    let returned_state = params.get("state").map(String::as_str).unwrap_or("");
    if returned_state != expected_state {
        let body = callback_html(
            false,
            "Invalid state",
            "State mismatch. Please retry sign-in from GravitySwitch.",
        );
        let resp = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = socket.write_all(resp.as_bytes()).await;
        return None;
    }

    let Some(code) = params.get("code").filter(|c| !c.is_empty()).cloned() else {
        let body = callback_html(false, "Missing code", "Authorization code was not provided.");
        let resp = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = socket.write_all(resp.as_bytes()).await;
        return None;
    };

    let body = callback_html(
        true,
        "Account connected",
        "Sign-in complete. You can close this tab and return to GravitySwitch.",
    );
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = socket.write_all(resp.as_bytes()).await;
    Some(Ok(code))
}

/// Run an interactive Google OAuth2 loopback login flow and exchange the code for tokens + userinfo.
/// Returns `(email, name, avatar_url, token)`.
pub async fn login_with_google_loopback(
    client: &reqwest::Client,
    timeout_secs: u64,
    open_browser: bool,
) -> Result<(String, Option<String>, Option<String>, TokenData)> {
    login_with_google_loopback_checked(
        client,
        timeout_secs,
        open_browser,
        resolve_client_id(),
        resolve_client_secret(),
    )
    .await
}

async fn login_with_google_loopback_checked(
    client: &reqwest::Client,
    timeout_secs: u64,
    open_browser: bool,
    client_id: Result<String>,
    client_secret: Result<String>,
) -> Result<(String, Option<String>, Option<String>, TokenData)> {
    use tokio::net::TcpListener;

    // Validate OAuth client credentials upfront before binding the loopback listener or opening a browser.
    let client_id = client_id?;
    let client_secret = client_secret?;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("Failed to bind loopback OAuth callback listener")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/oauth-callback");
    let state = random_hex_16();
    let auth_url = build_google_auth_url_with_client_id(&client_id, &redirect_uri, &state);

    eprintln!("Google OAuth URL: {auth_url}");
    if open_browser {
        if let Err(e) = std::process::Command::new("/usr/bin/open")
            .arg(&auth_url)
            .spawn()
        {
            eprintln!("Failed to open browser automatically: {e}");
        }
    }

    let code = tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), async {
        loop {
            let (mut socket, _) = listener.accept().await?;
            match tokio::time::timeout(
                Duration::from_secs(5),
                handle_loopback_connection(&mut socket, &state),
            )
            .await
            {
                Ok(Some(outcome)) => return outcome,
                Ok(None) | Err(_) => continue,
            }
        }
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for Google OAuth callback after {timeout_secs}s"))??;

    // Exchange authorization code for tokens.
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", client_id.as_str()),
        ("client_secret", client_secret.as_str()),
        ("code", code.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
    ];
    let resp = client
        .post(GOOGLE_TOKEN_ENDPOINT)
        .timeout(OAUTH_HTTP_TIMEOUT)
        .form(&form)
        .send()
        .await
        .context("sending OAuth2 code exchange request")?;
    let status = resp.status();
    let body = resp.text().await.context("reading OAuth2 code exchange response")?;
    if !status.is_success() {
        return Err(anyhow!(
            "OAuth2 code exchange failed ({}): {}",
            status.as_u16(),
            body
        ));
    }

    let parsed: TokenRefreshResponse =
        serde_json::from_str(&body).context("parsing OAuth2 code exchange JSON")?;
    let refresh_token = parsed
        .refresh_token
        .filter(|s| !s.is_empty())
        .context("Google OAuth did not return a refresh_token (try revoking prior access or retrying with prompt=consent)")?;
    let expires_in = parsed.expires_in.unwrap_or(3600);
    let now = Utc::now().timestamp();

    // Fetch userinfo to get canonical email, name, and avatar URL.
    let ui_resp = client
        .get(GOOGLE_USERINFO_ENDPOINT)
        .timeout(OAUTH_HTTP_TIMEOUT)
        .bearer_auth(&parsed.access_token)
        .send()
        .await
        .context("fetching Google userinfo")?;
    let ui_status = ui_resp.status();
    let ui_body = ui_resp.text().await.context("reading Google userinfo response")?;
    if !ui_status.is_success() {
        return Err(anyhow!(
            "Google userinfo failed ({}): {}",
            ui_status.as_u16(),
            ui_body
        ));
    }
    let userinfo: GoogleUserInfo =
        serde_json::from_str(&ui_body).context("parsing Google userinfo JSON")?;
    if userinfo.email.trim().is_empty() {
        return Err(anyhow!("Google userinfo returned an empty email"));
    }

    let mut token = TokenData {
        access_token: parsed.access_token,
        refresh_token,
        expires_in: Some(expires_in),
        expiry_timestamp: Some(now + expires_in),
        token_type: parsed.token_type.or_else(|| Some("Bearer".to_string())),
        email: Some(userinfo.email.clone()),
        id_token: parsed.id_token.filter(|s| !s.is_empty()),
        project_id: None,
        extra: serde_json::Map::new(),
    };
    if let Some(client_key) = resolve_oauth_client_key() {
        token
            .extra
            .entry("oauth_client_key".to_string())
            .or_insert_with(|| serde_json::json!(client_key));
    }

    Ok((userinfo.email, userinfo.name, userinfo.picture, token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_token_server(status_line: &str, body: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        let body = body.to_string();

        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status_line,
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });

        format!("http://{}/token", addr)
    }

    #[tokio::test]
    async fn skips_refresh_when_token_is_fresh() {
        let client = reqwest::Client::new();
        let token = TokenData {
            access_token: "ya29.valid".to_string(),
            refresh_token: "1//refresh".to_string(),
            expiry_timestamp: Some(Utc::now().timestamp() + 3600),
            ..Default::default()
        };

        let (out, refreshed) = ensure_fresh_token(&client, &token).await.unwrap();
        assert!(!refreshed);
        assert_eq!(out.access_token, "ya29.valid");
    }

    #[tokio::test]
    async fn refreshes_expired_token_and_preserves_fields() {
        let endpoint = spawn_mock_token_server(
            "200 OK",
            r#"{"access_token":"ya29.new","expires_in":3599,"token_type":"Bearer","id_token":"eyJ.new"}"#,
        )
        .await;

        let client = reqwest::Client::new();
        let mut extra = serde_json::Map::new();
        extra.insert(
            "oauth_client_key".to_string(),
            serde_json::json!("custom-client"),
        );
        let token = TokenData {
            access_token: "ya29.old".to_string(),
            refresh_token: "1//keep-me".to_string(),
            expiry_timestamp: Some(Utc::now().timestamp() - 10),
            email: Some("user@example.com".to_string()),
            extra,
            ..Default::default()
        };

        let (out, refreshed) = ensure_fresh_token_with_endpoint(&client, &token, &endpoint)
            .await
            .unwrap();
        assert!(refreshed);
        assert_eq!(out.access_token, "ya29.new");
        assert_eq!(out.refresh_token, "1//keep-me");
        assert_eq!(out.id_token.as_deref(), Some("eyJ.new"));
        assert_eq!(out.email.as_deref(), Some("user@example.com"));
        assert_eq!(out.expires_in, Some(3599));
        assert_eq!(
            out.extra.get("oauth_client_key").and_then(|v| v.as_str()),
            Some("custom-client")
        );
        assert!(out.expiry_timestamp.unwrap() > Utc::now().timestamp() + 3000);
    }

    #[tokio::test]
    async fn detects_invalid_grant_error() {
        let endpoint = spawn_mock_token_server(
            "400 Bad Request",
            r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#,
        )
        .await;

        let client = reqwest::Client::new();
        let token = TokenData {
            access_token: "".to_string(),
            refresh_token: "1//revoked".to_string(),
            ..Default::default()
        };

        let err = ensure_fresh_token_with_endpoint(&client, &token, &endpoint)
            .await
            .unwrap_err();
        assert!(is_invalid_grant_error(&err));
    }

    #[tokio::test]
    async fn errors_when_refresh_token_missing() {
        let client = reqwest::Client::new();
        let token = TokenData {
            access_token: "".to_string(),
            refresh_token: "".to_string(),
            ..Default::default()
        };

        let err = ensure_fresh_token(&client, &token).await.unwrap_err();
        assert!(err.to_string().contains("missing refresh_token"));
    }

    #[test]
    fn builds_google_auth_url_and_parses_query_params() {
        let redirect = "http://127.0.0.1:54321/oauth-callback";
        let state = "deadbeef01234567";
        let url = build_google_auth_url(redirect, state);
        assert!(url.starts_with(GOOGLE_AUTH_ENDPOINT));
        assert!(url.contains("access_type=offline"));
        assert!(url.contains("prompt=consent"));
        assert!(url.contains("state=deadbeef01234567"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A54321%2Foauth-callback"));

        let parsed = parse_query_params("code=4%2F0AfJohX%2Babc&state=deadbeef01234567&scope=a+b");
        assert_eq!(parsed.get("code").map(String::as_str), Some("4/0AfJohX+abc"));
        assert_eq!(parsed.get("state").map(String::as_str), Some("deadbeef01234567"));
        assert_eq!(parsed.get("scope").map(String::as_str), Some("a b"));
    }

    #[tokio::test]
    async fn loopback_recovers_from_mismatched_state_and_chunked_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                if let Some(res) = handle_loopback_connection(&mut sock, "expected123").await {
                    return res.unwrap();
                }
            }
        });

        // 1. Send a stray request with wrong state; server should return 400 and keep listening.
        let mut bad = tokio::net::TcpStream::connect(addr).await.unwrap();
        bad.write_all(b"GET /oauth-callback?state=wrong&code=bad HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut resp_buf = [0u8; 512];
        let n = bad.read(&mut resp_buf).await.unwrap();
        assert!(String::from_utf8_lossy(&resp_buf[..n]).starts_with("HTTP/1.1 400"));

        // 2. Send valid callback split across two TCP writes.
        let mut good = tokio::net::TcpStream::connect(addr).await.unwrap();
        good.write_all(b"GET /oauth-callback?state=expected123")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        good.write_all(b"&code=valid_code_42 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();

        let code = server.await.unwrap();
        assert_eq!(code, "valid_code_42");
    }

    #[tokio::test]
    async fn loopback_times_out_stalled_preconnect_and_accepts_callback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                match tokio::time::timeout(
                    Duration::from_millis(100),
                    handle_loopback_connection(&mut sock, "state_ok"),
                )
                .await
                {
                    Ok(Some(res)) => return res.unwrap(),
                    Ok(None) | Err(_) => continue,
                }
            }
        });

        // 1. Browser speculative preconnect: opens TCP, sends 0 bytes, stays open.
        let _stalled = tokio::net::TcpStream::connect(addr).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;

        // 2. Real callback arrives after preconnect times out.
        let mut good = tokio::net::TcpStream::connect(addr).await.unwrap();
        good.write_all(b"GET /oauth-callback?state=state_ok&code=fresh_code HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();

        let code = server.await.unwrap();
        assert_eq!(code, "fresh_code");
    }

    #[test]
    fn parses_env_file_export_quotes_and_inline_comments() {
        let env_dq = r#"
# export ANTIGRAVITY_CLIENT_ID="commented-out"
export ANTIGRAVITY_CLIENT_ID="cid-123" # inline comment
"#;
        assert_eq!(
            parse_env_file_value(env_dq, "ANTIGRAVITY_CLIENT_ID").as_deref(),
            Some("cid-123")
        );

        assert_eq!(
            parse_env_file_value("export   KEY='val#keep' # comment", "KEY").as_deref(),
            Some("val#keep")
        );
        assert_eq!(
            parse_env_file_value("export\tKEY=\"val\\\"esc\" # trailing", "KEY").as_deref(),
            Some("val\"esc")
        );
        assert_eq!(
            parse_env_file_value("KEY=plain # trailing comment", "KEY").as_deref(),
            Some("plain")
        );
        assert_eq!(
            parse_env_file_value("KEY=plain#keep # trailing comment", "KEY").as_deref(),
            Some("plain#keep")
        );
        assert_eq!(
            parse_env_file_value("KEY=plain\t#comment", "KEY").as_deref(),
            Some("plain")
        );
        assert_eq!(parse_env_file_value("KEY=# only comment", "KEY"), None);
        assert_eq!(parse_env_file_value("KEY=\"\" # empty", "KEY"), None);
        assert_eq!(parse_env_file_value("exportKEY=\"wrong\"", "KEY"), None);
        assert_eq!(parse_env_file_value("KEY=\"val\"junk", "KEY"), None);
    }

    #[tokio::test]
    async fn loopback_login_fails_early_when_credentials_missing() {
        let client = reqwest::Client::new();

        let err_id = login_with_google_loopback_checked(
            &client,
            60,
            true,
            Err(anyhow!("Missing ANTIGRAVITY_CLIENT_ID")),
            Ok("secret-ok".to_string()),
        )
        .await
        .unwrap_err();
        assert!(err_id.to_string().contains("Missing ANTIGRAVITY_CLIENT_ID"));

        let err_secret = login_with_google_loopback_checked(
            &client,
            60,
            true,
            Ok("id-ok".to_string()),
            Err(anyhow!("Missing ANTIGRAVITY_CLIENT_SECRET")),
        )
        .await
        .unwrap_err();
        assert!(err_secret
            .to_string()
            .contains("Missing ANTIGRAVITY_CLIENT_SECRET"));
    }
}
