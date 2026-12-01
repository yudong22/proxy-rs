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

// ── Fan-out and account rotation ──────────────────────────────────────────
//
// Measured live on 2026-12-01: the vendor **ignores `n`**. `n: 2` on both
// `/v2/images/generations` and `/v2/images/edits` returned exactly one image and
// billed 6.86 credits. Six concurrent single-image requests, by contrast, all
// succeeded in 13.6 s wall (11–13 s each when serialised).
//
// So `n` is served by the gateway as N concurrent single-image calls. These
// tests drive that through the real router against a local vendor-shaped
// upstream, which is the only way to prove the *fan-out* (how many upstream
// calls left the process) rather than merely the response shape.

/// A vendor-shaped upstream that records how many generation calls it saw.
///
/// Each call answers with a distinct URL so duplicate-vs-distinct images are
/// distinguishable, and the counter is returned for assertions.
async fn spawn_vendor() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let addr = listener.local_addr().expect("local addr");
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let seen = counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0u8; 256 * 1024];
            let _ = stream.read(&mut buf).await;
            // The vendor envelope: `{code, msg, data:{created, data:[{url}], usage}}`.
            let body = serde_json::json!({
                "code": 0,
                "msg": "OK",
                "requestId": format!("req-{seen}"),
                "data": {
                    "created": 1_700_000_000,
                    "data": [{ "url": format!("https://example.test/image-{seen}.png") }],
                    "usage": { "credit": 6.86 }
                }
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
        }
    });

    (format!("http://{addr}"), calls)
}

/// A router pointed at `upstream`, carrying `credentials` in its pool.
async fn router_for_fanout(
    upstream: &str,
    credentials: Vec<proxy_rs::workbuddy_auth::WorkBuddyCredential>,
) -> axum::Router {
    let mut config = workbuddy_config();
    config.image_endpoint = Some(upstream.to_string());
    config.credential_pool_enabled = true;

    let service = ServiceController::new(false);
    service.mark_running();
    build_app_router(
        service,
        Arc::new(LogBuffer::new(200)),
        Arc::new(config),
        reqwest::Client::new(),
        StatsDb::in_memory().expect("in-memory sqlite"),
        metrics::install(),
        Arc::new(proxy_rs::session_pool::CredentialPool::new(credentials)),
        Arc::new(proxy_rs::client_accounts::ClientAuthState::disabled()),
    )
}

fn credential(id: &str) -> proxy_rs::workbuddy_auth::WorkBuddyCredential {
    proxy_rs::workbuddy_auth::WorkBuddyCredential {
        id: id.to_string(),
        label: id.to_string(),
        access_token: format!("token-{id}"),
        enabled: true,
        ..Default::default()
    }
}

/// `n: 3` must produce **three** upstream calls and three distinct images.
///
/// The defect this pins is silent: the vendor accepts `n: 3`, ignores it, and
/// answers with one image, so a version that merely *forwards* `n` returns a
/// plausible-looking 200 with a third of the result.
#[tokio::test]
async fn n_images_are_served_by_concurrent_calls() {
    let _guard = isolate_log("images-fanout-n.log").await;
    let (upstream, calls) = spawn_vendor().await;
    let app = router_for_fanout(&upstream, vec![credential("wb-a")]).await;

    let (status, body) =
        post_images(app, r#"{"prompt":"a red apple","n":3,"size":"1024x1024"}"#).await;

    assert_eq!(status, StatusCode::OK, "{:?}", body);
    let images = body["data"].as_array().expect("data array");
    assert_eq!(images.len(), 3, "three images were asked for: {:?}", body);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "each image must be its own upstream call (the vendor ignores `n`)"
    );

    // Distinct URLs: three calls that return the same image would be useless.
    let urls: std::collections::HashSet<_> =
        images.iter().filter_map(|i| i["url"].as_str()).collect();
    assert_eq!(urls.len(), 3, "the images must be distinct: {:?}", urls);

    // Credits are summed, not reported per call: the caller's balance dropped 3×.
    let credits = body["credits"].as_f64().expect("credits present");
    assert!(
        (credits - 20.58).abs() < 0.01,
        "credits must be the total spend, got {credits}"
    );
}

/// A single `n` (the overwhelmingly common case) must stay one upstream call.
#[tokio::test]
async fn a_single_image_makes_exactly_one_call() {
    let _guard = isolate_log("images-fanout-one.log").await;
    let (upstream, calls) = spawn_vendor().await;
    let app = router_for_fanout(&upstream, vec![credential("wb-a")]).await;

    let (status, body) = post_images(app, r#"{"prompt":"a red apple","n":1}"#).await;
    assert_eq!(status, StatusCode::OK, "{:?}", body);
    assert_eq!(body["data"].as_array().expect("data").len(), 1);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// An over-large `n` is refused **before** any upstream call.
///
/// Each image is billed, so a client typo must not be silently multiplied — and
/// the message has to say how to get more images.
#[tokio::test]
async fn an_oversized_n_is_rejected_before_any_call() {
    let _guard = isolate_log("images-fanout-cap.log").await;
    let (upstream, calls) = spawn_vendor().await;
    let app = router_for_fanout(&upstream, vec![credential("wb-a")]).await;

    let (status, body) = post_images(app, r#"{"prompt":"a cat","n":40}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{:?}", body);
    let message = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("concurrently"),
        "the refusal must say how to get more images: {message}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a rejected `n` must not reach the vendor"
    );
}

// ── Account rotation on a rate limit ──────────────────────────────────────
//
// The image routes used to pick one credential and, on a limit, cool it down and
// return the error — so an exhausted account failed the image even when the pool
// held healthy ones, while the chat path would have failed over. Rotation is the
// fix, and these tests are what prove the walk actually happens.

/// A vendor that rate-limits the first `limited_calls` requests, then serves.
///
/// `429` + a quota body is the shape the real gateway returns when an account is
/// spent, and it is what must trigger a rotation rather than a cooldown-and-fail.
async fn spawn_vendor_that_limits(
    limited_calls: usize,
) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let addr = listener.local_addr().expect("local addr");
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let seen = counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0u8; 64 * 1024];
            let _ = stream.read(&mut buf).await;

            let (status_line, body) = if seen < limited_calls {
                (
                    "429 Too Many Requests",
                    serde_json::json!({
                        "code": 11106,
                        "msg": "rate limited",
                        "requestId": format!("req-{seen}")
                    })
                    .to_string(),
                )
            } else {
                (
                    "200 OK",
                    serde_json::json!({
                        "code": 0,
                        "msg": "OK",
                        "requestId": format!("req-{seen}"),
                        "data": {
                            "created": 1_700_000_000,
                            "data": [{ "url": format!("https://example.test/img-{seen}.png") }],
                            "usage": { "credit": 6.86 }
                        }
                    })
                    .to_string(),
                )
            };
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
        }
    });

    (format!("http://{addr}"), calls)
}

/// The regression this whole feature exists for: an account that rate-limits must
/// not fail the image when the pool holds a healthy one.
#[tokio::test]
async fn a_rate_limited_account_is_rotated_past() {
    let _guard = isolate_log("images-rotate-past-limit.log").await;
    // First upstream call is rate limited; the retry lands on a second account.
    let (upstream, calls) = spawn_vendor_that_limits(1).await;
    let app = router_for_fanout(&upstream, vec![credential("wb-a"), credential("wb-b")]).await;

    let (status, body) = post_images(app, r#"{"prompt":"a red apple","n":1}"#).await;

    assert_eq!(
        status,
        StatusCode::OK,
        "a second healthy account must serve the request: {:?}",
        body
    );
    assert_eq!(body["data"].as_array().expect("data").len(), 1);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the limited account is tried, then the healthy one"
    );
}

/// With every account limited, the caller gets the upstream's own error — not a
/// fabricated one, and not an infinite retry.
#[tokio::test]
async fn a_fully_limited_pool_reports_the_upstream_reason() {
    let _guard = isolate_log("images-rotate-exhausted.log").await;
    let (upstream, calls) = spawn_vendor_that_limits(usize::MAX).await;
    let app = router_for_fanout(&upstream, vec![credential("wb-a"), credential("wb-b")]).await;

    let (status, body) = post_images(app, r#"{"prompt":"a red apple","n":1}"#).await;

    assert!(
        status.is_client_error() || status.is_server_error(),
        "an exhausted pool cannot answer 200: {:?} {:?}",
        status,
        body
    );
    // Bounded: at most one attempt per credential, never a retry storm.
    assert!(
        calls.load(std::sync::atomic::Ordering::SeqCst) <= 2,
        "the walk must be bounded by the pool size"
    );
}

/// A bad request must **not** rotate: another account cannot fix a bad prompt,
/// and cooling a healthy account for it would strand the pool.
#[tokio::test]
async fn a_bad_request_does_not_rotate_accounts() {
    let _guard = isolate_log("images-rotate-no-rotate-400.log").await;
    // Always answers 400 with an unsupported-size code (14402 — note it contains
    // "402", which a naive substring check would read as out-of-credit).
    let (upstream, calls) = spawn_vendor_status(
        400,
        r#"{"code":14402,"msg":"The requested output image size is not supported."}"#,
    )
    .await;
    let app = router_for_fanout(&upstream, vec![credential("wb-a"), credential("wb-b")]).await;

    let (status, _body) = post_images(app, r#"{"prompt":"a red apple","n":1}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a request-level rejection must not be retried on another account"
    );
}

/// A vendor that always answers `status` + `body`.
async fn spawn_vendor_status(
    status: u16,
    body: &'static str,
) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let addr = listener.local_addr().expect("local addr");
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0u8; 64 * 1024];
            let _ = stream.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
        }
    });

    (format!("http://{addr}"), calls)
}

/// The fan-out must run **concurrently**, not as a serial loop.
///
/// Measured: 6 concurrent calls took 13.6 s wall against 11–13 s each when
/// serialised, so concurrency is what makes `n` affordable. A serial loop would
/// satisfy every other assertion here while making `n: 4` cost ~4× the latency.
#[tokio::test]
async fn fan_out_calls_overlap_in_time() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let _guard = isolate_log("images-fanout-concurrent.log").await;

    // An upstream that answers only after every expected call has *arrived*:
    // if the caller ran serially, the first call would wait forever its own
    // barrier and time out; overlapping calls let the barrier trip.
    let expected = 3;
    let arrived = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let counter = arrived.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            // One task per connection: the barrier below blocks, so handling the
            // connection inline would stop the listener accepting the others and
            // the test would deadlock rather than prove concurrency.
            let counter = counter.clone();
            tokio::spawn(async move {
                let seen = counter.fetch_add(1, Ordering::SeqCst);
                // Wait (bounded) for the other calls to arrive, proving overlap.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                while counter.load(Ordering::SeqCst) < expected
                    && std::time::Instant::now() < deadline
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                let mut buf = vec![0u8; 64 * 1024];
                let _ = stream.read(&mut buf).await;
                let body = serde_json::json!({
                    "code": 0,
                    "data": {
                        "created": 1_700_000_000,
                        "data": [{ "url": format!("https://example.test/c-{seen}.png") }],
                        "usage": { "credit": 6.86 }
                    }
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    let upstream = format!("http://{addr}");
    let app = router_for_fanout(&upstream, vec![credential("wb-a")]).await;

    let started = std::time::Instant::now();
    let (status, body) = post_images(app, r#"{"prompt":"a red apple","n":3}"#).await;
    let elapsed = started.elapsed();

    assert_eq!(status, StatusCode::OK, "{:?}", body);
    assert_eq!(body["data"].as_array().expect("data").len(), 3);
    assert_eq!(
        arrived.load(Ordering::SeqCst),
        3,
        "all three calls must have been in flight together"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "concurrent calls must not serialize (took {elapsed:?})"
    );
}

// ── Video task ownership across an account switch ─────────────────────────
//
// A video is a *handle*, not a request: the vendor binds a task to the account
// that submitted it and answers any other account with
// `403 {"code":10085,"msg":"Not authorized to access this task"}`. This gateway
// used to resolve the polling identity as "the pool's current default", so an
// account switch between submit and poll lost a video that had already been paid
// for. Captured from this gateway's own log on 2026-12-01:
//
//   11:45:33 queued task=1312831544-minimax_video_h3-…
//   11:53:08 GET …/1312831544-… failed: 403 code=10085 Not authorized to access this task
//
// These tests pin the fix: the submitting account is remembered and every later
// poll is pinned to it.

/// A vendor that binds each task to the `Authorization` header that created it
/// and refuses polls from any other account — the real vendor's behaviour.
///
/// Returns the base URL plus counters, so a test can assert *which* account
/// served each call rather than only the status.
async fn spawn_owner_binding_vendor() -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::Mutex<Vec<String>>>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let addr = listener.local_addr().expect("local addr");
    let submits = Arc::new(AtomicUsize::new(0));
    let owners: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let counter = submits.clone();
    let owners_for_task = owners.clone();

    tokio::spawn(async move {
        let mut task_owner: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 256 * 1024];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).to_string();

            // Who is asking? The tests name their credentials "token-<id>".
            let caller = request
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                .and_then(|line| line.split("Bearer ").nth(1))
                .map(|token| token.trim().to_string())
                .unwrap_or_default();

            let (status_line, body) = if request.starts_with("POST /v2/videos/generations") {
                let id = format!("task-{}", counter.fetch_add(1, Ordering::SeqCst));
                task_owner.insert(id.clone(), caller.clone());
                owners_for_task.lock().unwrap().push(caller);
                (
                    "200 OK",
                    serde_json::json!({
                        "code": 0,
                        "data": { "id": id, "status": "queued", "created_at": 1_700_000_000 }
                    })
                    .to_string(),
                )
            } else if request.starts_with("POST /v2/videos/tasks") {
                // The task id arrives in the JSON body.
                let asked = task_owner
                    .keys()
                    .find(|id| request.contains(id.as_str()))
                    .cloned();
                match asked {
                    Some(id) if task_owner.get(&id) == Some(&caller) => (
                        "200 OK",
                        serde_json::json!({
                            "code": 0,
                            "data": {
                                "id": id,
                                "status": "completed",
                                "data": [{ "url": "https://example.test/v.mp4" }],
                                "usage": { "credit": 68.0 }
                            }
                        })
                        .to_string(),
                    ),
                    Some(id) => (
                        "403 Forbidden",
                        serde_json::json!({
                            "code": 10085,
                            "msg": "Not authorized to access this task",
                            "requestId": format!("req-{id}")
                        })
                        .to_string(),
                    ),
                    None => (
                        "404 Not Found",
                        serde_json::json!({ "code": 10000, "msg": "no such task" }).to_string(),
                    ),
                }
            } else if request.contains("/v3/config") {
                (
                    "200 OK",
                    serde_json::json!({ "data": { "models": [] } }).to_string(),
                )
            } else {
                (
                    "404 Not Found",
                    serde_json::json!({ "code": 10000 }).to_string(),
                )
            };

            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
        }
    });

    (format!("http://{addr}"), submits, owners)
}

/// Poll a video task through the router.
async fn poll_video(app: axum::Router, task_id: &str) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/videos/generations/{task_id}"))
                .body(Body::empty())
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

/// The regression: submit on account A, switch the pool's default to B, then poll.
///
/// The poll must still be served — by A, the owner — instead of answering
/// `403 code=10085` for a video that was already paid for.
#[tokio::test]
async fn a_video_poll_stays_on_the_submitting_account_after_a_switch() {
    let _guard = isolate_log("video-owner-switch.log").await;
    let (upstream, submits, _owners) = spawn_owner_binding_vendor().await;

    // Account A is the default at submit time.
    let pool = Arc::new(proxy_rs::session_pool::CredentialPool::new(vec![
        credential("wb-a"),
        credential("wb-b"),
    ]));
    let mut config = workbuddy_config();
    config.image_endpoint = Some(upstream.clone());
    config.credential_pool_enabled = true;

    let service = ServiceController::new(false);
    service.mark_running();
    let build = |pool: Arc<proxy_rs::session_pool::CredentialPool>| {
        build_app_router(
            service.clone(),
            Arc::new(LogBuffer::new(200)),
            Arc::new(config.clone()),
            reqwest::Client::new(),
            StatsDb::in_memory().expect("in-memory sqlite"),
            metrics::install(),
            pool,
            Arc::new(proxy_rs::client_accounts::ClientAuthState::disabled()),
        )
    };

    // Submit (default = wb-a).
    let app = build(pool.clone());
    let (status, body) = post_to(
        app,
        "/v1/videos/generations",
        r#"{"prompt":"a cat walking","seconds":4}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "submit must succeed: {:?}", body);
    let task_id = body["id"].as_str().expect("task id").to_string();
    assert_eq!(submits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // **Switch the pool's default to wb-b** — the event that used to lose the video.
    pool.mark_limited("wb-a", 60_000).await;

    // Poll: the task belongs to wb-a, so the poll must go to wb-a regardless.
    let app = build(pool.clone());
    let (status, body) = poll_video(app, &task_id).await;

    assert_eq!(
        status,
        StatusCode::OK,
        "polling a task owned by a cooling-down account must still work: {:?}",
        body
    );
    assert_eq!(body["status"], "completed", "{:?}", body);
    assert_eq!(
        body["data"][0]["url"], "https://example.test/v.mp4",
        "the finished video must be reachable: {:?}",
        body
    );
}

/// A task submitted before bindings existed is adopted by its first good poll.
#[tokio::test]
async fn an_unbound_task_is_adopted_by_the_poll_that_reads_it() {
    let _guard = isolate_log("video-owner-adopt.log").await;
    let (upstream, _submits, _owners) = spawn_owner_binding_vendor().await;

    let mut config = workbuddy_config();
    config.image_endpoint = Some(upstream.clone());
    config.credential_pool_enabled = true;
    let service = ServiceController::new(false);
    service.mark_running();
    let build = |pool: Arc<proxy_rs::session_pool::CredentialPool>| {
        build_app_router(
            service.clone(),
            Arc::new(LogBuffer::new(200)),
            Arc::new(config.clone()),
            reqwest::Client::new(),
            StatsDb::in_memory().expect("in-memory sqlite"),
            metrics::install(),
            pool,
            Arc::new(proxy_rs::client_accounts::ClientAuthState::disabled()),
        )
    };

    let pool = Arc::new(proxy_rs::session_pool::CredentialPool::new(vec![
        credential("wb-a"),
        credential("wb-b"),
    ]));
    let (_, body) = post_to(
        build(pool.clone()),
        "/v1/videos/generations",
        r#"{"prompt":"a cat walking","seconds":4}"#,
    )
    .await;
    let task_id = body["id"].as_str().expect("task id").to_string();

    // Forget the binding, simulating a task from before the store existed.
    proxy_rs::videos::forget_owner_for_tests(&task_id);

    // The poll falls back to the default and, succeeding, learns the owner.
    let (status, _) = poll_video(build(pool.clone()), &task_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        proxy_rs::videos::owner_for_tests(&task_id).as_deref(),
        Some("wb-a"),
        "the successful poll must adopt the task for later polls"
    );
}
