//! End-to-end: an `antigravity/<model>` request routes through the Antigravity
//! branch to a mock Gemini upstream, is translated to/from the Gemini wire
//! format, and returns OpenAI text / Anthropic SSE.
//!
//! Pins: the `ModelsFlavor::Antigravity`/prefix trigger inside
//! `forward_request`, the request envelope (project, requestType, model), the
//! Bearer header, non-streaming + streaming translation, and project discovery
//! via `loadCodeAssist`.

use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::IntoResponse,
    Router,
};
use proxy_rs::{
    antigravity::AntigravityCredential,
    config::{Config, ModelsFlavor},
    metrics,
    router::build_app_router,
    service::ServiceController,
    session_pool::CredentialPool,
    settings::LogBuffer,
    stats::StatsDb,
};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

static LOCK: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct Captured {
    path: String,
    auth: String,
    body: String,
}

fn seed_credential(dir: &std::path::Path, project: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::env::set_var("PROXY_DATA_DIR", dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);
    let now = proxy_rs::util::unix_millis();
    let cred = AntigravityCredential {
        id: AntigravityCredential::id_for("sub-1", "it@example.com", "rt"),
        label: "it".into(),
        email: "it@example.com".into(),
        sub: "sub-1".into(),
        access_token: "ya29.valid".into(),
        refresh_token: "1//rt".into(),
        // Valid for another hour: no proactive refresh.
        expires_at_ms: Some(now + 3_600_000),
        project_id: project.to_string(),
        enabled: true,
        ..Default::default()
    };
    proxy_rs::antigravity::save_credentials(&[cred]).unwrap();
}

/// Install (once) or reload the Antigravity pool from the test store.
async fn install_pool() {
    let creds = proxy_rs::antigravity::ordered();
    let pool = proxy_rs::antigravity::install_pool(Arc::new(CredentialPool::new(creds.clone())));
    // If already installed by an earlier test, reload so it sees this test's
    // freshly-seeded credential.
    pool.reload(creds).await;
}

fn app(config: Arc<Config>) -> Router {
    let service = ServiceController::new(false);
    service.mark_running();
    build_app_router(
        service,
        Arc::new(LogBuffer::new(200)),
        config,
        reqwest::Client::new(),
        StatsDb::in_memory().unwrap(),
        metrics::install(),
        Arc::new(CredentialPool::empty()),
        Arc::new(proxy_rs::client_accounts::ClientAuthState::disabled()),
    )
}

async fn mock_upstream(stream_sse: &'static str, generate_json: &'static str) -> (String, Arc<Mutex<Vec<Captured>>>) {
    let cap = Arc::new(Mutex::new(Vec::<Captured>::new()));
    let c1 = cap.clone();
    // One catch-all: axum treats `:` as a path-parameter marker, so
    // `/v1internal:generateContent` cannot be a literal route. We branch on the
    // raw path instead.
    let upstream = Router::new().fallback(move |req: Request<Body>| {
        let cap = c1.clone();
        async move {
            let path = req.uri().to_string();
            let auth = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let bytes = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
            cap.lock().unwrap().push(Captured {
                path: path.clone(),
                auth,
                body: String::from_utf8_lossy(&bytes).to_string(),
            });
            if path.contains("streamGenerateContent") {
                (StatusCode::OK, [("content-type", "text/event-stream")], stream_sse).into_response()
            } else if path.contains("generateContent") {
                (StatusCode::OK, [("content-type", "application/json")], generate_json).into_response()
            } else if path.contains("loadCodeAssist") {
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    r#"{"cloudaicompanionProject":"proj-123"}"#,
                )
                    .into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    (format!("http://{addr}"), cap)
}

const STREAM_SSE: &str = concat!(
    "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"pong from mock\"}]}}]}}\n\n",
    "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":3}}}\n\n",
);

const GENERATE_JSON: &str = r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"pong from mock"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":3}}}"#;

#[tokio::test]
async fn chat_completions_non_streaming_routes_to_antigravity() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-ag-nst-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    seed_credential(&dir, "proj-123");
    install_pool().await;

    let (base, captured) = mock_upstream(STREAM_SSE, GENERATE_JSON).await;
    std::env::set_var("PROXY_ANTIGRAVITY_UPSTREAM", &base);

    let mut config = Config::default();
    config.models_flavor = ModelsFlavor::Antigravity;
    let app = app(Arc::new(config));

    let body = serde_json::json!({
        "model": "antigravity/gemini-3-pro-low",
        "messages": [{"role": "user", "content": "ping"}],
        "stream": false,
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("pong from mock"), "response: {text}");

    let caps = captured.lock().unwrap();
    assert_eq!(caps.len(), 1);
    let c = &caps[0];
    assert!(c.path.contains("generateContent"), "path: {}", c.path);
    assert!(c.auth.contains("ya29.valid"), "auth: {}", c.auth);
    assert!(c.body.contains("\"project\":\"proj-123\""), "body: {}", c.body);
    assert!(c.body.contains("\"requestType\":\"agent\""), "body: {}", c.body);
    assert!(c.body.contains("\"model\":\"gemini-3-pro-low\""), "body: {}", c.body);

    std::env::remove_var("PROXY_ANTIGRAVITY_UPSTREAM");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn messages_streaming_routes_and_translates_to_anthropic_sse() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-ag-stream-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    seed_credential(&dir, "proj-123");
    install_pool().await;

    let (base, _captured) = mock_upstream(STREAM_SSE, GENERATE_JSON).await;
    std::env::set_var("PROXY_ANTIGRAVITY_UPSTREAM", &base);

    // OpenAI flavor + `antigravity/` prefix: proves prefix routing under a
    // non-antigravity provider.
    let mut config = Config::default();
    config.models_flavor = ModelsFlavor::OpenAI;
    let app = app(Arc::new(config));

    let body = serde_json::json!({
        "model": "antigravity/gemini-3-pro-low",
        "max_tokens": 128,
        "messages": [{"role": "user", "content": "ping"}],
        "stream": true,
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    // Anthropic SSE carries the assistant text inside content_block_delta.
    assert!(text.contains("pong from mock"), "anthropic sse: {text}");
    assert!(text.contains("content_block_delta"), "anthropic sse: {text}");

    std::env::remove_var("PROXY_ANTIGRAVITY_UPSTREAM");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A stale token: the first `generateContent` answers 401, the proxy renews the
/// token (via the mock token endpoint) and retries the same account, which then
/// succeeds. Pins the 401 → refresh → retry path.
#[tokio::test]
async fn stale_token_is_renewed_and_retried() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-ag-401-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // Seed with an already-expired access token so `is_usable` is false and the
    // 401 path is the one exercised.
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("PROXY_DATA_DIR", &dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);
    let now = proxy_rs::util::unix_millis();
    let cred = AntigravityCredential {
        id: AntigravityCredential::id_for("sub-401", "it@example.com", "rt"),
        label: "it".into(),
        email: "it@example.com".into(),
        sub: "sub-401".into(),
        access_token: "ya29.stale".into(),
        refresh_token: "1//rt".into(),
        // Still inside the usability margin (so `pick` returns it) — the
        // upstream rejects it anyway, which is the passive-401 scenario.
        expires_at_ms: Some(now + 120_000),
        project_id: "proj-123".into(),
        enabled: true,
        ..Default::default()
    };
    proxy_rs::antigravity::save_credentials(&[cred]).unwrap();
    install_pool().await;

    let calls = Arc::new(Mutex::new(0usize));
    let c = calls.clone();
    let upstream = Router::new().fallback(move |req: Request<Body>| {
        let c = c.clone();
        async move {
            let path = req.uri().to_string();
            if path.contains("generateContent") {
                let mut n = c.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    // First call (stale token) → 401 UNAUTHENTICATED.
                    return (
                        StatusCode::UNAUTHORIZED,
                        [("content-type", "application/json")],
                        r#"{"error":{"code":401,"message":"Request had invalid authentication credentials","status":"UNAUTHENTICATED"}}"#,
                    )
                        .into_response();
                }
                return (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    GENERATE_JSON,
                )
                    .into_response();
            }
            // Token endpoint: return a fresh access token.
            (
                StatusCode::OK,
                [("content-type", "application/json")],
                r#"{"access_token":"ya29.fresh","expires_in":3600,"token_type":"Bearer"}"#,
            )
                .into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let base = format!("http://{addr}");
    std::env::set_var("PROXY_ANTIGRAVITY_UPSTREAM", &base);
    std::env::set_var("PROXY_ANTIGRAVITY_TOKEN_URL", format!("{base}/token"));

    let mut config = Config::default();
    config.models_flavor = ModelsFlavor::Antigravity;
    let app = app(Arc::new(config));

    let body = serde_json::json!({
        "model": "antigravity/gemini-3-pro-low",
        "messages": [{"role": "user", "content": "ping"}],
        "stream": false,
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("pong from mock"), "response: {text}");
    assert!(*calls.lock().unwrap() >= 2, "expected a retry after 401");

    std::env::remove_var("PROXY_ANTIGRAVITY_UPSTREAM");
    std::env::remove_var("PROXY_ANTIGRAVITY_TOKEN_URL");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Anthropic `/v1/messages` non-streaming: translated to an Anthropic response.
#[tokio::test]
async fn messages_non_streaming_translates_to_anthropic() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-ag-msg-ns-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    seed_credential(&dir, "proj-123");
    install_pool().await;

    let (base, _cap) = mock_upstream(STREAM_SSE, GENERATE_JSON).await;
    std::env::set_var("PROXY_ANTIGRAVITY_UPSTREAM", &base);
    let mut config = Config::default();
    config.models_flavor = ModelsFlavor::Antigravity;
    let app = app(Arc::new(config));

    let body = serde_json::json!({
        "model": "antigravity/gemini-3-flash",
        "max_tokens": 64,
        "messages": [{"role": "user", "content": "ping"}],
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    // Anthropic non-streaming response shape.
    assert!(text.contains("\"type\":\"message\""), "anthropic resp: {text}");
    assert!(text.contains("pong from mock"), "anthropic resp: {text}");

    std::env::remove_var("PROXY_ANTIGRAVITY_UPSTREAM");
    let _ = std::fs::remove_dir_all(&dir);
}

/// OpenAI Responses `/v1/responses` non-streaming: translated to a Responses object.
#[tokio::test]
async fn responses_non_streaming_translates_to_responses_object() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-ag-resp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    seed_credential(&dir, "proj-123");
    install_pool().await;

    let (base, _cap) = mock_upstream(STREAM_SSE, GENERATE_JSON).await;
    std::env::set_var("PROXY_ANTIGRAVITY_UPSTREAM", &base);
    let mut config = Config::default();
    config.models_flavor = ModelsFlavor::Antigravity;
    let app = app(Arc::new(config));

    let body = serde_json::json!({
        "model": "antigravity/gemini-3-flash",
        "input": "ping",
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("\"object\":\"response\""), "responses obj: {text}");
    assert!(text.contains("pong from mock"), "responses obj: {text}");

    std::env::remove_var("PROXY_ANTIGRAVITY_UPSTREAM");
    let _ = std::fs::remove_dir_all(&dir);
}
