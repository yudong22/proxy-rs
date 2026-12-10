//! Antigravity request/stream client.
//!
//! Layer 3 (I/O). Builds the Gemini-shaped `v1internal` request via
//! [`crate::translate::antigravity`], sends it, and bridges the response back
//! into the OpenAI `OpenAIResponse` / `StreamChunk` shapes the rest of the proxy
//! already speaks — so the existing flavor pipeline (Anthropic / Responses /
//! Chat) and stats work unchanged.
//!
//! The upstream is Google's Cloud Code gateway, not OpenAI, so this module —
//! like [`crate::channels::doubao_chat`] — owns the wire details (headers, the
//! `{response:…}` SSE wrapper) and yields either a whole response or a lazy
//! stream of complete OpenAI SSE frames (`data: {...}\n\n`, ending `data:
//! [DONE]`).

use crate::antigravity::AntigravityCredential;
use crate::models::openai;
use crate::translate::antigravity as tr;
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{json, Value};

/// A structured upstream failure, so the forwarder can classify it (401 → renew,
/// 429/quota → cooldown + switch, 400 → surface) instead of parsing a string.
#[derive(Debug, Clone)]
pub struct AgError {
    pub status: u16,
    /// Gemini `error.status` word (`INVALID_ARGUMENT`, `RESOURCE_EXHAUSTED`, …).
    pub status_str: String,
    pub message: String,
    /// Server-suggested retry delay in ms, parsed from `details[].retryDelay`.
    pub retry_after_ms: Option<i64>,
    /// The request never got an HTTP response (DNS, TLS handshake, connection
    /// reset, timeout). This is a network blip, **not** a statement about the
    /// account, so it must not bench the account the way a real 429 does.
    pub transport: bool,
    /// Google's `VALIDATION_REQUIRED` link: the account itself needs verifying
    /// in a browser. Retrying or refreshing the token cannot fix it, so the URL
    /// is carried through to the caller instead of being flattened away with
    /// the rest of the error detail.
    pub validation_url: Option<String>,
}

impl std::fmt::Display for AgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status_str.is_empty() {
            write!(f, "Antigravity 上游 {}: {}", self.status, self.message)
        } else {
            write!(f, "Antigravity 上游 {} {}: {}", self.status, self.status_str, self.message)
        }
    }
}

impl std::error::Error for AgError {}

impl AgError {
    /// Build the "we never reached the upstream" error.
    fn transport_failure(message: String) -> Self {
        AgError {
            status: 502,
            status_str: String::new(),
            message,
            retry_after_ms: None,
            transport: true,
            validation_url: None,
        }
    }

    /// Whether this is a quota/rate-limit class error worth a cooldown + switch.
    pub fn is_quota(&self) -> bool {
        self.includes_quota() || self.status == 429
    }

    fn includes_quota(&self) -> bool {
        self.status_str.contains("RESOURCE_EXHAUSTED")
            || self.message.to_ascii_lowercase().contains("quota")
    }

    /// Whether the access token is the problem (renew then retry once).
    pub fn is_auth(&self) -> bool {
        if self.needs_account_verification() {
            return false;
        }
        self.status == 401
            || (self.status == 403 && !self.includes_quota())
            || self.status_str == "UNAUTHENTICATED"
            || self.status_str == "PERMISSION_DENIED"
    }

    /// Google wants the *account* verified in a browser (`VALIDATION_REQUIRED`).
    ///
    /// Distinct from an expired token: renewing produces a perfectly valid
    /// token that is refused for the same reason, so the refresh-and-retry path
    /// spends a round trip to arrive back at the same 403. The operator has to
    /// click Google's link once; nothing the gateway can do clears it.
    pub fn needs_account_verification(&self) -> bool {
        self.status == 403
            && (self.status_str == "PERMISSION_DENIED"
                || self.message.to_ascii_lowercase().contains("verify your account"))
            && self.validation_url.is_some()
    }

    /// Whether this is a bad-request class error (do not retry).
    pub fn is_bad_request(&self) -> bool {
        self.status == 400 || self.status_str == "INVALID_ARGUMENT" || self.status_str == "FAILED_PRECONDITION"
    }

    /// Whether a plain retry / switch could help.
    pub fn is_retryable(&self) -> bool {
        self.status >= 500 || self.is_quota()
    }
}

/// Parse an `{"error":{code,message,status,details:[{retryDelay}]}}` body.
fn parse_error(status: u16, body: &str) -> AgError {    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let err = v.get("error");
    let status_str = err
        .and_then(|e| e.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let message = err
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| crate::util::truncate(body, 300));
    // `VALIDATION_REQUIRED` carries the browser URL that actually fixes the
    // account. Surfacing it is the difference between "verify your account"
    // (useless without knowing where) and a one-click route to Google's page.
    let validation_url = err
        .and_then(|e| e.get("details"))
        .and_then(Value::as_array)
        .and_then(|d| {
            d.iter().find_map(|item| {
                item.get("metadata")
                    .and_then(|m| m.get("validation_url"))
                    .and_then(Value::as_str)
            })
        })
        .map(str::to_string);
    let retry_after_ms = err
        .and_then(|e| e.get("details"))
        .and_then(Value::as_array)
        .and_then(|d| {
            d.iter()
                .find_map(|item| item.get("retryDelay").and_then(Value::as_str))
        })
        .and_then(parse_delay_ms);
    AgError {
        status,
        status_str,
        message,
        retry_after_ms,
        transport: false,
        validation_url,
    }
}

/// Parse a Google duration string like `"17s"` or `"1.5s"` into ms.
fn parse_delay_ms(s: &str) -> Option<i64> {
    let secs = s.trim().trim_end_matches('s').parse::<f64>().ok()?;
    Some((secs * 1000.0) as i64)
}

/// Concatenated text of a Gemini response's first candidate's parts.
fn frame_text_of(inner: &Value) -> Option<String> {
    let t: String = inner
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    (!t.is_empty()).then_some(t)
}

/// The gateway answers an outdated client with a normal 200 stream whose only
/// text is a version-gate notice ("This version of Antigravity is no longer
/// supported…"). Detect it so it surfaces as an explicit error the operator can
/// act on (bump `PROXY_ANTIGRAVITY_UA`), not as the assistant's answer.
fn version_gate_error(text: &str) -> Option<AgError> {
    if text.contains("no longer supported") && text.contains("Antigravity") {
        Some(AgError {
            status: 400,
            status_str: "CLIENT_VERSION_UNSUPPORTED".to_string(),
            message: format!(
                "客户端版本被 Antigravity 拒绝（UA={}）。请把 PROXY_ANTIGRAVITY_UA 改成本机已安装客户端的版本，例如 antigravity/2.38.0 darwin/arm64",
                crate::antigravity::client_user_agent()
            ),
            retry_after_ms: None,
            transport: false,
            validation_url: None,
        })
    } else {
        None
    }
}

/// Build the request body for one call.
fn build_body(req: &openai::OpenAIRequest, cred: &AntigravityCredential, now_ms: i64) -> Value {
    let profile = crate::antigravity::model_profile(&req.model);
    tr::to_gemini(req, &cred.project_id, &crate::antigravity::request_id(now_ms), profile)
}

/// Non-streaming: `POST /v1internal:generateContent`.
pub async fn generate(
    client: &reqwest::Client,
    cred: &AntigravityCredential,
    req: &openai::OpenAIRequest,
) -> Result<openai::OpenAIResponse, AgError> {
    let now = crate::util::unix_millis();
    let url = antigravity_action_url("generateContent", "");
    let body = build_body(req, cred, now);
    let resp = crate::antigravity::apply_headers(client.post(&url), cred.bearer())
        .json(&body)
        .timeout(std::time::Duration::from_secs(300))
        .send()
        .await
        .map_err(|e| AgError::transport_failure(format!("请求失败: {e}")))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(parse_error(status.as_u16(), &text));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| AgError {
        status: 502,
        status_str: String::new(),
        message: format!("响应非 JSON: {e}"),
        retry_after_ms: None,
        transport: false,
        validation_url: None,
    })?;
    // Unwrap `{response: …}` if present.
    let inner = v.get("response").cloned().unwrap_or(v);
    // Version gate can also arrive as a 200 body with a notice in the parts.
    let joined: String = inner
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    if let Some(err) = version_gate_error(&joined) {
        return Err(err);
    }
    let id = format!("chatcmpl-ag-{:016x}", rand::random::<u64>());
    Ok(tr::from_gemini(&inner, &req.model, &id, (now / 1000) as u64))
}

/// Streaming: `POST /v1internal:streamGenerateContent?alt=sse`.
///
/// Returns a lazy stream of complete OpenAI SSE frames. Frames are translated
/// on the fly; the stream always ends with `data: [DONE]\n\n`. HTTP/stream
/// errors are surfaced as `Err` items *inside* the stream (the 200 status is
/// already sent), so a late failure does not lose text already delivered.
pub fn stream(
    client: &reqwest::Client,
    cred: &AntigravityCredential,
    req: &openai::OpenAIRequest,
) -> impl futures::Stream<Item = Result<Bytes, AgError>> + Send + 'static {
    let client = client.clone();
    let cred = cred.clone();
    let req = req.clone();
    async_stream::stream! {
        let now = crate::util::unix_millis();
        let url = antigravity_action_url("streamGenerateContent", "alt=sse");
        let body = build_body(&req, &cred, now);
        let resp = match crate::antigravity::apply_headers(client.post(&url), cred.bearer())
            .header("Accept", "text/event-stream")
            .json(&body)
            // No total timeout: a stream may legitimately outlive any fixed cap.
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                yield Err(AgError::transport_failure(format!("请求失败: {e}")));
                return;
            }
        };
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            yield Err(parse_error(status.as_u16(), &text));
            return;
        }
        let bridged = bridge_gemini_sse(resp.bytes_stream(), &req.model);
        tokio::pin!(bridged);
        while let Some(item) = bridged.next().await {
            yield item;
        }
    }
}

fn antigravity_action_url(action: &str, query: &str) -> String {
    let base = crate::env::non_empty("PROXY_ANTIGRAVITY_UPSTREAM")
        .unwrap_or_else(|| crate::antigravity::DEFAULT_UPSTREAM.to_string());
    let base = base.trim_end_matches('/');
    if query.is_empty() {
        format!("{base}/v1internal:{action}")
    } else {
        format!("{base}/v1internal:{action}?{query}")
    }
}

/// Pure bridge: Gemini SSE bytes → OpenAI `StreamChunk` SSE frames.
///
/// Kept separate from the HTTP send so it is unit-testable against recorded
/// frames. Handles CRLF, arbitrary network chunking (multi-byte UTF-8 split
/// across reads), multiple `data:` lines per frame, and an unterminated final
/// frame at EOF. A frame that carries an `error` is turned into an `Err` item;
/// a frame with a `finishReason` lets the upstream stop.
fn bridge_gemini_sse(
    byte_stream: impl futures::Stream<Item = Result<Bytes, impl std::error::Error + Send + Sync + 'static>>
        + Send
        + 'static,
    model: &str,
) -> impl futures::Stream<Item = Result<Bytes, AgError>> + Send + 'static {
    let model = model.to_string();
    async_stream::stream! {
        tokio::pin!(byte_stream);
        let mut byte_buffer: Vec<u8> = Vec::new();
        let mut buffer = String::new();
        let mut data_lines: Vec<String> = Vec::new();
        let id = format!("chatcmpl-ag-{:016x}", rand::random::<u64>());
        let created = (crate::util::unix_millis() / 1000) as u64;
        let mut first = true;
        let mut tool_index = 0usize;

        while let Some(item) = byte_stream.next().await {
            let bytes = match item {
                Ok(b) => b,
                Err(e) => {
                    yield Err(AgError::transport_failure(format!("读取上游失败: {e}")));
                    return;
                }
            };
            // Hold an incomplete UTF-8 tail until the next chunk.
            byte_buffer.extend_from_slice(&bytes);
            let valid = match std::str::from_utf8(&byte_buffer) {
                Ok(_) => byte_buffer.len(),
                Err(e) => e.valid_up_to(),
            };
            buffer.push_str(&String::from_utf8_lossy(&byte_buffer[..valid]));
            byte_buffer.drain(..valid);
            // SSE frames are separated by a blank line, which over the wire is
            // `\r\n\r\n` (Gemini's gateway uses CRLF). Normalise once per read,
            // then search for `\n\n` only. Searching for `\n\n` *without*
            // normalising is the bug this guards: `\r\n\r\n` contains no `\n\n`,
            // so every frame stayed buffered and the stream yielded nothing but
            // the terminal `[DONE]` — no text, no tool calls.
            if buffer.contains('\r') {
                buffer = buffer.replace("\r\n", "\n");
            }
            if buffer.len() > 1024 * 1024 {
                yield Err(AgError { status: 502, status_str: String::new(),
                    message: "上游 SSE 帧过长（未终止）".to_string(), retry_after_ms: None,
                    transport: false, validation_url: None });
                return;
            }
            while let Some(pos) = buffer.find("\n\n") {
                let frame = buffer[..pos].replace('\r', "");
                buffer.drain(..pos + 2);
                for line in frame.lines() {
                    if let Some(rest) = line.strip_prefix("data:") {
                        data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
                    }
                }
                if data_lines.is_empty() {
                    continue;
                }
                let data = data_lines.join("\n");
                data_lines.clear();
                let Some(inner) = tr::unpack_sse_frame(&data) else {
                    continue;
                };
                // An error frame inside a 200 stream.
                if let Some(err) = inner.get("error") {
                    let body = json!({"error": err}).to_string();
                    yield Err(parse_error(200, &body));
                    return;
                }
                // Version gate: a normal frame whose text is the notice.
                if let Some(gt) = frame_text_of(&inner) {
                    if let Some(err) = version_gate_error(&gt) {
                        yield Err(err);
                        return;
                    }
                }
                let done = tr::has_finish_reason(&inner);
                let usage_present = inner.get("usageMetadata").is_some();
                // Emit this frame's deltas. Tool calls advance the global index.
                let start = tool_index;
                if let Some(chunk) = tr::stream_chunk_from_gemini(&inner, &model, &id, created, first, start) {
                    tool_index += chunk.choices[0].delta.tool_calls.as_ref().map(|c| c.len()).unwrap_or(0);
                    // Carry usage only on the frame that reported it.
                    let mut chunk = chunk;
                    if !usage_present {
                        chunk.usage = None;
                    }
                    if !chunk.choices.is_empty() {
                        first = false;
                        let json = serde_json::to_string(&chunk).unwrap_or_default();
                        yield Ok(Bytes::from(format!("data: {json}\n\n")));
                    }
                }
                if done {
                    break;
                }
            }
        }

        // Flush any unterminated final frame (some upstreams omit the last "\n\n").
        if !buffer.trim().is_empty() {
            let tail = buffer.replace('\r', "");
            for line in tail.lines() {
                if let Some(rest) = line.strip_prefix("data:") {
                    data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
                }
            }
            if !data_lines.is_empty() {
                let data = data_lines.join("\n");
                if let Some(inner) = tr::unpack_sse_frame(&data) {
                    if let Some(gt) = frame_text_of(&inner) {
                        if let Some(err) = version_gate_error(&gt) {
                            yield Err(err);
                            return;
                        }
                    }
                    if let Some(chunk) = tr::stream_chunk_from_gemini(&inner, &model, &id, created, first, tool_index) {
                        if !chunk.choices.is_empty() {
                            let json = serde_json::to_string(&chunk).unwrap_or_default();
                            yield Ok(Bytes::from(format!("data: {json}\n\n")));
                        }
                    }
                }
            }
        }
        yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_error_extracts_status_and_delay() {
        let body = r#"{"error":{"code":429,"message":"Quota exceeded","status":"RESOURCE_EXHAUSTED","details":[{"retryDelay":"17s"}]}}"#;
        let e = parse_error(429, body);
        assert_eq!(e.status_str, "RESOURCE_EXHAUSTED");
        assert!(e.is_quota());
        assert_eq!(e.retry_after_ms, Some(17_000));
    }

    /// `VALIDATION_REQUIRED` means Google wants the human to verify the
    /// account. It arrives as a 403 PERMISSION_DENIED, which used to be read as
    /// "token expired": the pool then refreshed the token, retried, and failed
    /// identically. Two things must hold — it is not an auth/refresh case, and
    /// the URL that fixes it survives parsing.
    #[test]
    fn account_verification_is_terminal_and_keeps_its_url() {
        let body = r#"{"error":{"code":403,"message":"Verify your account to continue.","status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"VALIDATION_REQUIRED","metadata":{"validation_url":"https://accounts.google.com/v3/signin/continue?plt=abc"}}]}}"#;
        let e = parse_error(403, body);
        assert!(
            e.validation_url
                .as_deref()
                .unwrap()
                .starts_with("https://accounts.google.com/v3/signin/continue")
        );
        assert!(e.needs_account_verification());
        assert!(!e.is_auth(), "must not trigger a token refresh");
        assert!(!e.is_retryable(), "must not be retried");
    }

    /// An ordinary 403 (revoked token) stays an auth case so it still refreshes.
    #[test]
    fn plain_403_without_a_validation_url_still_renews() {
        let e = parse_error(403, r#"{"error":{"code":403,"message":"forbidden","status":"PERMISSION_DENIED"}}"#);
        assert!(e.validation_url.is_none());
        assert!(!e.needs_account_verification());
        assert!(e.is_auth());
    }

    #[test]
    fn bad_request_is_not_retryable() {
        let body = r#"{"error":{"message":"bad","status":"INVALID_ARGUMENT"}}"#;
        let e = parse_error(400, body);
        assert!(e.is_bad_request());
        assert!(!e.is_retryable());
    }

    #[tokio::test]
    async fn bridge_emits_frames_then_done() {
        use futures::stream;
        let frames = concat!(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hel\"}]}}]}}\n\n",
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"lo\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":2}}}\n\n",
        );
        let src = stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(frames))]);
        let out: Vec<_> = bridge_gemini_sse(src, "m").collect().await;
        let joined: String = out.into_iter().map(|r| String::from_utf8(r.unwrap().to_vec()).unwrap()).collect();
        assert!(joined.contains("\"Hel\""));
        assert!(joined.contains("\"lo\""));
        assert!(joined.ends_with("data: [DONE]\n\n"));
    }

    /// The real gateway separates SSE frames with CRLF (`\r\n\r\n`), and a
    /// `\r\n\r\n` blank line contains no `\n\n` — so searching for `\n\n`
    /// without normalising first matched nothing and the whole stream collapsed
    /// to a lone `[DONE]`. Text, reasoning and tool calls all vanished.
    #[tokio::test]
    async fn bridge_understands_crlf_framing() {
        use futures::stream;
        let frames = concat!(
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hi\"}]}}]}}\r\n\r\n",
            "data: {\"response\":{\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"f\",\"args\":{},\"id\":\"call_1\"}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":1}}}\r\n\r\n",
        );
        let src = stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from(frames))]);
        let out: Vec<_> = bridge_gemini_sse(src, "m").collect().await;
        let joined: String = out.into_iter().map(|r| String::from_utf8(r.unwrap().to_vec()).unwrap()).collect();
        assert!(joined.contains("\"Hi\""), "text lost under CRLF framing: {joined}");
        assert!(joined.contains("call_1"), "tool call lost under CRLF framing: {joined}");
        assert!(joined.contains("tool_calls"), "finish_reason should be tool_calls: {joined}");
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    #[test]
    fn detects_version_gate() {
        let t = "This version of Antigravity is no longer supported. Please download...";
        assert!(version_gate_error(t).is_some());
        assert!(version_gate_error("hello").is_none());
    }
}
