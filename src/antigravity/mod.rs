//! Antigravity (Google Cloud Code) credential stack and API client.
//!
//! Mirrors the shape of [`crate::workbuddy_auth`]: typed credentials, a 0600
//! store, per-account serialised OAuth refresh, and a due-refresh report. The
//! data-plane request/stream client lives in [`crate::channels::antigravity`].
//!
//! Layers: this module has I/O (token endpoint, on-disk store), so it is Layer 3
//! like `workbuddy_auth`, *not* the pure translate core. The Gemini↔OpenAI body
//! mapping itself is in [`crate::translate::antigravity`].
//!
//! | file | owns |
//! |---|---|
//! | [`types`] | the credential shape, stable ids, usability/refresh rules |
//! | [`store`] | reading/writing `antigravity-credentials.json` |
//! | [`oauth`] | refresh-token / auth-code → token exchange, userinfo, project |
//! | [`refresh`] | per-account serialised token renewal + due-refresh report |
//! | [`project`] | `loadCodeAssist` project discovery |

mod oauth;
mod project;
mod refresh;
mod store;
mod types;
pub mod catalog;

pub use catalog::*;
pub use oauth::*;
pub use project::*;
pub use refresh::*;
pub use store::*;
pub use types::*;

/// Cloud Code gateway used by the installed Antigravity client.
///
/// The client is launched with `--cloud_code_endpoint
/// https://daily-cloudcode-pa.googleapis.com` (see its `language_server`
/// argv), and the same OAuth token that gets `429 RESOURCE_EXHAUSTED` on
/// `cloudcode-pa.googleapis.com` succeeds on this host. Both hosts advertise
/// the same model catalog, so this is a routing difference, not an account
/// quota exhaustion: the production endpoint's generation bucket is exhausted
/// while the daily endpoint's is not. Override via `PROXY_ANTIGRAVITY_UPSTREAM`.
pub const DEFAULT_UPSTREAM: &str = "https://daily-cloudcode-pa.googleapis.com";

/// Google OAuth token endpoint.
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// Community-confirmed installed-app OAuth client (public value, not a secret).
pub const CLIENT_ID: &str =
    "REPLACED_CLIENT_ID.apps.googleusercontent.com";
pub const CLIENT_SECRET: &str = "REPLACED_CLIENT_SECRET";

/// Client `User-Agent`. Must track the installed Antigravity client's major
/// version: older values (1.x) are rejected by the gateway with a 200 stream
/// whose text is "This version of Antigravity is no longer supported". The
/// installed client here is 2.38.0; override via `PROXY_ANTIGRAVITY_UA`.
pub const DEFAULT_USER_AGENT: &str = "antigravity/2.38.0 darwin/arm64";

fn upstream_base() -> String {
    crate::env::non_empty("PROXY_ANTIGRAVITY_UPSTREAM")
        .unwrap_or_else(|| DEFAULT_UPSTREAM.to_string())
}

pub(crate) fn token_url() -> String {
    crate::env::non_empty("PROXY_ANTIGRAVITY_TOKEN_URL")
        .unwrap_or_else(|| TOKEN_URL.to_string())
}

fn user_agent() -> String {
    crate::env::non_empty("PROXY_ANTIGRAVITY_UA")
        .unwrap_or_else(|| DEFAULT_USER_AGENT.to_string())
}

/// The effective client User-Agent (for error messages).
pub fn client_user_agent() -> String {
    user_agent()
}

/// Apply the Antigravity fingerprint + auth headers to a request.
///
/// `Authorization: Bearer` is the only auth; the rest identify the client so
/// the gateway routes the request like an IDE turn. Streaming callers add
/// `Accept: text/event-stream` themselves.
pub(crate) fn apply_headers(
    req: reqwest::RequestBuilder,
    access_token: &str,
) -> reqwest::RequestBuilder {
    req.header("Authorization", format!("Bearer {access_token}"))
        .header("Content-Type", "application/json")
        .header("User-Agent", user_agent())
        .header("X-Goog-Api-Client", "google-cloud-sdk vscode_cloudshelleditor/0.1")
        .header(
            "Client-Metadata",
            r#"{"ideType":"ANTIGRAVITY","platform":"MACOS","pluginType":"GEMINI"}"#,
        )
}

/// Static model ladder — the ids Antigravity actually serves on the free tier.
///
/// Derived from a live `v1internal:fetchAvailableModels` on a free-tier account
/// (2026-12); paid-only models (`claude-*`, `gemini-3-pro*`) are excluded because
/// they return 429/quota on this tier. Each entry is `(id, supports_thinking,
/// default thinking budget)`. Unknown ids are passed through as-is.
pub const STATIC_MODELS: &[(&str, bool, Option<u32>)] = &[
    ("gemini-3-flash", true, Some(8000)),
    ("gemini-3.8-flash-tiered", true, Some(8000)),
    ("gemini-3.1-flash-lite", true, Some(1024)),
    ("gemini-3.5-flash-lite", true, Some(1024)),
    ("gemini-2.5-flash", true, Some(8000)),
    ("gemini-2.5-flash-thinking", true, Some(16000)),
    ("gemini-2.5-flash-lite", true, Some(1024)),
    ("gemini-4-hydrogen-sonar", true, Some(8000)),
];

/// Resolve a model id to its thinking profile. Unknown ids are assumed not to
/// accept a `thinkingConfig` (safer: omit it rather than 400).
pub(crate) fn model_profile(model: &str) -> crate::translate::antigravity::ModelProfile {
    match STATIC_MODELS.iter().find(|(id, _, _)| *id == model) {
        Some((_, supports, budget)) => crate::translate::antigravity::ModelProfile {
            supports_thinking: *supports,
            default_thinking_budget: *budget,
        },
        None => crate::translate::antigravity::ModelProfile::default(),
    }
}

/// The advertised model ids (for `/v1/models` and the Codex/DSH catalog).
pub fn model_ids() -> Vec<&'static str> {
    STATIC_MODELS.iter().map(|(id, _, _)| *id).collect()
}

/// `agent/<ms>/<uuid>/4`, the request id Antigravity turns carry. Generated in
/// the I/O layer so the translate core stays clock-free.
pub fn request_id(now_ms: i64) -> String {
    format!("agent/{now_ms}/{}/4", uuid_v4())
}

fn uuid_v4() -> String {
    let b: [u8; 16] = rand::random();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-a{:01x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], (b[6] & 0x0f), b[7], (b[8] & 0x0f), b[9],
        b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Endpoint for a `v1internal:` action, e.g. `generateContent`.
pub(crate) fn action_url(action: &str, query: &str) -> String {
    let base = upstream_base().trim_end_matches('/').to_string();
    if query.is_empty() {
        format!("{base}/v1internal:{action}")
    } else {
        format!("{base}/v1internal:{action}?{query}")
    }
}

/// Outcome of one refresh attempt, for the report.
#[derive(Debug, Clone)]
pub struct RefreshResult {
    pub id: String,
    pub label: String,
    pub refreshed: bool,
    pub error: String,
    pub needs_relogin: bool,
}

/// Aggregate of a due-refresh pass.
#[derive(Debug, Clone, Default)]
pub struct RefreshReport {
    pub total: usize,
    pub refreshed: usize,
    pub failed: usize,
    pub needs_relogin: usize,
    pub details: Vec<RefreshResult>,
}

/// Pull the current/default usable account, if any (used by `loadCodeAssist`
/// during a fresh import before the pool exists).
pub fn first_enabled() -> Option<AntigravityCredential> {
    load_credentials().into_iter().find(|c| c.enabled)
}

/// Process-global Antigravity pool handle.
///
/// Unlike the WorkBuddy pool (threaded through axum `Extension`s), the
/// Antigravity pool is installed here at startup and read from the
/// `forward_request` branch. This keeps the
/// [`crate::proxy::forward_request`] signature — and every existing handler and
/// test that builds it — unchanged, while still letting the request path reach
/// the pool. Set by both host binaries after constructing it.
///
/// A `RwLock`, not a `OnceLock`: the desktop re-runs its startup wiring when
/// settings are hot-applied, and that second install must replace the pool.
/// With `OnceLock` the first (often empty, because it ran before any account was
/// added) snapshot won forever, so every later request reported "no usable
/// account" while the credential file was plainly populated.
static POOL: std::sync::RwLock<Option<crate::antigravity::SharedAntigravityPool>> =
    std::sync::RwLock::new(None);

/// Install (or replace) the process-global pool. Returns the installed handle.
///
/// Idempotent in the useful direction: a later call *does* take effect, which is
/// what a proxy restart or a hot-applied setting change needs.
pub fn install_pool(
    pool: crate::antigravity::SharedAntigravityPool,
) -> crate::antigravity::SharedAntigravityPool {
    let installed = {
        let mut slot = POOL.write().unwrap_or_else(|e| e.into_inner());
        // Replace, do not `get_or_insert`: a restart rebuilt a *newer* pool from
        // a credential file that may have gained accounts since the first
        // install, so the newest handle is the one the request path must see.
        *slot = Some(pool.clone());
        pool
    };
    if std::env::var_os("PROXY_ANTIGRAVITY_DEBUG").is_some() {
        eprintln!(
            "[ag] install_pool: store={} (data_dir env={:?})",
            credentials_path().display(),
            std::env::var("PROXY_DATA_DIR").ok(),
        );
    }
    installed
}

/// The installed pool, if any. `None` before startup wiring (or in library-only
/// tests that never install one).
pub fn pool() -> Option<crate::antigravity::SharedAntigravityPool> {
    POOL.read().unwrap_or_else(|e| e.into_inner()).clone()
}
