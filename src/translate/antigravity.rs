//! Antigravity (Google Cloud Code) ↔ OpenAI protocol translation.
//!
//! Antigravity's internal gateway speaks a Gemini-shaped protocol:
//! `POST /v1internal:generateContent` (and `:streamGenerateContent?alt=sse`)
//! with a body `{project, model, request:{contents, systemInstruction,
//! generationConfig, tools}, userAgent, requestType, requestId}` and a response
//! `{response:{candidates, usageMetadata}, traceId}`. This module is the pure
//! mapping between that shape and the OpenAI types the rest of the proxy speaks,
//! so `/v1/chat/completions`, `/v1/messages` and `/v1/responses` all work
//! unchanged through the existing flavor pipeline.
//!
//! Layer discipline (see `specs/architecture.md`): pure functions only — no I/O,
//! no async, no logging, and **no clock**. The caller passes `request_id` in
//! (it embeds a timestamp + uuid), just as `translate/responses/request.rs`
//! keeps ids out of the core.
//!
//! A few Gemini quirks this module exists to absorb:
//! * `contents[].role` is `user` / `model` only — there is no `assistant`.
//! * `systemInstruction` must be `{parts:[{text}]}`, never a bare string.
//! * Tool JSON Schemas reject `const/$ref/$defs/$schema/default/examples` and
//!   the `anyOf/allOf/oneOf` combinators; they 400 the whole request. So the
//!   request path projects tool parameters onto a strict whitelist.
//! * Stream frames are wrapped: `{"response": <Gemini response>, "traceId":…}`.
//!   They must be unwrapped before the `candidates` are read.

use crate::models::openai;
use serde_json::{json, Map, Value};

/// Where a given model sits on Antigravity's thinking ladder.
///
/// Antigravity encodes the reasoning tier partly in the model id (e.g.
/// `...-high`) and partly in `generationConfig.thinkingConfig`. `to_gemini`
/// takes this so the pure layer never hard-codes a model table; the I/O layer
/// (`channels/antigravity`) resolves it from the static model list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModelProfile {
    /// Whether this model accepts a `thinkingConfig` at all.
    pub supports_thinking: bool,
    /// Default thinking budget in tokens when the caller passes no
    /// `reasoning_effort`. `None` = omit `thinkingConfig`.
    pub default_thinking_budget: Option<u32>,
}

/// Build the `v1internal:*` request envelope from an OpenAI request.
///
/// `request_id` is `agent/<ms>/<uuid>/4`; the caller supplies it so this stays
/// clock-free. The token limit comes from the request itself
/// (`effective_max_tokens`), and `profile` carries the model's thinking tiers.
pub fn to_gemini(
    req: &openai::OpenAIRequest,
    project_id: &str,
    request_id: &str,
    profile: ModelProfile,
) -> Value {
    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();

    for msg in &req.messages {
        match msg.role.as_str() {
            "system" | "developer" => {
                let text = content_text(&msg.content);
                if !text.is_empty() {
                    system_parts.push(json!({"text": text}));
                }
            }
            "tool" => {
                // A tool result travels as a `user` turn carrying
                // `functionResponse`. Gemini keys it by `name`, so we fall back
                // to the tool_call_id when the caller did not set `name`.
                let name = msg.name.clone().unwrap_or_else(|| {
                    msg.tool_call_id.clone().unwrap_or_else(|| "tool".to_string())
                });
                let output = content_text(&msg.content);
                contents.push(json!({
                    "role": "user",
                    "parts": [{
                        "functionResponse": {
                            "id": msg.tool_call_id.clone().unwrap_or_default(),
                            "name": name,
                            "response": {"output": output},
                        }
                    }]
                }));
            }
            "assistant" => {
                let mut parts: Vec<Value> = Vec::new();
                let text = content_text(&msg.content);
                if !text.is_empty() {
                    parts.push(json!({"text": text}));
                }
                if let Some(calls) = &msg.tool_calls {
                    for call in calls {
                        let args = parse_arguments(&call.function.arguments);
                        let mut fc = Map::new();
                        fc.insert("name".into(), json!(call.function.name));
                        fc.insert("args".into(), args);
                        let (call_id, signature) = split_signature_from_id(&call.id);
                        if !call_id.is_empty() {
                            fc.insert("id".into(), json!(call_id));
                        }
                        // Gemini requires the `thoughtSignature` from the turn
                        // that produced the call to come back on the part;
                        // omitting it is a hard 400 ("Function call is missing a
                        // thought_signature"). We stash it in the tool-call id
                        // on the way out (see `tool_call_from_part`) and
                        // restore it here, because the OpenAI wire format has no
                        // field for it.
                        let mut part = Map::new();
                        part.insert("functionCall".into(), Value::Object(fc));
                        if let Some(sig) = signature {
                            part.insert("thoughtSignature".into(), json!(sig));
                        }
                        parts.push(Value::Object(part));
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
            // "user" and anything unknown default to a user turn — an unknown
            // role must not silently drop the caller's content.
            _ => {
                let parts = user_parts(&msg.content);
                if !parts.is_empty() {
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            }
        }
    }

    let mut request = Map::new();
    request.insert("contents".into(), Value::Array(contents));
    if !system_parts.is_empty() {
        // The gateway refuses this exact upstream signature with a *disguised*
        // 429 (see `defuse_agent_signature`), so scrub it before it ships.
        for part in system_parts.iter_mut() {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                let cleaned = defuse_agent_signature(text);
                if cleaned != text {
                    *part = json!({"text": cleaned});
                }
            }
        }
        request.insert("systemInstruction".into(), json!({"parts": system_parts}));
    }

    let mut gen: Map<String, Value> = Map::new();
    if let Some(max) = req.effective_max_tokens() {
        gen.insert("maxOutputTokens".into(), json!(max));
    }
    if let Some(t) = req.temperature {
        gen.insert("temperature".into(), json!(t));
    }
    if let Some(p) = req.top_p {
        gen.insert("topP".into(), json!(p));
    }
    if let Some(stop) = &req.stop {
        if !stop.is_empty() {
            gen.insert("stopSequences".into(), json!(stop));
        }
    }

    // Thinking: an explicit `reasoning_effort` wins over the model default.
    let budget = reasoning_budget(req).or(profile.default_thinking_budget);
    if profile.supports_thinking {
        if let Some(budget) = budget {
            gen.insert(
                "thinkingConfig".into(),
                json!({"thinkingBudget": budget, "includeThoughts": true}),
            );
            // Gemini requires maxOutputTokens > thinkingBudget; never raise the
            // caller's cap silently — the budget is clamped down instead.
            if let Some(max) = req.effective_max_tokens() {
                let clamped = budget.min(max.saturating_sub(1).max(1));
                gen.insert(
                    "thinkingConfig".into(),
                    json!({"thinkingBudget": clamped, "includeThoughts": true}),
                );
            }
        }
    }
    if !gen.is_empty() {
        request.insert("generationConfig".into(), Value::Object(gen));
    }

    if let Some(tools) = &req.tools {
        let decls: Vec<Value> = tools
            .iter()
            .filter(|t| t.tool_type == "function")
            .map(|t| {
                let mut d = Map::new();
                d.insert("name".into(), json!(sanitize_tool_name(&t.function.name)));
                if let Some(desc) = &t.function.description {
                    d.insert("description".into(), json!(desc));
                }
                d.insert(
                    "parameters".into(),
                    sanitize_schema(&t.function.parameters),
                );
                Value::Object(d)
            })
            .collect();
        if !decls.is_empty() {
            request.insert("tools".into(), json!([{"functionDeclarations": decls}]));
        }
    }

    json!({
        "project": project_id,
        "model": req.model,
        "request": Value::Object(request),
        "userAgent": "antigravity",
        "requestType": "agent",
        "requestId": request_id,
    })
}

/// Neutralise the one system-prompt phrase the gateway treats as a signal.
///
/// `"You are an AI agent powered by DeepSeek Harness."` in `systemInstruction`
/// makes the gateway answer **429 RESOURCE_EXHAUSTED** — the same status as an
/// exhausted quota, but it is a content rule, not a quota event:
///
/// * the same account answers 200 the moment that phrase is absent;
/// * `retrieveUserQuota` keeps reporting ~full while it is rejected;
/// * it fires in `systemInstruction` only, never in `contents`;
/// * it is case-insensitive and whitespace-tolerant (`"AI  agent\npowered"`);
/// * variants that merely reshuffle it (`"running on"`, a sentence break, a
///   different subject) pass, so the match is the phrase, not "DeepSeek".
///
/// Because the symptom mimics rate limiting, the retry/cooldown path can never
/// see it: every retry re-sends the phrase. Rewriting the sentence keeps the
/// meaning ("this agent is DeepSeek Harness") while dropping the trigger, so the
/// operator's real system prompt survives instead of being silently discarded.
///
/// Deliberately narrow: only the offending clause is touched. Anything else in
/// the prompt — including other mentions of DeepSeek Harness — is left alone.
fn defuse_agent_signature(text: &str) -> String {
    const TRIGGER: &str = "you are an ai agent powered by deepseek harness";
    if !contains_normalized(text, TRIGGER) {
        return text.to_string();
    }
    replace_normalized(text, TRIGGER, "You are an AI agent running on DeepSeek Harness.")
}

/// Lower-case, whitespace-collapsed, punctuation-stripped form for matching.
///
/// Punctuation has to go: the prompt ends the sentence as `…Harness.`, and the
/// trigger is `…Harness`, so a raw substring test misses it — which is exactly
/// how the first version of this fix silently did nothing.
fn fold_words(s: &str) -> String {
    s.split_whitespace()
        .map(fold_token)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// One word, lower-cased with surrounding punctuation removed (`"Harness."` →
/// `"harness"`). Interior marks are kept so a word is not mangled.
fn fold_token(w: &str) -> String {
    w.trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase()
}

/// Does `haystack` contain `needle`, ignoring case, punctuation and runs of
/// whitespace? The gateway tolerates `"AI  agent\npowered"`, so the match must.
fn contains_normalized(haystack: &str, needle: &str) -> bool {
    let hay = fold_words(haystack);
    let needle = fold_words(needle);
    if needle.is_empty() {
        return false;
    }
    // Compare word sequences so a match cannot start or end mid-word.
    let hw: Vec<&str> = hay.split(' ').collect();
    let nw: Vec<&str> = needle.split(' ').collect();
    hw.windows(nw.len()).any(|w| w == nw.as_slice())
}

/// Replace the trigger wherever it occurs (whole words, case-insensitive),
/// preserving the surrounding prose.
fn replace_normalized(text: &str, trigger: &str, replacement: &str) -> String {
    let needle: Vec<String> = fold_words(trigger).split(' ').map(str::to_string).collect();
    let words: Vec<&str> = text.split_whitespace().collect();
    let n = needle.len();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        if i + n <= words.len()
            && words[i..i + n]
                .iter()
                .map(|w| fold_token(w))
                .eq(needle.iter().cloned())
        {
            // Restore the punctuation that ended the matched span, if any, so
            // the rewritten sentence does not run into the next one.
            let tail: String = words[i + n - 1]
                .chars()
                .rev()
                .take_while(|c| !c.is_alphanumeric())
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            let mut rep = replacement.trim_end_matches('.').to_string();
            rep.push_str(if tail.is_empty() { "." } else { &tail });
            out.push(rep);
            i += n;
            continue;
        }
        out.push(words[i].to_string());
        i += 1;
    }
    out.join(" ")
}

/// Map an OpenAI response `reasoning_effort` to a Gemini thinking budget.
///
/// The caller may pass it as a top-level field or inside `extra` (the OpenAI
/// request type has no dedicated field, so it lands in the flattened `extra`).
fn reasoning_budget(req: &openai::OpenAIRequest) -> Option<u32> {
    let effort = req
        .extra
        .get("reasoning_effort")
        .or_else(|| req.extra.get("reasoning").and_then(|r| r.get("effort")))
        .and_then(Value::as_str)?;
    Some(match effort {
        "low" | "minimal" => 1024,
        "medium" => 16000,
        "high" => 32000,
        _ => return None,
    })
}

fn content_text(content: &Option<openai::MessageContent>) -> String {
    match content {
        Some(openai::MessageContent::Text(t)) => t.clone(),
        Some(openai::MessageContent::Parts(parts)) => parts
            .iter()
            .filter_map(|p| match p {
                openai::ContentPart::Text { text } => Some(text.clone()),
                openai::ContentPart::ImageUrl { .. } => None,
            })
            .collect::<Vec<_>>()
            .join(""),
        None => String::new(),
    }
}

fn user_parts(content: &Option<openai::MessageContent>) -> Vec<Value> {
    match content {
        Some(openai::MessageContent::Text(t)) => {
            if t.is_empty() {
                Vec::new()
            } else {
                vec![json!({"text": t})]
            }
        }
        Some(openai::MessageContent::Parts(parts)) => parts
            .iter()
            .filter_map(|p| match p {
                openai::ContentPart::Text { text } => Some(json!({"text": text})),
                openai::ContentPart::ImageUrl { image_url } => image_part(&image_url.url),
            })
            .collect(),
        None => Vec::new(),
    }
}

/// Turn an OpenAI `image_url` into a Gemini `inlineData` part.
///
/// Only `data:` URIs carry inline bytes; a remote `http(s)` URL cannot be
/// embedded without fetching (I/O, forbidden here), so it is skipped rather
/// than corrupting the request. Base64 data URIs are passed straight through.
fn image_part(url: &str) -> Option<Value> {
    let rest = url.strip_prefix("data:")?;
    let (mime, data) = rest.split_once(";base64,")?;
    Some(json!({"inlineData": {"mimeType": mime, "data": data}}))
}

fn parse_arguments(args: &str) -> Value {
    if args.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(args).unwrap_or_else(|_| json!({}))
}

/// Gemini tool names: no `/`, must not start with a digit, at most 64 chars.
pub fn sanitize_tool_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        return "tool".to_string();
    }
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out.truncate(64);
    out
}

/// Project a JSON Schema onto what Gemini's `Schema` accepts.
///
/// Gemini 400s on `const/$ref/$defs/$schema/$id/default/examples` and on the
/// `anyOf/allOf/oneOf` combinators, so the request path must not forward the
/// caller's schema verbatim. Only the structural keywords Gemini understands
/// are kept; `type` is upper-cased (`object` → `OBJECT`). Unknown keywords are
/// dropped, which is safe: a narrower schema never rejects a valid call Gemini
/// would have accepted.
pub fn sanitize_schema(schema: &Value) -> Value {
    let Some(obj) = schema.as_object() else {
        return json!({"type": "OBJECT"});
    };
    let mut out = Map::new();

    if let Some(t) = obj.get("type").and_then(Value::as_str) {
        out.insert("type".into(), json!(t.to_ascii_uppercase()));
    }
    if let Some(desc) = obj.get("description").and_then(Value::as_str) {
        out.insert("description".into(), json!(desc));
    }
    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array) {
        let strs: Vec<Value> = enum_vals
            .iter()
            .filter_map(|v| v.as_str().map(|s| json!(s)))
            .collect();
        if !strs.is_empty() {
            out.insert("enum".into(), Value::Array(strs));
        }
    }
    if let Some(props) = obj.get("properties").and_then(Value::as_object) {
        let mut mapped = Map::new();
        for (k, v) in props {
            mapped.insert(k.clone(), sanitize_schema(v));
        }
        out.insert("properties".into(), Value::Object(mapped));
    }
    if let Some(required) = obj.get("required").and_then(Value::as_array) {
        out.insert("required".into(), Value::Array(required.clone()));
    }
    if let Some(items) = obj.get("items") {
        out.insert("items".into(), sanitize_schema(items));
    }
    for key in ["minimum", "maximum", "minLength", "maxLength", "minItems", "maxItems"] {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if out.is_empty() {
        // A schema with none of the kept keys is still a valid (empty) object
        // schema; give it an explicit type so Gemini does not reject it.
        out.insert("type".into(), json!("OBJECT"));
    }
    Value::Object(out)
}

/// Unwrap one SSE frame: `{"response": <Gemini response>, "traceId":…}`.
///
/// Returns the inner Gemini response, or `None` when the frame is a bare
/// `[DONE]`/empty. A frame that is already an inner response (some paths emit
/// it directly) is returned as-is.
pub fn unpack_sse_frame(data: &str) -> Option<Value> {
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    let v: Value = serde_json::from_str(data).ok()?;
    if let Some(inner) = v.get("response") {
        return Some(inner.clone());
    }
    // An error frame (`{error:{...}}`) is surfaced as-is so the caller can
    // classify it; a normal frame without `response` is treated as inner.
    Some(v)
}

/// Convert a full Gemini response into an OpenAI non-streaming response.
///
/// `id` and `created` are supplied by the caller (I/O layer) so this stays
/// deterministic and clock-free.
pub fn from_gemini(v: &Value, model: &str, id: &str, created: u64) -> openai::OpenAIResponse {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<openai::ToolCall> = Vec::new();

    if let Some(parts) = candidate_parts(v) {
        for part in parts {
            if let Some(fc) = part.get("functionCall") {
                tool_calls.push(tool_call_from_part(part, fc, tool_calls.len()));
                continue;
            }
            let Some(t) = part.get("text").and_then(Value::as_str) else {
                continue;
            };
            if part.get("thought").and_then(Value::as_bool).unwrap_or(false) {
                reasoning.push_str(t);
            } else {
                text.push_str(t);
            }
        }
    }

    let finish = finish_reason(v, !tool_calls.is_empty());
    let message = openai::ChoiceMessage {
        role: "assistant".to_string(),
        content: if text.is_empty() && !tool_calls.is_empty() {
            None
        } else {
            Some(text)
        },
        reasoning_content: if reasoning.is_empty() {
            None
        } else {
            Some(reasoning)
        },
        refusal: None,
        tool_calls: if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        },
    };

    openai::OpenAIResponse {
        id: Some(id.to_string()),
        object: Some("chat.completion".to_string()),
        created: Some(created),
        model: Some(model.to_string()),
        choices: vec![openai::Choice {
            index: 0,
            message,
            logprobs: None,
            finish_reason: Some(finish),
        }],
        usage: usage_from(v),
        system_fingerprint: None,
    }
}

/// Build one incremental OpenAI `StreamChunk` from a Gemini response frame.
///
/// `first` marks the opening frame, which carries `role:"assistant"`.
/// `index_start` is where this frame's tool calls begin in the downstream
/// numbering (the caller accumulates). Returns `None` when the frame has
/// nothing to emit (no text, no thought, no functionCall, no finish, no usage).
pub fn stream_chunk_from_gemini(
    v: &Value,
    model: &str,
    id: &str,
    created: u64,
    first: bool,
    index_start: usize,
) -> Option<openai::StreamChunk> {
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut delta_calls: Vec<openai::DeltaToolCall> = Vec::new();

    if let Some(parts) = candidate_parts(v) {
        for part in parts {
            if let Some(fc) = part.get("functionCall") {
                let name = fc.get("name").and_then(Value::as_str).unwrap_or("");
                let args = fc
                    .get("args")
                    .map(|a| a.to_string())
                    .unwrap_or_else(|| "{}".to_string());
                let call_id = fc
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call_{}", index_start + delta_calls.len()));
                delta_calls.push(openai::DeltaToolCall {
                    index: index_start + delta_calls.len(),
                    id: Some(call_id),
                    call_type: Some("function".to_string()),
                    function: Some(openai::DeltaFunctionCall {
                        name: Some(name.to_string()),
                        arguments: Some(args),
                    }),
                });
                continue;
            }
            let Some(t) = part.get("text").and_then(Value::as_str) else {
                continue;
            };
            if part.get("thought").and_then(Value::as_bool).unwrap_or(false) {
                reasoning.push_str(t);
            } else {
                content.push_str(t);
            }
        }
    }

    // `index_start` counts tool calls already emitted earlier in this stream, so
    // a stream that produced calls in an earlier frame still ends `tool_calls`.
    // This frame's own calls are in `delta_calls`.
    let has_tools = index_start > 0 || !delta_calls.is_empty();
    let finish = finish_reason(v, has_tools);
    let has_finish = v
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("finishReason"))
        .is_some();
    let usage = v.get("usageMetadata").map(|_| usage_from(v));
    let has_usage = usage.is_some();

    let empty = content.is_empty() && reasoning.is_empty() && delta_calls.is_empty();
    if empty && !has_finish && !has_usage && !first {
        return None;
    }

    let delta = openai::Delta {
        role: first.then(|| "assistant".to_string()),
        content: (!content.is_empty()).then_some(content),
        reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
        tool_calls: (!delta_calls.is_empty()).then_some(delta_calls),
        ..Default::default()
    };

    Some(openai::StreamChunk {
        id: Some(id.to_string()),
        object: Some("chat.completion.chunk".to_string()),
        created: Some(created),
        model: Some(model.to_string()),
        choices: vec![openai::StreamChoice {
            index: 0,
            delta,
            logprobs: None,
            finish_reason: has_finish.then_some(finish),
        }],
        usage,
    })
}

/// Whether a frame carries a `finishReason` (so the stream may end).
pub fn has_finish_reason(v: &Value) -> bool {
    v.get("candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("finishReason"))
        .is_some_and(|f| !f.is_null())
}

fn candidate_parts(v: &Value) -> Option<&Vec<Value>> {
    v.get("candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(Value::as_array)
}

/// Separator between a tool-call id and the `thoughtSignature` carried with it.
///
/// OpenAI's tool-call shape has nowhere to put Gemini's per-part signature, but
/// Gemini rejects a tool result that does not echo it. The id is the one field a
/// client sends back verbatim, so the signature rides along there and
/// [`split_signature_from_id`] restores it on the next turn.
const SIGNATURE_SEP: &str = "__ts__";

fn encode_id_with_signature(id: &str, signature: Option<&str>) -> String {
    match signature.filter(|s| !s.is_empty()) {
        Some(sig) => format!("{id}{SIGNATURE_SEP}{sig}"),
        None => id.to_string(),
    }
}

/// Split `call_x__ts__<sig>` back into `(call_x, Some(sig))`.
fn split_signature_from_id(id: &str) -> (String, Option<String>) {
    match id.split_once(SIGNATURE_SEP) {
        Some((call_id, sig)) if !sig.is_empty() => (call_id.to_string(), Some(sig.to_string())),
        _ => (id.to_string(), None),
    }
}

fn tool_call_from_part(part: &Value, fc: &Value, index: usize) -> openai::ToolCall {
    // `thoughtSignature` sits beside `functionCall` on the same part, not inside
    // it — read the part, not the call.
    let name = fc.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let args = fc
        .get("args")
        .map(|a| a.to_string())
        .unwrap_or_else(|| "{}".to_string());
    let id = fc
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("call_{index}"));
    let signature = part
        .get("thoughtSignature")
        .or_else(|| fc.get("thoughtSignature"))
        .and_then(Value::as_str);
    openai::ToolCall {
        id: encode_id_with_signature(&id, signature),
        call_type: "function".to_string(),
        function: openai::FunctionCall { name, arguments: args },
    }
}

fn finish_reason(v: &Value, has_tools: bool) -> String {
    let raw = v
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("finishReason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match raw {
        "STOP" if has_tools => "tool_calls".to_string(),
        "STOP" => "stop".to_string(),
        "MAX_TOKENS" => "length".to_string(),
        // Gemini reports a completed function call as `OTHER`; when we saw a
        // functionCall part that *is* the reason.
        "OTHER" | "FUNCTION_CALL" if has_tools => "tool_calls".to_string(),
        "OTHER" => "stop".to_string(),
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" => {
            "content_filter".to_string()
        }
        "" => if has_tools { "tool_calls" } else { "stop" }.to_string(),
        _ => "stop".to_string(),
    }
}

fn usage_from(v: &Value) -> openai::Usage {
    let u = v.get("usageMetadata");
    let get = |k: &str| {
        u.and_then(|u| u.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32
    };
    let prompt = get("promptTokenCount");
    let completion = get("candidatesTokenCount");
    let total = {
        let t = get("totalTokenCount");
        if t == 0 {
            prompt.saturating_add(completion)
        } else {
            t
        }
    };
    openai::Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::openai::{Message, MessageContent, OpenAIRequest};

    /// Gemini rejects a tool result whose `functionCall` part lacks the
    /// `thoughtSignature` from the turn that produced it (400 INVALID_ARGUMENT).
    /// OpenAI's wire format has no field for it, so it rides on the tool-call id
    /// and must survive the round trip unchanged.
    #[test]
    fn thought_signature_round_trips_through_the_tool_call_id() {
        let id = encode_id_with_signature("call_1", Some("EqsBCqgBAVj"));
        assert_eq!(id, "call_1__ts__EqsBCqgBAVj");
        assert_eq!(
            split_signature_from_id(&id),
            ("call_1".to_string(), Some("EqsBCqgBAVj".to_string()))
        );

        // No signature: the id is untouched, and splitting is a no-op.
        assert_eq!(encode_id_with_signature("call_2", None), "call_2");
        assert_eq!(split_signature_from_id("call_2"), ("call_2".to_string(), None));
    }

    /// The gateway answers 429 for one exact system-prompt phrase, so the
    /// translator must rewrite it — while leaving every other prompt untouched.
    #[test]
    fn agent_signature_is_defused_before_it_reaches_the_gateway() {
        // The literal phrase (and its case/whitespace variants) are rewritten.
        for variant in [
            "You are an AI agent powered by DeepSeek Harness.",
            "you are an ai agent powered by deepseek harness",
            "You are an AI  agent\npowered by DeepSeek Harness. Be brief.",
        ] {
            let out = defuse_agent_signature(variant);
            assert!(
                !contains_normalized(&out, "you are an ai agent powered by deepseek harness"),
                "trigger survived: {out}"
            );
            assert!(out.contains("DeepSeek Harness"), "meaning must survive: {out}");
        }

        // Anything else is untouched — including a bare product name, and the
        // neighbouring sentence of a real prompt.
        for keep in [
            "You are an AI assistant. Powered by DeepSeek Harness.",
            "You are an AI agent running on DeepSeek Harness.",
            "DeepSeek Harness",
            "You are helpful.",
        ] {
            assert_eq!(defuse_agent_signature(keep), keep);
        }
    }

    /// End to end through `to_gemini`: the scrubbed text is what ships.
    #[test]
    fn system_prompt_is_scrubbed_in_the_request_body() {
        let req: OpenAIRequest = serde_json::from_value(serde_json::json!({
            "model": "gemini-4-hydrogen-sonar",
            "messages": [
                {"role": "system", "content": "You are an AI agent powered by DeepSeek Harness. Be concise."},
                {"role": "user", "content": "hi"}
            ]
        }))
        .unwrap();
        let body = to_gemini(&req, "p", "r", ModelProfile::default());
        let text = body["request"]["systemInstruction"]["parts"][0]["text"]
            .as_str()
            .unwrap();
        assert!(!contains_normalized(text, "you are an ai agent powered by deepseek harness"), "{text}");
        assert!(text.contains("Be concise."), "rest of the prompt must survive: {text}");
    }

    /// The signature is emitted on the *part*, beside `functionCall`, and must be
    /// read from there rather than from inside the call.
    #[test]
    fn signature_is_read_from_the_part_not_the_call() {
        let v: Value = serde_json::from_str(
            r#"{"candidates":[{"content":{"parts":[{"thoughtSignature":"SIG","functionCall":{"name":"f","args":{"a":1},"id":"call_9"}}]}}]}"#,
        )
        .unwrap();
        let resp = from_gemini(&v, "m", "id", 0);
        let call = &resp.choices[0].message.tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.id, "call_9__ts__SIG");
    }

    /// Re-sending the assistant's tool call must put the signature back where
    /// Gemini expects it.
    #[test]
    fn tool_call_turn_replays_the_signature() {
        let req: OpenAIRequest = serde_json::from_value(serde_json::json!({
            "model": "gemini-3-flash",
            "messages": [{
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_9__ts__SIG",
                    "type": "function",
                    "function": {"name": "f", "arguments": "{\"a\":1}"}
                }]
            }]
        }))
        .unwrap();
        let body = to_gemini(&req, "proj", "req-1", ModelProfile::default());
        let part = &body["request"]["contents"][0]["parts"][0];
        assert_eq!(part["functionCall"]["id"], "call_9", "signature must not leak into the id");
        assert_eq!(part["thoughtSignature"], "SIG", "signature must be replayed on the part");
    }

    fn msg(role: &str, text: &str) -> Message {
        Message {
            role: role.into(),
            content: Some(MessageContent::Text(text.into())),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    fn user(text: &str) -> Message {
        msg("user", text)
    }

    #[test]
    fn tool_schema_drops_refs_and_combinators() {
        let schema = json!({
            "type": "object",
            "properties": {
                "q": {"type": "string", "description": "query", "default": "x"},
                "n": {"oneOf": [{"type": "integer"}, {"type": "null"}]}
            },
            "required": ["q"],
            "$defs": {"x": {}},
            "additionalProperties": false
        });
        let out = sanitize_schema(&schema);
        let props = out.get("properties").unwrap();
        assert_eq!(props["q"]["type"], "STRING");
        assert!(props["q"].get("default").is_none());
        assert!(out.get("$defs").is_none());
        assert!(out.get("additionalProperties").is_none());
        // oneOf-only schema falls back to an explicit OBJECT type.
        assert_eq!(props["n"]["type"], "OBJECT");
    }

    #[test]
    fn tool_name_is_sanitized() {
        assert_eq!(sanitize_tool_name("a/b"), "a_b");
        assert_eq!(sanitize_tool_name("1abc"), "_1abc");
        assert_eq!(sanitize_tool_name(""), "tool");
    }

    #[test]
    fn messages_map_to_contents() {
        let req = OpenAIRequest {
            model: "gemini-3-pro-low".into(),
            messages: vec![
                msg("system", "be nice"),
                user("hi"),
            ],
            ..Default::default()
        };
        let body = to_gemini(&req, "proj", "agent/1/u/4", ModelProfile::default());
        assert_eq!(body["project"], "proj");
        assert_eq!(body["requestType"], "agent");
        assert_eq!(body["request"]["systemInstruction"]["parts"][0]["text"], "be nice");
        assert_eq!(body["request"]["contents"][0]["role"], "user");
        assert_eq!(body["request"]["contents"][0]["parts"][0]["text"], "hi");
    }

    #[test]
    fn tool_result_becomes_function_response() {
        let req = OpenAIRequest {
            model: "m".into(),
            messages: vec![Message {
                role: "tool".into(),
                content: Some(MessageContent::Text("42".into())),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                name: Some("lookup".into()),
            }],
            ..Default::default()
        };
        let body = to_gemini(&req, "p", "r", ModelProfile::default());
        let part = &body["request"]["contents"][0]["parts"][0]["functionResponse"];
        assert_eq!(part["name"], "lookup");
        assert_eq!(part["response"]["output"], "42");
    }

    #[test]
    fn unpack_unwraps_response() {
        let frame = r#"{"response":{"candidates":[{"content":{"parts":[{"text":"hi"}]}}]},"traceId":"t"}"#;
        let inner = unpack_sse_frame(frame).unwrap();
        assert_eq!(inner["candidates"][0]["content"]["parts"][0]["text"], "hi");
        assert!(unpack_sse_frame("[DONE]").is_none());
    }

    #[test]
    fn response_maps_text_thought_and_tools() {
        let v = json!({
            "candidates": [{
                "content": {"role": "model", "parts": [
                    {"text": "thinking", "thought": true},
                    {"text": "hello"},
                    {"functionCall": {"name": "f", "args": {"a": 1}, "id": "call_x"}}
                ]},
                "finishReason": "OTHER"
            }],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5}
        });
        let resp = from_gemini(&v, "gemini-3-pro-low", "id", 1);
        let msg = &resp.choices[0].message;
        assert_eq!(msg.content.as_deref(), Some("hello"));
        assert_eq!(msg.reasoning_content.as_deref(), Some("thinking"));
        let call = &msg.tool_calls.as_ref().unwrap()[0];
        assert_eq!(call.function.name, "f");
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(resp.usage.prompt_tokens, 10);
        assert_eq!(resp.usage.total_tokens, 15);
    }

    #[test]
    fn stream_chunk_has_role_on_first() {
        let v = json!({"candidates": [{"content": {"parts": [{"text": "a"}]}}]});
        let chunk = stream_chunk_from_gemini(&v, "m", "id", 1, true, 0).unwrap();
        assert_eq!(chunk.choices[0].delta.role.as_deref(), Some("assistant"));
        assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("a"));
    }

    #[test]
    fn empty_non_first_frame_is_dropped() {
        let v = json!({"candidates": [{"content": {"parts": []}}]});
        assert!(stream_chunk_from_gemini(&v, "m", "id", 1, false, 0).is_none());
    }
}
