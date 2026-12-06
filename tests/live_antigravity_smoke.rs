//! Ignored-by-default live smoke test: verifies the real Antigravity credential
//! can generate through the configured DEFAULT_UPSTREAM. Run with:
//!   cargo test --test live_antigravity_smoke -- --ignored --nocapture
use proxy_rs::antigravity as ag;
use proxy_rs::models::openai::OpenAIRequest;

#[tokio::test]
#[ignore = "hits the real Google gateway with a real credential"]
async fn live_generate_through_default_upstream() {
    let cred = ag::load_credentials()
        .into_iter()
        .find(|c| c.enabled && !c.needs_refresh(proxy_rs::util::unix_millis()))
        .expect("no enabled, non-expired Antigravity credential");
    eprintln!("using {} upstream={}", cred.email, ag::DEFAULT_UPSTREAM);

    let req: OpenAIRequest = serde_json::from_value(serde_json::json!({
        "model": "gemini-3-flash",
        "messages": [{"role": "user", "content": "Reply with exactly: PONG"}],
        "max_tokens": 64,
    }))
    .unwrap();
    let client = reqwest::Client::new();
    match proxy_rs::channels::antigravity::generate(&client, &cred, &req).await {
        Ok(resp) => {
            let text = resp
                .choices
                .first()
                .and_then(|c| c.message.content.as_deref())
                .unwrap_or_default()
                .to_string();
            eprintln!("OK response: {text}");
            assert!(!text.is_empty(), "upstream returned empty content");
        }
        Err(e) => panic!("upstream failed: {e}"),
    }
}
