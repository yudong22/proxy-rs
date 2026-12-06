//! Antigravity account-pool parity: live model discovery and quota refresh use
//! the account's own token/project, persist `quota_remaining`, and are exposed
//! through the admin RPCs the settings UI calls.

use axum::{body::Body, http::{Request, StatusCode}, response::IntoResponse, Router};
use proxy_rs::antigravity::{self as ag, AntigravityCredential};
use std::sync::{Arc, Mutex};

static LOCK: Mutex<()> = Mutex::new(());

fn seed(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::env::set_var("PROXY_DATA_DIR", dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);
    let now = proxy_rs::util::unix_millis();
    ag::save_credentials(&[AntigravityCredential {
        id: "ag-test".into(),
        label: "test".into(),
        email: "t@example.com".into(),
        access_token: "ya29.test".into(),
        refresh_token: "1//rt".into(),
        expires_at_ms: Some(now + 3_600_000),
        project_id: "proj-1".into(),
        enabled: true,
        created_at_ms: now,
        ..Default::default()
    }])
    .unwrap();
}

async fn upstream(body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let router = Router::new().fallback(move |req: Request<Body>| {
        let path = req.uri().path().to_string();
        seen2.lock().unwrap().push(path.clone());
        let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        async move {
            assert!(auth.starts_with("Bearer "), "missing bearer token");
            (StatusCode::OK, [("content-type", "application/json")], body).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn fetch_models_and_quota_go_through_account_pool() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-ag-catalog-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    seed(&dir);

    let (base, seen) = upstream(
        r#"{"models":{"gemini-3-flash":{"displayName":"Gemini 3 Flash","quotaInfo":{"remainingFraction":0.75}},"disabled-model":{"displayName":"Off","disabled":true}},"buckets":[{"modelId":"gemini-3-flash","remainingFraction":0.25,"resetTime":"2026-12-07T00:00:00Z"},{"modelId":"gemini-2.5-flash","remainingFraction":0.5}]}"#,
    )
    .await;
    std::env::set_var("PROXY_ANTIGRAVITY_UPSTREAM", &base);

    let cred = ag::load_credentials().remove(0);
    let client = reqwest::Client::new();

    let models = ag::fetch_models(&client, &cred).await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "disabled-model");
    assert_eq!(models[1].remaining_fraction, Some(0.75));

    let buckets = ag::fetch_quota(&client, &cred).await.unwrap();
    assert_eq!(buckets.len(), 2);
    assert_eq!(buckets[0].reset_time.as_deref(), Some("2026-12-07T00:00:00Z"));

    let mut cred2 = cred.clone();
    let fraction = ag::catalog::refresh_quota(&client, &mut cred2).await.unwrap();
    assert_eq!(fraction, 0.25);
    let stored = ag::load_credentials().remove(0);
    assert_eq!(stored.quota_remaining, Some(0.25));
    assert!(stored.quota_fetched_at_ms.is_some());
    assert!(stored.last_error.is_empty());

    let paths = seen.lock().unwrap().clone();
    assert!(paths.iter().any(|p| p.contains("fetchAvailableModels")));
    assert!(paths.iter().any(|p| p.contains("retrieveUserQuota")));

    std::env::remove_var("PROXY_ANTIGRAVITY_UPSTREAM");
    let _ = std::fs::remove_dir_all(&dir);
}
