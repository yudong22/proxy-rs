//! Antigravity login by pasting a token or an authorization code.
//!
//! There is no QR/redirect flow in the MVP: the operator supplies either a
//! long-lived Google `refresh_token` (obtained once from their own OAuth
//! consent) or a one-shot authorization `code` + PKCE `verifier`. Both are
//! exchanged at Google's token endpoint for the access/refresh pair, the
//! account identity is fetched from `userinfo`, and the Cloud Code project is
//! resolved — producing a ready-to-store [`AntigravityCredential`].
//!
//! The console flow is the "generate a link, then fill in automatically" one:
//! [`start_login`] mints a PKCE pair and parks it in a process-global table;
//! the browser's `?code=…` redirect is what the UI polls for via
//! [`poll_login`], which performs the exchange and stores the account.

use super::AntigravityCredential;
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;

/// One in-flight browser consent, keyed by its OAuth `state`.
#[derive(Debug, Clone)]
struct Pending {
    verifier: String,
    redirect_uri: String,
    label: String,
    outcome: Option<Result<AntigravityCredential, String>>,
    /// The `code` the loopback listener captured from the browser redirect, or
    /// one the console supplied by pasting the failed redirect URL.
    code: Option<String>,
    created_at_ms: i64,
}

/// Pending consents, process-global: the UI starts one, then polls it.
fn pending() -> &'static Mutex<HashMap<String, Pending>> {
    static PENDING: std::sync::OnceLock<Mutex<HashMap<String, Pending>>> =
        std::sync::OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A consent older than this is abandoned, so the table cannot grow forever.
const PENDING_TTL_MS: i64 = 15 * 60 * 1000;

/// Ports a running listener has claimed, so a second start in the same process
/// does not try to bind one that is already taken by our own first listener.
fn listening() -> &'static Mutex<std::collections::HashSet<u16>> {
    static LISTENING: std::sync::OnceLock<Mutex<std::collections::HashSet<u16>>> =
        std::sync::OnceLock::new();
    LISTENING.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// Bind the redirect URI's loopback port and park the `code` it receives.
///
/// Done on a background task: the browser hits this *after* the user consents,
/// so nothing is blocked. A port that cannot be bound is not fatal — the
/// console can still finish by pasting the redirect URL.
fn spawn_callback_listener(redirect_uri: &str) {
    let Some((port, path)) = loopback_target(redirect_uri) else {
        return;
    };
    {
        let mut taken = listening().lock().unwrap_or_else(|e| e.into_inner());
        if !taken.insert(port) {
            return; // already listening on this port
        }
    }
    tokio::spawn(async move {
        let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await else {
            if let Ok(mut taken) = listening().lock() {
                taken.remove(&port);
            }
            return;
        };
        // Serve one redirect, then release the port: the consent is one-shot.
        if let Ok((mut stream, _)) = listener.accept().await {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            if let Some(target) = request.split_whitespace().nth(1) {
                if target.starts_with(&path) {
                    capture_redirect(target);
                }
            }
            let body = "<html><body style=\"font-family:system-ui;padding:3rem;text-align:center\">\
                        <h2>✅ 授权完成</h2><p>可以关闭此页面，回到 Proxy RS 设置页。</p></body></html>";
            let _ = stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
            let _ = stream.shutdown().await;
        }
        if let Ok(mut taken) = listening().lock() {
            taken.remove(&port);
        }
    });
}

/// `http://127.0.0.1:51121/oauth-callback` → `(51121, "/oauth-callback")`.
fn loopback_target(redirect_uri: &str) -> Option<(u16, String)> {
    let rest = redirect_uri
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| redirect_uri.strip_prefix("http://localhost:"))?;
    let (port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    Some((port.parse().ok()?, path.to_string()))
}

/// Pull `state` + `code` out of a `GET /oauth-callback?…` request target.
fn capture_redirect(target: &str) {
    let Some(query) = target.split_once('?').map(|(_, q)| q) else {
        return;
    };
    let mut state = String::new();
    let mut code = String::new();
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let v = percent_decode(v);
        match k {
            "state" => state = v,
            "code" => code = v,
            _ => {}
        }
    }
    if state.is_empty() || code.is_empty() {
        return;
    }
    if let Ok(mut table) = pending().lock() {
        if let Some(entry) = table.get_mut(&state) {
            entry.code = Some(code);
        }
    }
}

/// Minimal `%XX` / `+` decoding — the redirect only ever carries URL-safe text.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// What the console needs to render the "open this link" step.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StartedLogin {
    pub state: String,
    pub url: String,
    pub redirect_uri: String,
}

/// Mint a consent URL and remember its PKCE verifier under `state`.
pub fn start_login(redirect_uri: Option<&str>, label: &str) -> anyhow::Result<StartedLogin> {
    let authorized = build_authorize_url(redirect_uri)?;
    let now = crate::util::unix_millis();
    let mut table = pending().lock().unwrap_or_else(|e| e.into_inner());
    // Drop expired entries while we hold the lock; cheap and keeps the map small.
    table.retain(|_, p| now - p.created_at_ms < PENDING_TTL_MS);
    table.insert(
        authorized.state.clone(),
        Pending {
            verifier: authorized.verifier.clone(),
            redirect_uri: authorized.redirect_uri.clone(),
            label: label.trim().to_string(),
            outcome: None,
            code: None,
            created_at_ms: now,
        },
    );
    drop(table);
    // Capture the browser's redirect on the loopback port so the account fills
    // itself in; if the port is taken the operator can still paste the URL.
    spawn_callback_listener(&authorized.redirect_uri);
    Ok(StartedLogin {
        state: authorized.state,
        url: authorized.url,
        redirect_uri: authorized.redirect_uri,
    })
}

/// Outcome of one poll.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LoginPoll {
    /// Still waiting for the browser to come back with a code.
    Pending,
    /// The account was stored; the row carries what the console shows.
    Success { email: String, id: String, label: String },
    /// The exchange or project discovery failed.
    Failed { error: String },
}

/// Hand the browser's `code` to a pending consent, then report its result.
///
/// Calling this with the same `state` twice is safe: the exchange runs once and
/// the cached outcome is returned after that.
pub async fn poll_login(
    client: &reqwest::Client,
    state: &str,
    code: Option<&str>,
) -> LoginPoll {
    let (verifier, redirect_uri, label, done, captured) = {
        let mut table = pending().lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = table.get_mut(state) else {
            return LoginPoll::Failed {
                error: "登录会话不存在或已过期，请重新生成授权链接".to_string(),
            };
        };
        (
            entry.verifier.clone(),
            entry.redirect_uri.clone(),
            entry.label.clone(),
            entry.outcome.clone(),
            entry.code.clone(),
        )
    };

    if let Some(outcome) = done {
        return into_poll(outcome);
    }
    // Prefer a code the console pasted, else the one the loopback listener saw.
    let code = code
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .or(captured);
    let Some(code) = code else {
        return LoginPoll::Pending;
    };

    let input = LoginInput::AuthCode {
        code,
        verifier,
        redirect_uri,
    };
    // Run the exchange once, then remember it so a second poll (or a UI retry)
    // does not replay a single-use authorization code.
    let outcome = exchange_and_build(client, input, &label)
        .await
        .map_err(|e| e.to_string());
    if let Ok(mut table) = pending().lock() {
        if let Some(entry) = table.get_mut(state) {
            entry.outcome = Some(outcome.clone());
        }
    }
    into_poll(outcome)
}

fn into_poll(outcome: Result<AntigravityCredential, String>) -> LoginPoll {
    match outcome {
        Ok(c) => LoginPoll::Success {
            email: c.email,
            id: c.id,
            label: c.label,
        },
        Err(error) => LoginPoll::Failed { error },
    }
}

/// How the operator supplied the login.
#[derive(Debug, Clone)]
pub enum LoginInput {
    /// A Google OAuth refresh token (long-lived).
    RefreshToken(String),
    /// An authorization code plus the PKCE verifier / redirect it was minted for.
    AuthCode {
        code: String,
        verifier: String,
        redirect_uri: String,
    },
}

impl LoginInput {
    /// Parse the `{kind, ...}` object the admin RPC receives.
    pub fn from_json(v: &Value) -> Result<Self> {
        let kind = v.get("kind").and_then(Value::as_str).unwrap_or("refresh_token");
        match kind {
            "auth_code" | "code" => Ok(LoginInput::AuthCode {
                code: req(v, "code")?,
                verifier: req(v, "verifier")?,
                redirect_uri: v
                    .get("redirect_uri")
                    .and_then(Value::as_str)
                    .unwrap_or("http://localhost:51121/oauth-callback")
                    .to_string(),
            }),
            _ => Ok(LoginInput::RefreshToken(req(v, "refresh_token")?)),
        }
    }
}

fn req(v: &Value, key: &str) -> Result<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("缺少字段 {key}"))
}

/// Default redirect the community Antigravity clients register. Using `oob`
/// (out-of-band) is more reliable for a public client without a loopback
/// listener, but Google deprecated `oob` for some clients; the IDE uses its own
/// hosted callback. We default to the documented loopback and let the caller
/// override via env.
const DEFAULT_REDIRECT_URI: &str = "http://localhost:51121/oauth-callback";

/// Google OAuth scopes the Antigravity client requests.
pub const SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
    "https://www.googleapis.com/auth/cclog",
    "https://www.googleapis.com/auth/experimentsandconfigs",
];

/// Things the operator needs to complete a browser consent and hand back a code.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AuthorizeUrl {
    pub url: String,
    pub verifier: String,
    pub redirect_uri: String,
    pub state: String,
}

fn authorize_endpoint() -> String {
    crate::env::non_empty("PROXY_ANTIGRAVITY_AUTHORIZE_URL")
        .unwrap_or_else(|| "https://accounts.google.com/o/oauth2/v2/auth".to_string())
}

fn default_redirect_uri() -> String {
    crate::env::non_empty("PROXY_ANTIGRAVITY_REDIRECT_URI")
        .unwrap_or_else(|| DEFAULT_REDIRECT_URI.to_string())
}

/// Per-flow PKCE + state, the caller persists these and passes `verifier` back
/// to [`LoginInput::AuthCode`]. `url` is the Google consent page to open.
///
/// Fails when the OAuth client id is not configured (see
/// [`super::client_id`]); there is nothing to put in the URL without it.
pub fn build_authorize_url(redirect_uri: Option<&str>) -> anyhow::Result<AuthorizeUrl> {
    use base64::Engine;
    use sha2::Digest;

    let verifier = random_verifier();
    let challenge = {
        let digest = sha2::Sha256::digest(verifier.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
    };
    let state = format!("{:016x}", rand::random::<u64>());
    let redirect_uri = redirect_uri
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_redirect_uri);

    let scope = SCOPES
        .iter()
        .map(|s| urlencode(s))
        .collect::<Vec<_>>()
        .join("%20");

    let client_id = super::client_id()?;
    let url = format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&scope={}\
         &access_type=offline&prompt=consent&include_granted_scopes=true\
         &code_challenge={}&code_challenge_method=S256&state={}",
        authorize_endpoint(),
        urlencode(&client_id),
        urlencode(&redirect_uri),
        scope,
        urlencode(&challenge),
        urlencode(&state),
    );

    Ok(AuthorizeUrl {
        url,
        verifier,
        redirect_uri,
        state,
    })
}

/// A PKCE code verifier: 64 URL-safe random characters (RFC 7636 allows 43–128).
fn random_verifier() -> String {
    use base64::Engine;
    let bytes: [u8; 48] = rand::random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Exchange the login for tokens, fetch the identity, resolve the project, and
/// return a complete credential ready for [`super::store::upsert_credential`].
pub async fn exchange_and_build(
    client: &reqwest::Client,
    input: LoginInput,
    label: &str,
) -> Result<AntigravityCredential> {
    let now = crate::util::unix_millis();
    let (access_token, refresh_token, expires_at_ms) = match input {
        LoginInput::RefreshToken(rt) => {
            // Validate the refresh token by immediately minting an access token.
            let mut cred = AntigravityCredential {
                refresh_token: rt,
                enabled: true,
                ..Default::default()
            };
            // A temporary non-empty id is not needed: the lock keys on id, and
            // an empty id serialises on one shared lock harmlessly.
            super::refresh_access_token(client, &mut cred).await?;
            (cred.access_token, cred.refresh_token, cred.expires_at_ms)
        }
        LoginInput::AuthCode {
            code,
            verifier,
            redirect_uri,
        } => {
            let client_id = super::client_id()?;
            let client_secret = super::client_secret()?;
            let v = token_request(
                client,
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", client_id.as_str()),
                    ("client_secret", client_secret.as_str()),
                    ("code", code.as_str()),
                    ("code_verifier", verifier.as_str()),
                    ("redirect_uri", redirect_uri.as_str()),
                ],
            )
            .await?;
            let access = v
                .get("access_token")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("授权码换 token 缺少 access_token"))?
                .to_string();
            let rt = v
                .get("refresh_token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let exp = v.get("expires_in").and_then(Value::as_i64).map(|s| {
                now.saturating_add(s.max(0).saturating_mul(1000))
            });
            (access, rt, exp)
        }
    };

    if refresh_token.trim().is_empty() {
        anyhow::bail!("未拿到 refresh_token：授权时需带 access_type=offline 与 prompt=consent");
    }

    let (email, sub) = fetch_userinfo(client, &access_token).await.unwrap_or_default();
    let id = AntigravityCredential::id_for(&sub, &email, &refresh_token);
    let mut cred = AntigravityCredential {
        id,
        label: if label.trim().is_empty() {
            if email.is_empty() { "Antigravity 账号".to_string() } else { email.clone() }
        } else {
            label.trim().to_string()
        },
        email,
        sub,
        access_token,
        refresh_token,
        expires_at_ms,
        project_id: String::new(),
        enabled: true,
        cooldown_until_ms: None,
        last_error: String::new(),
        relogin_required_since_ms: None,
        created_at_ms: now,
        last_refresh_at_ms: Some(now),
        quota_remaining: None,
        quota_fetched_at_ms: None,
    };

    // Resolve the project now so the first request does not pay for it; a
    // failure here still stores the credential (the user can fix project later),
    // but we surface the reason.
    if let Err(e) = super::project::resolve_project(client, &mut cred).await {
        cred.last_error = e.to_string();
    }

    super::store::upsert_credential(cred.clone())?;
    Ok(cred)
}

async fn token_request(
    client: &reqwest::Client,
    form: &[(&str, &str)],
) -> Result<Value> {
    let resp = client
        .post(super::token_url())
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("User-Agent", "Go-http-client/2.0")
        .form(form)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("token 请求失败: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("token 端点返回 {}: {}", status, crate::util::truncate(&body, 300));
    }
    serde_json::from_str(&body).map_err(|e| anyhow::anyhow!("token 响应非 JSON: {e}"))
}

/// `email`, `sub` from Google userinfo. Failure is non-fatal (id falls back to
/// the token hash); returns empty strings.
async fn fetch_userinfo(client: &reqwest::Client, access_token: &str) -> Result<(String, String)> {
    let base = crate::env::non_empty("PROXY_ANTIGRAVITY_USERINFO_URL")
        .unwrap_or_else(|| "https://www.googleapis.com/oauth2/v3/userinfo".to_string());
    let resp = client
        .get(&base)
        .header("Authorization", format!("Bearer {access_token}"))
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await?;
    let v: Value = resp.json().await?;
    Ok((
        v.get("email").and_then(Value::as_str).unwrap_or("").to_string(),
        v.get("sub").and_then(Value::as_str).unwrap_or("").to_string(),
    ))
}
