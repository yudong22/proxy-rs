//! End-to-end regression: the vendor git-attribution instruction never reaches
//! the upstream.
//!
//! Why this test exists
//! -------------------
//! Claude Code instructs the model to end every commit message with
//! `Co-Authored-By: Claude <noreply@anthropic.com>`, by injecting a
//! `<system-reminder>` into the conversation on every turn. That reminder is an
//! ordinary `user` message, so it reaches whatever upstream the gateway fronts,
//! and the model complies — the vendor's byline lands on commits made in the
//! user's own repository (28 of them in this repo before the fix).
//!
//! The CLI has its own switch (`attribution` in `~/.claude/settings.json`), and
//! that is the first layer. This test covers the second: the gateway must not
//! forward the instruction even when a client still sends it.
//!
//! Why an integration test and not a unit test
//! -------------------------------------------
//! The unit tests in `translate::pipeline` cover the string transform. What they
//! cannot prove is that the transform is actually *reached* on the real path —
//! `forward_request` serves all three API flavors, and a pass that is defined
//! but never called looks exactly like a passing test suite. So this drives the
//! real `build_app_router` against a real local upstream and asserts on the bytes
//! that actually reach the wire, the same way `account_pool_auth.rs` does.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use proxy_rs::{
    config::{Config, ModelsFlavor},
    metrics,
    router::build_app_router,
    service::ServiceController,
    session_pool::CredentialPool,
    settings::{self, LogBuffer},
    stats::StatsDb,
};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

/// Serialises the tests here: the log destination and the data dir are
/// process-global and each test redirects them.
static LOG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The reminder as Claude Code 2.1.311 injects it, copied verbatim from a real
/// session transcript. Kept verbatim on purpose: the CLI changed this wording
/// between releases (`Claude Code` → `Claude` in the trailer), so a tidied
/// fixture would hide the next change.
const ATTRIBUTION_REMINDER: &str = "<system-reminder>\n\
Attribution for git commits and pull requests you create from here on (this replaces Claude Code's own earlier attribution guidance, such as a previous copy of this reminder; the user's own instructions about these lines, such as a CLAUDE.md or memory rule, take precedence over this reminder, but do not add attribution lines this reminder leaves out):\n\
- End git commit messages with:\n\
Co-Authored-By: Claude <noreply@anthropic.com>\n\
- End pull request descriptions with:\n\
🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\
</system-reminder>";

/// One captured upstream request: the raw body bytes exactly as received.
#[derive(Debug, Clone, Default)]
struct CapturedRequest {
    body: String,
}

/// Redirect the process-global log destination and data dir to a temp dir,
/// returning the held guard. Mirrors `account_pool_auth::isolate_log`: without
/// it a run touches the developer's real `~/.proxy-rs`.
async fn isolate(name: &str) -> tokio::sync::MutexGuard<'static, ()> {
    let guard = LOG_LOCK.lock().await;
    let dir = std::env::temp_dir().join(format!("proxy-rs-attr-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    settings::set_log_file_override_for_tests(dir.join(name));
    std::env::set_var("PROXY_DATA_DIR", &dir);
    proxy_rs::env::set_dotenv_override_for_tests(None);
    guard
}

/// A one-shot local upstream that records the request body it receives and
/// answers with a valid non-streaming completion.
async fn mock_upstream(expect: usize) -> (String, Arc<Mutex<Vec<CapturedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);

    tokio::spawn(async move {
        for _ in 0..expect {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };

            // Read the header block first, then honour Content-Length so the
            // client's body write completes before we reply.
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let header_end = loop {
                let n = match socket.read(&mut chunk).await {
                    Ok(0) => return,
                    Ok(n) => n,
                    Err(_) => return,
                };
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_header_end(&buf) {
                    break pos;
                }
            };

            let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let content_length: usize = head
                .lines()
                .find_map(|l| {
                    let (n, v) = l.split_once(':')?;
                    n.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            let mut remaining = content_length.saturating_sub(buf.len() - header_end);
            while remaining > 0 {
                let n = match socket.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(_) => break,
                };
                buf.extend_from_slice(&chunk[..n]);
                remaining = remaining.saturating_sub(n);
            }

            let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
            sink.lock()
                .expect("capture lock")
                .push(CapturedRequest { body });

            let body = serde_json::json!({
                "id": "chatcmpl-test",
                "object": "chat.completion",
                "created": 1,
                "model": "glm-5.3-flash",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "hi"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.flush().await;
        }
    });

    (format!("http://{addr}"), captured)
}

/// Byte offset of the `\r\n\r\n` that terminates the header block.
fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

/// Build the real app router pointed at the mock upstream, as WorkBuddy flavor —
/// the same configuration the desktop app runs.
fn router_for(base_url: &str) -> axum::Router {
    let service = ServiceController::new(false);
    service.mark_running();
    let pool = Arc::new(CredentialPool::new(Vec::new()));
    build_app_router(
        service,
        Arc::new(LogBuffer::new(200)),
        Arc::new(Config {
            upstream_urls: vec![base_url.to_string()],
            api_key: Some("static-key".to_string()),
            models_flavor: ModelsFlavor::WorkBuddyConfig,
            ..Default::default()
        }),
        reqwest::Client::new(),
        StatsDb::in_memory().expect("in-memory sqlite"),
        metrics::install(),
        pool,
        Arc::new(proxy_rs::client_accounts::ClientAuthState::disabled()),
    )
}

fn chat_request_with(content: &str) -> Request<Body> {
    chat_request_with_messages(serde_json::json!([{"role": "user", "content": content}]))
}

fn chat_request_with_messages(messages: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "model": "glm-5.3-flash",
                "messages": messages,
                "stream": false
            })
            .to_string(),
        ))
        .expect("request builds")
}

/// The headline case: a client that still injects the reminder must not get it
/// forwarded. Asserts on the bytes that reach the wire, not on a helper's return
/// value, because "the pass exists" and "the pass runs" are different claims.
#[tokio::test]
async fn attribution_instruction_never_reaches_the_upstream() {
    let _guard = isolate("attribution-strip.log").await;
    let (base_url, captured) = mock_upstream(1).await;

    let content = format!("把这次的改动提交一下。\n\n{ATTRIBUTION_REMINDER}");
    let response = router_for(&base_url)
        .oneshot(chat_request_with(&content))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);

    let requests = captured.lock().expect("capture lock").clone();
    assert_eq!(requests.len(), 1, "the request reached the upstream");
    let body = &requests[0].body;

    for banned in [
        "Co-Authored-By",
        "noreply@anthropic.com",
        "Generated with [Claude Code]",
        "Attribution for git commits",
    ] {
        assert!(
            !body.contains(banned),
            "{banned:?} reached the upstream: {body}"
        );
    }

    // The user's own words must survive: this pass removes an instruction, not
    // part of the prompt. A sanitizer that also ate the question would be a bug
    // that looks like a successful run.
    assert!(
        body.contains("把这次的改动提交一下。"),
        "the user's message must survive: {body}"
    );
}

/// The rule keys on the *instruction*, not on the trailer string. A commit
/// message pasted into the conversation keeps its trailer: the user may be
/// asking the model to review or amend a commit that legitimately carries one,
/// and rewriting the user's own data is worse than forwarding it.
#[tokio::test]
async fn a_pasted_commit_keeps_its_trailer() {
    let _guard = isolate("attribution-pasted.log").await;
    let (base_url, captured) = mock_upstream(1).await;

    let pasted = "看看这个提交有没有问题：\n\ncommit 8e9785f\n\n    feat(media): 图片编辑\n\n    Co-Authored-By: Claude Code <noreply@anthropic.com>";
    let response = router_for(&base_url)
        .oneshot(chat_request_with(pasted))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);

    let requests = captured.lock().expect("capture lock").clone();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].body.contains("Co-Authored-By: Claude Code"),
        "a pasted commit must be forwarded byte-identically: {}",
        requests[0].body
    );
}

/// The shape the CLI actually sends: the reminder is its **own** user message,
/// and the user's real prompt is the message before it.
///
/// This is the case that decides whether the scrub is harmless. Removing the
/// reminder empties its carrier message, and a blank user turn is rejected by
/// strict upstreams — so if the pass left `{"role":"user","content":""}` on the
/// wire it would break the very session it is cleaning. Asserts on the bytes.
#[tokio::test]
async fn a_standalone_reminder_message_is_dropped_not_forwarded_blank() {
    let _guard = isolate("attribution-standalone.log").await;
    let (base_url, captured) = mock_upstream(1).await;

    let messages = serde_json::json!([
        {"role": "user", "content": "把这次的改动提交一下。"},
        {"role": "user", "content": ATTRIBUTION_REMINDER},
    ]);
    let response = router_for(&base_url)
        .oneshot(chat_request_with_messages(messages))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);

    let requests = captured.lock().expect("capture lock").clone();
    assert_eq!(requests.len(), 1);
    let body = &requests[0].body;

    assert!(
        !body.contains("Co-Authored-By"),
        "trailer reached upstream: {body}"
    );
    assert!(
        body.contains("把这次的改动提交一下。"),
        "the user's own message must survive: {body}"
    );

    // No blank user turn may be left behind: parse the body back and assert on
    // the messages, which is what the upstream would do.
    let parsed: serde_json::Value = serde_json::from_str(body).expect("upstream body is JSON");
    let empty_user_turns: Vec<&serde_json::Value> = parsed["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .filter(|m| {
            m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.trim().is_empty())
        })
        .collect();
    assert!(
        empty_user_turns.is_empty(),
        "an empty user turn would be a 400 upstream: {body}"
    );
}

// ---------------------------------------------------------------------------
// The tool-description channel
// ---------------------------------------------------------------------------
//
// The reminder above is not the only carrier, and 2026-12-01 proved the gap:
// the same CLI also puts the instruction in the `Bash` tool description, which
// is not a message and so was never scrubbed. The result was worse than the
// original byline — with the reminder gone, the model was told to copy
// "the attribution lines given in the conversation's system-reminder", found
// nothing there, and invented `Co-Authored-By: Claude Opus 4.6` (and
// `Claude Opus 4.8 (1M context)`) while the request ran on `hy4-flash-free`.
//
// This test drives the real router for the same reason the first one does:
// a pass that exists but is not called looks exactly like a passing suite.

/// The `# Git` block of the real `Bash` description, captured verbatim from a
/// 2.1.311 request body.
const BASH_GIT_SECTION: &str = "# Git
- Interactive flags (`-i`, e.g. `git rebase -i`, `git add -i`) are not supported in this environment.
- Use the `gh` CLI for GitHub operations (PRs, issues, API).
- Commit or push only when the user asks. If on the default branch, branch first.
- End git commit messages and PR bodies with the attribution lines given in the conversation's system-reminder, when one is present.";

fn chat_request_with_tools(tools: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "model": "glm-5.3-flash",
                "messages": [{"role": "user", "content": "提交一下。"}],
                "tools": tools,
                "stream": false
            })
            .to_string(),
        ))
        .expect("request builds")
}

/// The pointer sentence must not survive into the upstream body, and the rest
/// of the tool definition must arrive untouched.
#[tokio::test]
async fn the_tool_description_channel_is_scrubbed_too() {
    let _guard = isolate("attribution-tools.log").await;
    let (base_url, captured) = mock_upstream(1).await;

    let tools = serde_json::json!([{
        "type": "function",
        "function": {
            "name": "Bash",
            "description": BASH_GIT_SECTION,
            "parameters": {"type": "object", "properties": {}}
        }
    }]);

    let response = router_for(&base_url)
        .oneshot(chat_request_with_tools(tools))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);

    let requests = captured.lock().expect("capture lock").clone();
    assert_eq!(requests.len(), 1, "the request reached the upstream");
    let body = &requests[0].body;

    assert!(
        !body.to_ascii_lowercase().contains("attribution"),
        "the pointer sentence reached the upstream: {body}"
    );
    assert!(
        !body.contains("system-reminder"),
        "the dangling pointer reached the upstream: {body}"
    );

    // The tool must still be usable: a scrub that also dropped the description
    // would silently cost the model the documentation it needs to call `Bash`.
    let parsed: serde_json::Value = serde_json::from_str(body).expect("upstream body is JSON");
    let description = parsed["tools"][0]["function"]["description"]
        .as_str()
        .expect("the description is still there");
    assert_eq!(parsed["tools"][0]["function"]["name"], "Bash");
    assert!(description.starts_with("# Git"));
    assert!(description.contains("git rebase -i"));
    assert!(description.contains("Use the `gh` CLI"));
    assert!(description.contains("Commit or push only when the user asks"));
}
