//! Ignored live checks: real tool calls through the real gateway.
//!
//! Pins three things a mock cannot: the gateway's `\r\n\r\n` SSE framing, its
//! `functionCall` frames, and the `thoughtSignature` requirement that makes a
//! tool *result* turn fail with 400 when the signature is not echoed back.
//!
//!   cargo test --test live_antigravity_tools -- --ignored --nocapture
use futures::StreamExt;
use proxy_rs::antigravity as ag;
use proxy_rs::channels::antigravity as api;
use proxy_rs::models::openai::{OpenAIRequest, OpenAIResponse, ToolCall};

fn cred() -> ag::AntigravityCredential {
    ag::load_credentials()
        .into_iter()
        .find(|c| c.enabled && !c.needs_refresh(proxy_rs::util::unix_millis()))
        .expect("no usable credential")
}

fn tools() -> serde_json::Value {
    serde_json::json!([{
        "type": "function",
        "function": {
            "name": "get_weather",
            "description": "Get current weather for a city",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}
        }
    }])
}

async fn turn(client: &reqwest::Client, req: &OpenAIRequest) -> OpenAIResponse {
    api::generate(client, &cred(), req).await.expect("generate failed")
}

#[tokio::test]
#[ignore = "hits the real Google gateway"]
async fn live_tool_call_nonstreaming() {
    let req: OpenAIRequest = serde_json::from_value(serde_json::json!({
        "model": "gemini-3-flash",
        "messages": [{"role": "user", "content": "What is the weather in Beijing? Call the tool."}],
        "max_tokens": 256,
        "tools": tools(),
    }))
    .unwrap();
    let resp = turn(&reqwest::Client::new(), &req).await;
    let choice = resp.choices.first().expect("no choice");
    let calls = choice.message.tool_calls.as_ref().expect("upstream returned no tool_calls");
    assert_eq!(calls[0].function.name, "get_weather");
    assert!(calls[0].function.arguments.contains("Beijing"));
    eprintln!("tool call ok: {} {}", calls[0].function.name, calls[0].function.arguments);
}

#[tokio::test]
#[ignore = "hits the real Google gateway"]
async fn live_tool_call_streaming_emits_frames() {
    let req: OpenAIRequest = serde_json::from_value(serde_json::json!({
        "model": "gemini-3-flash",
        "messages": [{"role": "user", "content": "Weather in Beijing? Call the tool."}],
        "max_tokens": 256,
        "stream": true,
        "tools": tools(),
    }))
    .unwrap();

    let mut stream = Box::pin(api::stream(&reqwest::Client::new(), &cred(), &req));
    let mut names = Vec::new();
    let mut args = String::new();
    let mut finish = None;
    while let Some(item) = stream.next().await {
        let bytes = item.expect("stream item error");
        for line in String::from_utf8_lossy(&bytes).lines() {
            let Some(payload) = line.strip_prefix("data: ") else { continue };
            if payload.trim() == "[DONE]" {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else { continue };
            if let Some(tc) = v["choices"][0]["delta"]["tool_calls"].as_array() {
                for c in tc {
                    if let Some(n) = c["function"]["name"].as_str() {
                        if !n.is_empty() {
                            names.push(n.to_string());
                        }
                    }
                    if let Some(a) = c["function"]["arguments"].as_str() {
                        args.push_str(a);
                    }
                }
            }
            if let Some(f) = v["choices"][0]["finish_reason"].as_str() {
                finish = Some(f.to_string());
            }
        }
    }
    eprintln!("names={names:?} args={args} finish={finish:?}");
    assert!(names.iter().any(|n| n == "get_weather"), "no tool call in stream: {names:?}");
    assert!(args.contains("Beijing"), "no args in stream: {args}");
    assert_eq!(finish.as_deref(), Some("tool_calls"), "wrong finish_reason");
}

#[tokio::test]
#[ignore = "hits the real Google gateway"]
async fn live_tool_result_round_trip_needs_the_signature() {
    let client = reqwest::Client::new();
    let first: OpenAIRequest = serde_json::from_value(serde_json::json!({
        "model": "gemini-3-flash",
        "messages": [{"role": "user", "content": "Weather in Beijing? Call the tool."}],
        "max_tokens": 256,
        "tools": tools(),
    }))
    .unwrap();
    let r1 = turn(&client, &first).await;
    let call: ToolCall = r1.choices[0]
        .message
        .tool_calls
        .as_ref()
        .expect("no tool call")[0]
        .clone();
    assert!(call.id.contains("__ts__"), "signature was not carried on the id");

    let second: OpenAIRequest = serde_json::from_value(serde_json::json!({
        "model": "gemini-3-flash",
        "messages": [
            {"role": "user", "content": "Weather in Beijing? Call the tool."},
            {"role": "assistant", "content": null, "tool_calls": [serde_json::to_value(&call).unwrap()]},
            {"role": "tool", "tool_call_id": call.id, "name": "get_weather",
             "content": "{\"temp_c\": 3, \"condition\": \"sunny\"}"}
        ],
        "max_tokens": 256,
        "tools": tools(),
    }))
    .unwrap();
    // Without the echoed signature this is the 400 this test guards against.
    let r2 = turn(&client, &second).await;
    let text = r2.choices[0].message.content.clone().unwrap_or_default();
    eprintln!("round-trip answer = {text:?}");
    assert!(!text.trim().is_empty(), "no answer after tool result");
}
