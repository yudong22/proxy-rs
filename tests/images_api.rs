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

/// POST `body` to an arbitrary route, returning `(status, parsed JSON)`.
async fn post_to(app: axum::Router, uri: &str, body: &str) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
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
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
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
    let (status, body) =
        post_images(test_router(workbuddy_config()), r#"{"prompt":"a cat"}"#).await;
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

// ── Image edits ───────────────────────────────────────────────────────────

#[tokio::test]
async fn edit_without_a_source_image_is_a_400() {
    let _guard = isolate_log("images-edit-no-source.log").await;
    let (status, body) = post_to(
        test_router(workbuddy_config()),
        "/v1/images/edits",
        r#"{"prompt":"make it night"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", body);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("image"),
        "{:?}",
        body
    );
}

#[tokio::test]
async fn edit_rejects_more_than_three_source_images() {
    let _guard = isolate_log("images-edit-too-many.log").await;
    let images: Vec<String> = (0..4)
        .map(|i| format!("data:image/png;base64,AAA{}", i))
        .collect();
    let body = serde_json::json!({ "prompt": "x", "image": images }).to_string();
    let (status, json) = post_to(test_router(workbuddy_config()), "/v1/images/edits", &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", json);
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("3"),
        "{:?}",
        json
    );
}

#[tokio::test]
async fn edit_accepts_a_bare_string_image() {
    // OpenAI sends one `image` per call; the vendor accepts a list. Both spellings
    // must parse, or half the ecosystem fails validation.
    let _guard = isolate_log("images-edit-string-image.log").await;
    let body = serde_json::json!({
        "prompt": "make it night",
        "image": "data:image/png;base64,AAAA"
    })
    .to_string();
    let (status, _) = post_to(test_router(workbuddy_config()), "/v1/images/edits", &body).await;
    // Reaching the credential check (401) proves validation passed.
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

// ── Video ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn text_to_video_requires_a_prompt() {
    let _guard = isolate_log("video-empty-prompt.log").await;
    let (status, body) = post_to(
        test_router(workbuddy_config()),
        "/v1/videos/generations",
        r#"{"prompt":"   "}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", body);
}

#[tokio::test]
async fn image_to_video_requires_visual_material() {
    let _guard = isolate_log("video-i2v-no-image.log").await;
    let (status, body) = post_to(
        test_router(workbuddy_config()),
        "/v1/videos/image-to-video",
        r#"{"prompt":"make it move"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", body);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("image"),
        "{:?}",
        body
    );
}

#[tokio::test]
async fn image_to_video_accepts_a_promptless_request_with_a_frame() {
    let _guard = isolate_log("video-i2v-frame-only.log").await;
    let (status, _) = post_to(
        test_router(workbuddy_config()),
        "/v1/videos/image-to-video",
        r#"{"image":"https://example.com/a.png"}"#,
    )
    .await;
    // 401 = validation passed and it stopped at the credential check.
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn video_task_poll_route_exists() {
    let _guard = isolate_log("video-poll-route.log").await;
    let response = test_router(workbuddy_config())
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/videos/generations/some-task-id")
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    // Not 404: the route is registered. 401 because no credential is available.
    assert_ne!(response.status(), StatusCode::NOT_FOUND);
}

// ── Source-image normalisation ────────────────────────────────────────────
//
// The vendor edit route does not fetch `http(s)` URLs: measured against the live
// upstream on 2026-11-30, the same image behind a reachable public URL answered
// `400 {code:10000, msg:"Create image failed with error: invoke model error"}`
// while its bytes as a `data:` URL answered 200. Forwarding the URL untouched
// therefore turned a valid request into an error naming neither field nor cause.
//
// These tests pin the *decision boundary* the gateway now owns: which source
// images are refused locally (400 with a reason) rather than sent to an upstream
// that can only answer with an opaque failure. They use a credential-less config
// on purpose — the SSRF and format checks run before identity resolution, so a
// 400 here proves the request never left the process.

/// An edit body with the given `image` entry.
fn edit_body(image: &str) -> String {
    serde_json::json!({ "prompt": "改成油画风格", "image": image }).to_string()
}

#[tokio::test]
async fn a_loopback_source_image_is_refused_before_any_fetch() {
    let _guard = isolate_log("images-edit-ssrf-loopback.log").await;
    // Without the guard this would let any local caller probe the gateway's own
    // admin surface through the image route.
    let (status, body) = post_to(
        test_router(workbuddy_config()),
        "/v1/images/edits",
        &edit_body("http://127.0.0.1:3457/admin/ops"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", body);
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("not a public address"),
        "the refusal must say why: {message}"
    );
}

#[tokio::test]
async fn the_cloud_metadata_address_is_refused() {
    let _guard = isolate_log("images-edit-ssrf-metadata.log").await;
    let (status, body) = post_to(
        test_router(workbuddy_config()),
        "/v1/images/edits",
        &edit_body("http://169.254.169.254/latest/meta-data/iam/"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", body);
}

#[tokio::test]
async fn a_private_range_source_image_is_refused() {
    let _guard = isolate_log("images-edit-ssrf-private.log").await;
    for url in [
        "http://192.168.1.10/a.png",
        "http://10.0.0.5/a.png",
        "http://172.16.4.4/a.png",
    ] {
        let (status, body) = post_to(
            test_router(workbuddy_config()),
            "/v1/images/edits",
            &edit_body(url),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}: {:?}", body);
    }
}

#[tokio::test]
async fn a_source_image_that_is_not_an_image_is_refused_with_advice() {
    let _guard = isolate_log("images-edit-not-image.log").await;
    // A data URL declaring a non-image type is the caller's mistake, and the
    // message must name the data URL form so it is actionable.
    let (status, body) = post_to(
        test_router(workbuddy_config()),
        "/v1/images/edits",
        &edit_body("data:text/html;base64,PGh0bWw+"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", body);
    assert_eq!(body["error"]["type"], "invalid_request_error");
}

#[tokio::test]
async fn an_unrecognisable_source_image_names_the_accepted_forms() {
    let _guard = isolate_log("images-edit-unrecognised.log").await;
    let (status, body) = post_to(
        test_router(workbuddy_config()),
        "/v1/images/edits",
        &edit_body("definitely not an image at all"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", body);
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("data URL") && message.contains("http(s) URL"),
        "the refusal must list the accepted forms: {message}"
    );
}
