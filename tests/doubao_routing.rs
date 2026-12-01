//! End-to-end: a `/v1/chat/completions` request routes through the Doubao
//! bridge to the (mock) Doubao SSE upstream and returns its answer text.
//!
//! This pins the wiring the unit tests cannot: the `ModelsFlavor::Doubao`
//! branch inside `forward_request`, the query/cookie/body the bridge sends, and
//! the SSE→text→OpenAI-response aggregation served back through the handler.

use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::post,
    Router,
};
use proxy_rs::{
    channels::{DoubaoCookie, DoubaoCredential},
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

/// Capture what the mock upstream received.
#[derive(Default)]
struct Captured {
    uri: String,
    cookie: String,
    body: String,
}

#[tokio::test]
async fn chat_completions_routes_to_doubao_and_returns_text() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // Isolated data dir + a seeded Doubao credential.
    let dir = std::env::temp_dir().join(format!("proxy-rs-doubao-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("PROXY_DATA_DIR", &dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);
    let cred = DoubaoCredential {
        id: DoubaoCredential::id_for("uid-it"),
        label: "it".into(),
        ms_token: "ms".into(),
        cookies: vec![
            DoubaoCookie { name: "sessionid".into(), value: "sess".into(), domain: ".doubao.com".into() },
            DoubaoCookie { name: "s_v_web_id".into(), value: "fp123".into(), domain: "www.doubao.com".into() },
        ],
        uid: "uid-it".into(),
        web_id: "web-it".into(),
        nickname: "n".into(),
        sec_user_id: String::new(),
        enabled: true,
        cooldown_until_ms: None,
        last_error: String::new(),
        created_at_ms: 0,
        quota_remaining: None,
        quota_total: None,
        last_checkin_date: String::new(),
    };
    proxy_rs::channels::save_doubao_credentials(std::slice::from_ref(&cred)).unwrap();

    // Mock Doubao upstream that streams a STREAM_MSG_NOTIFY answer.
    let captured = Arc::new(Mutex::new(Captured::default()));
    let cap = captured.clone();
    let upstream = Router::new().route(
        "/chat/completion",
        post(move |req: Request<Body>| {
            let cap = cap.clone();
            async move {
                let uri = req.uri().to_string();
                let cookie = req
                    .headers()
                    .get("cookie")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                let bytes = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
                *cap.lock().unwrap() = Captured {
                    uri,
                    cookie,
                    body: String::from_utf8_lossy(&bytes).to_string(),
                };
                let sse = "id: 1\nevent: STREAM_MSG_NOTIFY\ndata: {\"content\":{\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"pong from mock\"}}}]}}\n\n";
                (
                    StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    sse,
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    std::env::set_var("PROXY_DOUBAO_UPSTREAM", format!("http://{addr}"));

    // Build the router with the Doubao flavor.
    let mut config = Config::default();
    config.models_flavor = ModelsFlavor::Doubao;
    let config = Arc::new(config);
    let service = ServiceController::new(false);
    service.mark_running();
    let app = build_app_router(
        service,
        Arc::new(LogBuffer::new(200)),
        config,
        reqwest::Client::new(),
        StatsDb::in_memory().unwrap(),
        metrics::install(),
        Arc::new(CredentialPool::empty()),
        Arc::new(proxy_rs::client_accounts::ClientAuthState::disabled()),
    );

    let body = serde_json::json!({
        "model": "Doubao-Seed-2.1-Turbo",
        "messages": [{"role": "user", "content": "hi"}],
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

    // The bridge sent device_id / web_id in the query and the cookies.
    let cap = captured.lock().unwrap();
    assert!(cap.uri.contains("device_id=uid-it"), "uri: {}", cap.uri);
    assert!(cap.uri.contains("web_id=web-it"), "uri: {}", cap.uri);
    assert!(cap.cookie.contains("sessionid=sess"), "cookie: {}", cap.cookie);
    assert!(cap.body.contains("content_block"), "body: {}", cap.body);

    std::env::remove_var("PROXY_DOUBAO_UPSTREAM");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Even when the gateway's active provider is NOT Doubao, a `doubao/<model>`
/// model id must route to the Doubao bridge (that is what lets Doubao models
/// coexist with WorkBuddy). The prefix is stripped before mapping to the
/// upstream `model_item_key`.
#[tokio::test]
async fn doubao_prefixed_model_routes_under_a_non_doubao_provider() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-doubao-prefix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("PROXY_DATA_DIR", &dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);
    let cred = DoubaoCredential {
        id: DoubaoCredential::id_for("uid-prefix"),
        label: "it".into(),
        ms_token: "ms".into(),
        cookies: vec![DoubaoCookie { name: "sessionid".into(), value: "sess".into(), domain: ".doubao.com".into() }],
        uid: "uid-prefix".into(),
        web_id: "web-prefix".into(),
        nickname: "n".into(),
        sec_user_id: String::new(),
        enabled: true,
        cooldown_until_ms: None,
        last_error: String::new(),
        created_at_ms: 0,
        quota_remaining: None,
        quota_total: None,
        last_checkin_date: String::new(),
    };
    proxy_rs::channels::save_doubao_credentials(std::slice::from_ref(&cred)).unwrap();

    let captured = Arc::new(Mutex::new(String::new()));
    let cap = captured.clone();
    let upstream = Router::new().route(
        "/chat/completion",
        post(move |req: Request<Body>| {
            let cap = cap.clone();
            async move {
                let bytes = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
                *cap.lock().unwrap() = String::from_utf8_lossy(&bytes).to_string();
                let sse = "id: 1\nevent: STREAM_MSG_NOTIFY\ndata: {\"content\":{\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"ok\"}}}]}}\n\n";
                (StatusCode::OK, [("content-type", "text/event-stream")], sse)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    std::env::set_var("PROXY_DOUBAO_UPSTREAM", format!("http://{addr}"));

    // Provider is NOT doubao; the prefix alone must route.
    let mut config = Config::default();
    config.models_flavor = ModelsFlavor::OpenAI;
    let config = Arc::new(config);
    let service = ServiceController::new(false);
    service.mark_running();
    let app = build_app_router(
        service,
        Arc::new(LogBuffer::new(200)),
        config,
        reqwest::Client::new(),
        StatsDb::in_memory().unwrap(),
        metrics::install(),
        Arc::new(CredentialPool::empty()),
        Arc::new(proxy_rs::client_accounts::ClientAuthState::disabled()),
    );

    let body = serde_json::json!({
        "model": "doubao/seed-lite-7b",
        "messages": [{"role": "user", "content": "hi"}],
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
    let cap = captured.lock().unwrap();
    // The upstream `model_item_key` is the bare key, not the prefixed id.
    assert!(cap.contains("\"model_item_key\":\"seed-lite-7b\""), "body: {cap}");

    std::env::remove_var("PROXY_DOUBAO_UPSTREAM");
    let _ = std::fs::remove_dir_all(&dir);
}
