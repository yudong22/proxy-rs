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

/// A tool-enabled request must reach the upstream with the JSON tool protocol
/// in its prompt, and the mock's JSON envelope must come back as proper
/// OpenAI `tool_calls` with `finish_reason: "tool_calls"`.
#[tokio::test]
async fn doubao_tool_calls_round_trip_through_the_router() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-doubao-tools-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("PROXY_DATA_DIR", &dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);
    let cred = DoubaoCredential {
        id: DoubaoCredential::id_for("uid-tools"),
        label: "it".into(),
        ms_token: "ms".into(),
        cookies: vec![DoubaoCookie { name: "sessionid".into(), value: "sess".into(), domain: ".doubao.com".into() }],
        uid: "uid-tools".into(),
        web_id: "web-tools".into(),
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
                let envelope = r#"{"type":"tool_calls","tool_calls":[{"name":"get_weather","arguments":"{\"city\":\"北京\"}"}],"content":null}"#;
                let data = serde_json::json!({
                    "patch_op": [{
                        "patch_object": 1,
                        "patch_value": {
                            "content_block": [{
                                "block_type": 10000,
                                "content": {"text_block": {"text": envelope}}
                            }]
                        }
                    }]
                });
                let sse = format!("id: 1\nevent: STREAM_CHUNK\ndata: {}\n\n", data);
                (StatusCode::OK, [("content-type", "text/event-stream")], sse)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    std::env::set_var("PROXY_DOUBAO_UPSTREAM", format!("http://{addr}"));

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
        "messages": [{"role": "user", "content": "北京天气怎么样"}],
        "tools": [{
            "type": "function",
            "function": {
                "name": "get_weather",
                "description": "Get weather",
                "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
            }
        }],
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
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let choice = &json["choices"][0];
    assert_eq!(choice["finish_reason"], "tool_calls");
    assert_eq!(choice["message"]["tool_calls"][0]["function"]["name"], "get_weather");
    assert_eq!(choice["message"]["tool_calls"][0]["function"]["arguments"], r#"{"city":"北京"}"#);

    let sent = captured.lock().unwrap();
    assert!(sent.contains("TOOL CALLING PROTOCOL"), "body: {sent}");
    assert!(sent.contains("get_weather"), "body: {sent}");

    std::env::remove_var("PROXY_DOUBAO_UPSTREAM");
    let _ = std::fs::remove_dir_all(&dir);
}

/// DSH speaks Anthropic `/v1/messages` with `tool_use` blocks. The gateway
/// translates those to OpenAI `tool_calls` before the Doubao bridge sees them,
/// and must translate our envelope back into an Anthropic `tool_use` reply.
#[tokio::test]
async fn dsh_anthropic_tool_use_round_trips_through_doubao() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-doubao-dsh-tools-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("PROXY_DATA_DIR", &dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);
    let cred = DoubaoCredential {
        id: DoubaoCredential::id_for("uid-dsh"),
        label: "it".into(),
        ms_token: "ms".into(),
        cookies: vec![DoubaoCookie { name: "sessionid".into(), value: "sess".into(), domain: ".doubao.com".into() }],
        uid: "uid-dsh".into(),
        web_id: "web-dsh".into(),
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
                let envelope = r#"{"type":"tool_calls","tool_calls":[{"name":"get_weather","arguments":"{\"city\":\"北京\"}"}],"content":null}"#;
                let data = serde_json::json!({
                    "patch_op": [{
                        "patch_object": 1,
                        "patch_value": {
                            "content_block": [{
                                "block_type": 10000,
                                "content": {"text_block": {"text": envelope}}
                            }]
                        }
                    }]
                });
                let sse = format!("id: 1\nevent: STREAM_CHUNK\ndata: {}\n\n", data);
                (StatusCode::OK, [("content-type", "text/event-stream")], sse)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    std::env::set_var("PROXY_DOUBAO_UPSTREAM", format!("http://{addr}"));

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

    // Anthropic request: tool_use in the assistant history, a tool_result, and
    // a tool declaration. This is what DSH/Claude Code actually sends.
    let body = serde_json::json!({
        "model": "Doubao-Seed-2.1-Turbo",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": "北京天气怎么样"},
            {"role": "assistant", "content": [
                {"type": "text", "text": "我查一下"},
                {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "北京"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "晴 25°C"}
            ]}
        ],
        "tools": [{
            "name": "get_weather",
            "description": "Get weather",
            "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}
        }],
        "stream": false,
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
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["stop_reason"], "tool_use");
    let block = &json["content"][0];
    assert_eq!(block["type"], "tool_use");
    assert_eq!(block["name"], "get_weather");
    assert_eq!(block["input"]["city"], "北京");

    // The upstream prompt carried both the tool protocol and the tool history.
    let sent = captured.lock().unwrap();
    assert!(sent.contains("TOOL CALLING PROTOCOL"), "body: {sent}");
    assert!(sent.contains("tool_result"), "body: {sent}");

    std::env::remove_var("PROXY_DOUBAO_UPSTREAM");
    let _ = std::fs::remove_dir_all(&dir);
}
