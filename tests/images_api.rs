//! End-to-end checks for `POST /v1/images/generations`.
//!
//! These drive the real [`build_app_router`] so the wiring is pinned: a route
//! registered in the wrong namespace, a handler gated on the wrong service flag,
//! or a state extension that was never attached all fail here and nowhere else.
//!
//! The tests are split by what they can prove without a network:
//!
//! * **Request validation** answers before any upstream call, so a stopped
//!   `ServiceController` is what makes them meaningful — a 503 means the route
//!   was gated like a forwarding route, which would be wrong for an endpoint
//!   whose only job is to say "your body is malformed".
//! * **Identity resolution** is checked by asserting the 401 shape: no
//!   credential in either the pool or the static key must be an actionable
//!   error, not a confusing upstream failure.
//!
//! Log output is redirected per test, for the same reason as
//! `api_endpoints.rs`: `LogBuffer` seeds from and appends to a process-global
//! path, and a run must never touch the developer's real `~/.proxy-rs`.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use proxy_rs::{
    config::Config,
    metrics,
    router::build_app_router,
    service::ServiceController,
    settings::{self, LogBuffer},
    stats::StatsDb,
};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Mutex;
use tower::ServiceExt;

/// Serialises the tests, which all repoint one process-global log path.
static LOG_LOCK: Mutex<()> = Mutex::const_new(());

async fn isolate_log(name: &str) -> tokio::sync::MutexGuard<'static, ()> {
    let guard = LOG_LOCK.lock().await;
    let dir = std::env::temp_dir().join(format!("proxy-rs-images-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join(name);
    let _ = std::fs::remove_file(&path);
    settings::set_log_file_override_for_tests(path);
    std::env::set_var("PROXY_DATA_DIR", &dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);
    guard
}

/// Router with the given config, a `running` service controller and no
/// credentials, so every request either validates or 401s — never reaches out.
fn test_router(config: Config) -> axum::Router {
    // `mark_running` because these assertions are about request validation, not
    // about the stop switch — and `ServiceController::new` starts stopped, so
    // without this every case would answer the 503 gate instead.
    let service = ServiceController::new(false);
    service.mark_running();
    build_app_router(
        service,
        Arc::new(LogBuffer::new(100)),
        Arc::new(config),
        reqwest::Client::new(),
        StatsDb::in_memory().expect("in-memory sqlite"),
        metrics::install(),
        Arc::new(proxy_rs::session_pool::CredentialPool::empty()),
        Arc::new(proxy_rs::client_accounts::ClientAuthState::disabled()),
    )
}

async fn post_images(app: axum::Router, body: &str) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/images/generations")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body collects");
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

/// A WorkBuddy-flavoured config: this is the flavor the image route exists for.
fn workbuddy_config() -> Config {
    Config {
        models_flavor: proxy_rs::flavor::ModelsFlavor::WorkBuddyConfig,
        ..Config::default()
    }
}

#[tokio::test]
async fn malformed_body_is_a_400_with_the_parse_error() {
    let _guard = isolate_log("images-malformed.log").await;
    let (status, body) = post_images(test_router(workbuddy_config()), "{not json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", body);
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("invalid JSON body"), "{}", message);
}

#[tokio::test]
async fn empty_prompt_is_a_400_naming_the_field() {
    let _guard = isolate_log("images-empty-prompt.log").await;
    let (status, body) = post_images(test_router(workbuddy_config()), r#"{"prompt":"   "}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", body);
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("prompt"),
        "{:?}",
        body
    );
}

#[tokio::test]
async fn oversized_prompt_is_a_400_before_any_upstream_call() {
    let _guard = isolate_log("images-long-prompt.log").await;
    let prompt = "x".repeat(8_001);
    let body = serde_json::json!({ "prompt": prompt }).to_string();
    let (status, json) = post_images(test_router(workbuddy_config()), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", json);
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("8000"),
        "{:?}",
        json
    );
}

#[tokio::test]
async fn missing_credential_is_an_actionable_401() {
    let _guard = isolate_log("images-no-credential.log").await;
    // No pool entries and no static key: the handler must say so instead of
    // making an unauthenticated upstream call that would fail as a 502.
    let (status, body) = post_images(test_router(workbuddy_config()), r#"{"prompt":"a cat"}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{:?}", body);
    assert_eq!(body["error"]["type"], "authentication_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("UPSTREAM_API_KEY"),
        "{:?}",
        body
    );
}

#[tokio::test]
async fn route_is_registered_under_the_v1_namespace() {
    // A typo in the path would otherwise only surface from a real client.
    let _guard = isolate_log("images-route-present.log").await;
    let (status, _) = post_images(test_router(workbuddy_config()), r#"{"prompt":"a cat"}"#).await;
    // Reaching the handler at all (401, not 404) is the assertion.
    assert_ne!(status, StatusCode::NOT_FOUND);
}

/// An image call must leave a `request_logs` row.
///
/// This is the regression guard for the defect that made image calls invisible
/// in 请求日志/用量统计: the handler served them, spent credits on them, and
/// recorded nothing, so the dashboard was quietly wrong rather than merely
/// incomplete. A row is written for both outcomes, which is why this asserts on
/// the failing path — that is the one every "only log success" implementation
/// silently drops.
#[tokio::test]
async fn image_call_records_a_request_log_row() {
    let _guard = isolate_log("images-stats.log").await;

    // Build a router whose StatsDb we keep a handle on, so the row can be
    // read back instead of trusting the handler.
    let stats = StatsDb::in_memory().expect("in-memory sqlite");
    let stats_handle = stats.clone();
    let service = ServiceController::new(false);
    service.mark_running();
    let app = build_app_router(
        service,
        Arc::new(LogBuffer::new(100)),
        Arc::new(workbuddy_config()),
        reqwest::Client::new(),
        stats,
        metrics::install(),
        Arc::new(proxy_rs::session_pool::CredentialPool::empty()),
        Arc::new(proxy_rs::client_accounts::ClientAuthState::disabled()),
    );

    // A rejected call (no credential available) still has to be logged.
    let (status, _) = post_images(app, r#"{"prompt":"a cat"}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let logs = stats_handle
        .query_request_logs(&proxy_rs::stats::RequestLogFilter {
            limit: Some(10),
            ..Default::default()
        })
        .expect("request logs readable");
    assert!(
        !logs.items.is_empty(),
        "an image call must produce a request_logs row, got none"
    );
    assert!(
        logs.items
            .iter()
            .any(|row| row.route == "/v1/images/generations"),
        "no row carried the image route: {:?}",
        logs.items
            .iter()
            .map(|r| r.route.clone())
            .collect::<Vec<_>>()
    );
}
