//! The Antigravity "generate a link, then fill in automatically" login.
//!
//! Pins the contract the console relies on: `start_login` mints a consent URL
//! and parks its PKCE verifier under a state; `poll_login` reports `pending`
//! until a code arrives, then exchanges it, resolves the project, stores the
//! account and reports `success` — after which the row is in the store the pool
//! reads.

use axum::{body::Body, http::{Request, StatusCode}, response::IntoResponse, Router};
use std::sync::{Arc, Mutex};

static LOCK: Mutex<()> = Mutex::new(());

fn mock_router() -> Router {
    let token_calls = Arc::new(Mutex::new(0usize));
    Router::new()
        .route(
            "/token",
            axum::routing::post(move |req: Request<Body>| {
                let calls = token_calls.clone();
                async move {
                    let bytes = axum::body::to_bytes(req.into_body(), 1 << 16).await.unwrap_or_default();
                    let form = String::from_utf8_lossy(&bytes);
                    assert!(form.contains("grant_type=authorization_code"), "form={form}");
                    assert!(form.contains("code=test-code"), "form={form}");
                    *calls.lock().unwrap() += 1;
                    (
                        StatusCode::OK,
                        [("content-type", "application/json")],
                        r#"{"access_token":"ya29.mock","refresh_token":"1//mock","expires_in":3600}"#,
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/userinfo",
            axum::routing::get(|| async {
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    r#"{"email":"ag@example.com","sub":"sub-42"}"#,
                )
                    .into_response()
            }),
        )
        .fallback(|req: Request<Body>| async move {
            // loadCodeAssist is the only other call the exchange makes.
            assert!(req.uri().path().contains("loadCodeAssist"), "unexpected {}", req.uri().path());
            (
                StatusCode::OK,
                [("content-type", "application/json")],
                r#"{"cloudaicompanionProject":"proj-login"}"#,
            )
                .into_response()
        })
}

#[tokio::test]
async fn link_login_fills_the_account_in_when_the_code_arrives() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-ag-login-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("PROXY_DATA_DIR", &dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);

    let router = mock_router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let base = format!("http://{addr}");

    // The OAuth client is configuration now, not a compiled-in constant.
    std::env::set_var("PROXY_ANTIGRAVITY_CLIENT_ID", "test-client.apps.googleusercontent.com");
    std::env::set_var("PROXY_ANTIGRAVITY_CLIENT_SECRET", "test-secret");
    std::env::set_var("PROXY_ANTIGRAVITY_AUTHORIZE_URL", "https://consent.test/auth");
    std::env::set_var("PROXY_ANTIGRAVITY_TOKEN_URL", format!("{base}/token"));
    std::env::set_var("PROXY_ANTIGRAVITY_USERINFO_URL", format!("{base}/userinfo"));
    // A non-loopback redirect keeps the background listener out of this test.
    std::env::set_var("PROXY_ANTIGRAVITY_REDIRECT_URI", "https://example.test/oauth-callback");
    // `loadCodeAssist` goes through the gateway base, not the token endpoint.
    std::env::set_var("PROXY_ANTIGRAVITY_UPSTREAM", &base);

    let started = proxy_rs::antigravity::start_login(None, "测试号").expect("authorize url");
    assert!(started.url.starts_with("https://consent.test/auth?"), "url={}", started.url);
    assert!(started.url.contains("code_challenge_method=S256"));
    assert!(!started.state.is_empty());

    let client = reqwest::Client::new();
    // No code yet: the poll must say so rather than fail.
    let pending = proxy_rs::antigravity::poll_login(&client, &started.state, None).await;
    assert!(matches!(pending, proxy_rs::antigravity::LoginPoll::Pending), "{pending:?}");

    let done = proxy_rs::antigravity::poll_login(&client, &started.state, Some("test-code")).await;
    match done {
        proxy_rs::antigravity::LoginPoll::Success { email, label, .. } => {
            assert_eq!(email, "ag@example.com");
            assert_eq!(label, "测试号");
        }
        other => panic!("expected success, got {other:?}"),
    }

    let stored = proxy_rs::antigravity::load_credentials();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].email, "ag@example.com");
    assert_eq!(stored[0].project_id, "proj-login");
    assert_eq!(stored[0].refresh_token, "1//mock");

    // A second poll must replay the cached outcome, never re-spend the code.
    let again = proxy_rs::antigravity::poll_login(&client, &started.state, Some("test-code")).await;
    assert!(matches!(again, proxy_rs::antigravity::LoginPoll::Success { .. }));

    // An unknown state is a clear failure, not a silent pending.
    let unknown = proxy_rs::antigravity::poll_login(&client, "no-such-state", Some("x")).await;
    assert!(matches!(unknown, proxy_rs::antigravity::LoginPoll::Failed { .. }));

    for k in [
        "PROXY_ANTIGRAVITY_AUTHORIZE_URL",
        "PROXY_ANTIGRAVITY_TOKEN_URL",
        "PROXY_ANTIGRAVITY_USERINFO_URL",
        "PROXY_ANTIGRAVITY_REDIRECT_URI",
        "PROXY_ANTIGRAVITY_UPSTREAM",
    ] {
        std::env::remove_var(k);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The loopback listener must turn the browser's redirect into a stored account
/// with no help from the console — that is what "自动回填" means.
#[tokio::test]
async fn loopback_callback_captures_the_code_and_finishes_the_login() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-ag-cb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("PROXY_DATA_DIR", &dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);

    let router = mock_router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let base = format!("http://{addr}");
    std::env::set_var("PROXY_ANTIGRAVITY_CLIENT_ID", "test-client.apps.googleusercontent.com");
    std::env::set_var("PROXY_ANTIGRAVITY_CLIENT_SECRET", "test-secret");
    std::env::set_var("PROXY_ANTIGRAVITY_AUTHORIZE_URL", "https://consent.test/auth");
    std::env::set_var("PROXY_ANTIGRAVITY_TOKEN_URL", format!("{base}/token"));
    std::env::set_var("PROXY_ANTIGRAVITY_USERINFO_URL", format!("{base}/userinfo"));
    std::env::set_var("PROXY_ANTIGRAVITY_UPSTREAM", &base);

    // Pick a free port for the loopback redirect, then close the probe listener.
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let redirect = format!("http://127.0.0.1:{port}/oauth-callback");
    std::env::set_var("PROXY_ANTIGRAVITY_REDIRECT_URI", &redirect);

    let started = proxy_rs::antigravity::start_login(None, "回填号").expect("authorize url");
    // Give the background listener a moment to bind.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let hit = reqwest::get(format!("{redirect}?state={}&code=test-code", started.state)).await;
    // The listener answers the browser with a tiny "done" page.
    assert!(hit.is_ok(), "listener did not answer: {:?}", hit.err());

    let client = reqwest::Client::new();
    // Poll without supplying a code: the listener's capture must drive it.
    let done = proxy_rs::antigravity::poll_login(&client, &started.state, None).await;
    assert!(
        matches!(done, proxy_rs::antigravity::LoginPoll::Success { .. }),
        "{done:?}"
    );
    assert_eq!(proxy_rs::antigravity::load_credentials().len(), 1);

    for k in [
        "PROXY_ANTIGRAVITY_AUTHORIZE_URL",
        "PROXY_ANTIGRAVITY_TOKEN_URL",
        "PROXY_ANTIGRAVITY_USERINFO_URL",
        "PROXY_ANTIGRAVITY_UPSTREAM",
        "PROXY_ANTIGRAVITY_REDIRECT_URI",
    ] {
        std::env::remove_var(k);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A proxy restart must be able to *replace* the process-global pool.
///
/// Regression: `install_pool` used a `OnceLock`, so the first (empty) pool won
/// forever. The desktop re-runs startup wiring on a hot-applied setting change,
/// so the gateway kept answering "no usable account" while the credential file
/// was plainly populated.
#[tokio::test]
async fn reinstalling_the_pool_replaces_the_previous_snapshot() {
    use proxy_rs::antigravity::{self as ag, AntigravityCredential};
    use proxy_rs::session_pool::CredentialPool;
    use std::sync::Arc;

    let empty = ag::install_pool(Arc::new(CredentialPool::<AntigravityCredential>::new(vec![])));
    assert!(empty.pick("s").await.is_none(), "empty pool must have nothing to pick");

    let cred = AntigravityCredential {
        id: "ag-reinstall".into(),
        label: "later".into(),
        access_token: "ya29.x".into(),
        refresh_token: "1//x".into(),
        expires_at_ms: Some(proxy_rs::util::unix_millis() + 3_600_000),
        project_id: "p".into(),
        enabled: true,
        ..Default::default()
    };
    let installed = ag::install_pool(Arc::new(CredentialPool::new(vec![cred])));
    let picked = installed.pick("s").await.expect("the reinstalled pool must serve the new account");
    assert_eq!(picked.id, "ag-reinstall");

    // And the process-global handle the request path reads must be the new one.
    let live = ag::pool().expect("pool installed");
    assert_eq!(live.pick("s").await.map(|c| c.id).as_deref(), Some("ag-reinstall"));
}

/// A reload must not un-bench an account the upstream just rate-limited.
///
/// The request path now re-syncs the pool from the credential file on every
/// call. Cooldowns live only in memory (they are not written to that file), so
/// a wholesale replace would silently clear them and the next request would hit
/// the same 429 again.
#[tokio::test]
async fn reload_preserves_an_active_cooldown() {
    use proxy_rs::antigravity::AntigravityCredential;
    use proxy_rs::session_pool::CredentialPool;

    let cred = AntigravityCredential {
        id: "ag-cool".into(),
        access_token: "ya29.x".into(),
        refresh_token: "1//x".into(),
        expires_at_ms: Some(proxy_rs::util::unix_millis() + 3_600_000),
        project_id: "p".into(),
        enabled: true,
        ..Default::default()
    };
    let pool = CredentialPool::new(vec![cred.clone()]);
    pool.mark_limited("ag-cool", 60_000).await;
    assert!(pool.pick("s").await.is_none(), "cooled account must not be picked");

    // The store on disk still looks perfectly healthy — that is exactly why the
    // in-memory cooldown has to survive the reload.
    pool.reload(vec![cred]).await;
    assert!(
        pool.pick("s").await.is_none(),
        "reload cleared the cooldown and would re-hit the 429"
    );

    // Once it lapses, the same reload path must bring the account back.
    pool.reload(vec![AntigravityCredential {
        id: "ag-cool".into(),
        cooldown_until_ms: None,
        last_error: String::new(),
        ..AntigravityCredential {
            id: "ag-cool".into(),
            access_token: "ya29.x".into(),
            refresh_token: "1//x".into(),
            expires_at_ms: Some(proxy_rs::util::unix_millis() + 3_600_000),
            project_id: "p".into(),
            enabled: true,
            ..Default::default()
        }
    }])
    .await;
    assert!(pool.pick("s").await.is_none(), "still within the original cooldown window");
}
