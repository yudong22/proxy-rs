//! Antigravity login by pasting a token or an authorization code.
//!
//! There is no QR/redirect flow in the MVP: the operator supplies either a
//! long-lived Google `refresh_token` (obtained once from their own OAuth
//! consent) or a one-shot authorization `code` + PKCE `verifier`. Both are
//! exchanged at Google's token endpoint for the access/refresh pair, the
//! account identity is fetched from `userinfo`, and the Cloud Code project is
//! resolved — producing a ready-to-store [`AntigravityCredential`].

use super::AntigravityCredential;
use anyhow::Result;
use serde_json::Value;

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
pub fn build_authorize_url(redirect_uri: Option<&str>) -> AuthorizeUrl {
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

    let url = format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&scope={}\
         &access_type=offline&prompt=consent&include_granted_scopes=true\
         &code_challenge={}&code_challenge_method=S256&state={}",
        authorize_endpoint(),
        urlencode(super::CLIENT_ID),
        urlencode(&redirect_uri),
        scope,
        urlencode(&challenge),
        urlencode(&state),
    );

    AuthorizeUrl {
        url,
        verifier,
        redirect_uri,
        state,
    }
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
            let v = token_request(
                client,
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", super::CLIENT_ID),
                    ("client_secret", super::CLIENT_SECRET),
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
