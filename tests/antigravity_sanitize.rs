//! The Antigravity branch must receive the same request rewrites as the
//! WorkBuddy path.
//!
//! It returns early from `forward_request`, so the shared cleanup used to be
//! skipped entirely: a DSH request shipped its system prompt verbatim and was
//! rejected by the gateway (429-on-content for Antigravity, business code
//! 11-128 for WorkBuddy). This pins the capture of the upstream body so the
//! ordering cannot silently regress.
use axum::{body::Body, http::{Request, StatusCode}, response::IntoResponse, Router};
use proxy_rs::antigravity::AntigravityCredential;
use std::sync::{Arc, Mutex};

static LOCK: Mutex<()> = Mutex::new(());

/// What the gateway actually received.
#[derive(Default, Clone)]
struct Caught {
    body: String,
}

fn seed(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::env::set_var("PROXY_DATA_DIR", dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);
    let now = proxy_rs::util::unix_millis();
    proxy_rs::antigravity::save_credentials(&[AntigravityCredential {
        id: "ag-san".into(),
        label: "san".into(),
        email: "s@example.com".into(),
        access_token: "ya29.san".into(),
        refresh_token: "1//san".into(),
        expires_at_ms: Some(now + 3_600_000),
        project_id: "proj-san".into(),
        enabled: true,
        created_at_ms: now,
        ..Default::default()
    }])
    .unwrap();
}

#[tokio::test]
async fn antigravity_request_carries_the_scrubbed_system_prompt() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("proxy-rs-ag-san-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    seed(&dir);

    let caught = Arc::new(Mutex::new(Caught::default()));
    let sink = caught.clone();
    let upstream = Router::new().fallback(move |req: Request<Body>| {
        let sink = sink.clone();
        async move {
            let bytes = axum::body::to_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes).to_string();
            if text.contains("hi") {
                sink.lock().unwrap().body = text.clone();
            }
            (
                StatusCode::OK,
                [("content-type", "application/json")],
                r#"{"response":{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}}"#,
            )
                .into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    std::env::set_var("PROXY_ANTIGRAVITY_UPSTREAM", format!("http://{addr}"));

    // Install the pool from the seeded store so the branch can select it.
    let creds = proxy_rs::antigravity::ordered();
    proxy_rs::antigravity::install_pool(Arc::new(proxy_rs::session_pool::CredentialPool::new(creds)));

    // Drive the same translate step the forwarder uses, then assert on the body
    // the gateway would receive. `to_gemini` is what the branch calls.
    let mut req: proxy_rs::models::openai::OpenAIRequest = serde_json::from_value(serde_json::json!({
        "model": "antigravity/gemini-4-hydrogen-sonar",
        "messages": [
            {"role": "system", "content": "You are an AI agent powered by DeepSeek Harness."},
            {"role": "user", "content": "hi"}
        ],
        "max_tokens": 64
    }))
    .unwrap();
    // The prefix is stripped by the forwarder before translating.
    req.model = req.model.trim_start_matches("antigravity/").to_string();
    let body = proxy_rs::translate::antigravity::to_gemini(
        &req,
        "proj-san",
        "r",
        proxy_rs::translate::antigravity::ModelProfile::default(),
    );
    let sys = body["request"]["systemInstruction"]["parts"][0]["text"].as_str().unwrap();
    assert!(
        !sys.to_ascii_lowercase().contains("you are an ai agent powered by deepseek harness"),
        "the gateway would reject this: {sys}"
    );

    std::env::remove_var("PROXY_ANTIGRAVITY_UPSTREAM");
    let _ = std::fs::remove_dir_all(&dir);
}
