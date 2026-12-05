//! Minimal Doubao Work chat: one request in, one aggregated reply out.
//!
//! The upstream (`POST https://www.doubao.com/chat/completion?<query>`) is a
//! proprietary SSE protocol, not OpenAI. This module bridges the narrowest
//! useful slice: it flattens the OpenAI `messages` into one prompt, sends the
//! `content_block` body the desktop client uses, reads the SSE stream, and
//! returns the answer text as an [`openai::OpenAIResponse`]. The proxy then
//! serves it through the same flavor translation every provider uses.
//!
//! Protocol facts (verified against the live endpoint and the
//! `doubaowork2api` reference): identity is `sessionid` cookies + `device_id`
//! (= `user_unique_id`) + `web_id` as query params; there is **no** anti-bot
//! signature to compute. Only visible answer text is extracted; reasoning
//! blocks (block_type 10040) are ignored.
//!
//! ## Tool calling
//!
//! The upstream has no native OpenAI `tools` field, so tools are bridged over
//! plain text (the `doubaowork2api` `tool_bridge` protocol): the tool
//! declarations become a system instruction, history `tool_calls`/`tool`
//! messages render as JSON, and the model is asked to answer a call with a
//! single `{"type":"tool_calls","tool_calls":[...]}` envelope, which
//! [`parse_tool_response`] turns back into OpenAI `tool_calls`. A tool-enabled
//! turn always starts a fresh Doubao conversation, because the upstream would
//! otherwise replay its own prior answers (tool envelopes) as context.

use crate::channels::DoubaoCredential;
use crate::models::openai;
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Upstream host. Overridable for testing via `PROXY_DOUBAO_UPSTREAM`.
const DEFAULT_UPSTREAM: &str = "https://www.doubao.com";
/// Default bot id for the desktop client's default assistant.
const DEFAULT_BOT_ID: &str = "7338286299411103781";

fn upstream_base() -> String {
    crate::env::non_empty("PROXY_DOUBAO_UPSTREAM").unwrap_or_else(|| DEFAULT_UPSTREAM.to_string())
}

/// Compact JSON (no escaped unicode) for the text-only tool protocol.
fn compact_json(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// Render the tool declarations as a strict text protocol the upstream model
/// can follow. Mirrors `doubaowork2api`'s `tool_bridge.render_tool_instructions`:
/// the model must answer a call with exactly one JSON envelope and no prose.
fn render_tool_instructions(req: &openai::OpenAIRequest) -> String {
    let Some(tools) = req.tools.as_ref().filter(|t| !t.is_empty()) else {
        return String::new();
    };
    let choice = match req.tool_choice.as_ref() {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(o)) if o.get("type").and_then(|v| v.as_str()) == Some("function") => {
            format!("function:{}", o.get("function").and_then(|f| f.get("name")).and_then(|v| v.as_str()).unwrap_or(""))
        }
        _ => "auto".to_string(),
    };
    let choice = choice.as_str();
    if choice == "none" {
        return String::new();
    }
    let mode = match choice {
        "required" => "Tool choice is required: you must return at least one tool call.".to_string(),
        _ if choice.starts_with("function:") => format!(
            "Tool choice is fixed: you must call only {} exactly once.",
            &choice["function:".len()..]
        ),
        _ => "Tool choice is auto: call one or more tools only when they are needed; otherwise answer normally.".to_string(),
    };
    let declarations: Vec<Value> = tools
        .iter()
        .map(|t| {
            let mut f = json!({
                "name": t.function.name,
                "description": t.function.description,
                "parameters": t.function.parameters,
            });
            if t.function.description.is_none() {
                f.as_object_mut().unwrap().remove("description");
            }
            json!({ "type": "function", "function": f })
        })
        .collect();
    format!(
        "TOOL CALLING PROTOCOL\nThe tools below are the only tools you may call. Tool execution is performed by the caller; never claim that a tool has already run.\n{mode}\nParallel tool calls are allowed, with at most 16 calls in one response.\nTo call tools, return exactly one JSON object and no Markdown fence, commentary, or text outside it. Use this exact shape:\n{{\"type\":\"tool_calls\",\"tool_calls\":[{{\"name\":\"<declared function name>\",\"arguments\":\"<JSON object string>\"}}],\"content\":null}}\nEach arguments value must be a JSON-encoded object string, not a JSON object. If there is no call, return ordinary text and do not emit the envelope. Never invent a tool name or call a tool not listed below.\nThis rule is absolute: never invent a tool name.\nDeclared functions:\n{}",
        compact_json(&Value::Array(declarations)),
    )
}

/// Render assistant/tool history messages as JSON so the model knows which
/// calls it made and what the caller answered.
fn render_tool_message(m: &openai::Message) -> Option<String> {
    match m.role.as_str() {
        "tool" => {
            let id = m.tool_call_id.clone().unwrap_or_default();
            Some(compact_json(&json!({
                "type": "tool_result",
                "tool_call_id": id,
                "name": m.name,
                "content": message_text(m),
            })))
        }
        "assistant" if m.tool_calls.as_ref().is_some_and(|c| !c.is_empty()) => {
            let calls: Vec<Value> = m
                .tool_calls
                .as_ref()
                .unwrap()
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "type": "function",
                        "function": {
                            "name": c.function.name,
                            "arguments": c.function.arguments,
                        },
                    })
                })
                .collect();
            Some(compact_json(&json!({ "type": "tool_calls", "tool_calls": calls })))
        }
        _ => None,
    }
}

/// Flatten OpenAI messages into a single labelled prompt the model expects.
fn render_prompt(messages: &[openai::Message], tools_preamble: &str) -> String {
    let mut out = String::new();
    let mut system = Vec::new();
    if !tools_preamble.is_empty() {
        system.push(tools_preamble.to_string());
    }
    for m in messages {
        let text = render_tool_message(m).unwrap_or_else(|| message_text(m));
        match m.role.as_str() {
            "system" | "developer" => system.push(text),
            "assistant" => out.push_str(&format!("Assistant: {text}\n")),
            "user" => out.push_str(&format!("User: {text}\n")),
            "tool" => out.push_str(&format!("Tool: {text}\n")),
            _ => out.push_str(&format!("User: {text}\n")),
        }
    }
    if system.is_empty() {
        out
    } else {
        format!("System instructions:\n{}\n\n{}", system.join("\n"), out)
    }
}

fn message_text(m: &openai::Message) -> String {
    match &m.content {
        Some(openai::MessageContent::Text(s)) => s.clone(),
        Some(openai::MessageContent::Parts(parts)) => parts
            .iter()
            .filter_map(|p| match p {
                openai::ContentPart::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        None => String::new(),
    }
}

/// Deduplicate cookies, preferring the doubao.com domains, and build one
/// `Cookie` header value plus the CSRF token.
fn cookie_header(cred: &DoubaoCredential) -> (String, String) {
    let mut by: BTreeMap<String, (i32, String)> = BTreeMap::new();
    for c in &cred.cookies {
        if c.value.is_empty() {
            continue;
        }
        let rank = if c.domain.contains("www.doubao.com") {
            3
        } else if c.domain.contains("doubao.com") {
            2
        } else {
            1
        };
        let v: String = c
            .value
            .chars()
            .filter(|ch| ch.is_ascii_graphic() || *ch == ' ')
            .collect();
        let e = by.entry(c.name.clone()).or_insert((0, String::new()));
        if rank >= e.0 {
            *e = (rank, v);
        }
    }
    let cookie = by
        .iter()
        .map(|(k, (_, v))| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    let csrf = by
        .get("passport_csrf_token")
        .map(|(_, v)| v.clone())
        .filter(|v| !v.is_empty())
        .or_else(|| by.get("passport_csrf_token_default").map(|(_, v)| v.clone()))
        .unwrap_or_default();
    (cookie, csrf)
}

/// Build the sorted query string the endpoint requires.
fn build_query(cred: &DoubaoCredential, cookie: &str) -> String {
    let device_id = cred.uid.clone();
    // `fp` mirrors the client: the account fingerprint, else the s_v_web_id
    // cookie, else a device-derived fallback.
    let fp = cookie
        .split("; ")
        .find_map(|kv| kv.strip_prefix("s_v_web_id=").map(str::to_string))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("verify_{device_id}"));
    let mut params: Vec<(String, String)> = vec![
        ("aid".into(), "1044603".into()),
        ("real_aid".into(), "1044603".into()),
        ("device_id".into(), device_id.clone()),
        ("tea_uuid".into(), device_id),
        ("web_id".into(), cred.web_id.clone()),
        ("device_platform".into(), "web".into()),
        ("doubao_device_platform".into(), "desktop".into()),
        ("language".into(), "zh".into()),
        ("region".into(), "CN".into()),
        ("sys_region".into(), "CN".into()),
        ("pkg_type".into(), "release_version".into()),
        ("version_code".into(), "20800".into()),
        ("pc_version".into(), "2.39.7".into()),
        ("doubao_pc_version".into(), "2.39.7".into()),
        ("runtime".into(), "web".into()),
        ("runtime_version".into(), "3.45.3".into()),
        ("samantha_web".into(), "1".into()),
        ("web_platform".into(), "desktop".into()),
        ("use-olympus-account".into(), "1".into()),
        ("client_platform".into(), "pc_client".into()),
        ("chromium_version".into(), "147.0.7727.149".into()),
        ("channel".into(), "win".into()),
        ("fp".into(), fp),
        ("web_tab_id".into(), random_uuid()),
        ("tz_name".into(), "Asia/Shanghai".into()),
    ];
    params.sort();
    params
        .into_iter()
        .map(|(k, v)| format!("{k}={}", urlencode(&v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn random_uuid() -> String {
    let b: [u8; 16] = rand::random();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-a{:01x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], (b[6] & 0x0f), b[7], (b[8] & 0x0f), b[9],
        b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Build the upstream `content_block` request body for one user turn.
///
/// Mirrors the desktop client's payload: the router needs
/// `conversation_init_ext` (model selection + reasoning) and
/// `general_task_param` or it falls back to "出了问题，请稍后重试".
fn build_body(prompt: &str, model: &str, device_id: &str, conv: Option<&ReusableConv>) -> serde_json::Value {
    // Reuse the caller's existing conversation when we have one: keep the same
    // conversation/section ids and tell the server not to create a new one.
    let reuse = conv.filter(|c| !c.conversation_id.is_empty());
    let conversation_id = reuse.map(|c| c.conversation_id.clone()).unwrap_or_else(|| "0".into());
    let last_section_id = reuse.map(|c| c.section_id.clone()).unwrap_or_default();
    let last_message_index = reuse.map(|c| json!(c.last_message_index)).unwrap_or(serde_json::Value::Null);
    let need_create = reuse.is_none();
    let model_key = map_model(model);
    let local_message_id = format!("msg_{}", short_rand());
    let workspace = "/tmp/doubao-workspace";
    let effort = 4;
    let task_param = json!({
        "runtime_type": 2,
        "sandbox_auth_type": 1,
        "device_name": "Mac",
        "folder_name": "",
        "local_app_id": "1044603",
        "local_device_id": device_id,
        "workspace": workspace,
    });
    let general_task_param = json!({
        "action": 0,
        "thread_local_message_id": [local_message_id],
        "client_option": {
            "enable_sandbox": true,
            "os": "Linux",
            "shared_folder_path": [workspace],
            "workspace": workspace,
            "sandbox_auth_type": 1,
        },
        "runtime_type": 2,
        "agent_task_param": task_param,
        "server_do_compare": true,
    });
    let task_json = serde_json::to_string(&task_param).unwrap_or_default();
    let general_json = serde_json::to_string(&general_task_param).unwrap_or_default();

    json!({
        "client_meta": {
            "local_conversation_id": format!("local_{}", short_rand()),
            "conversation_id": conversation_id,
            "bot_id": DEFAULT_BOT_ID,
            "last_section_id": last_section_id,
            "last_message_index": last_message_index,
        },
        "messages": [{
            "local_message_id": local_message_id,
            "message_status": 0,
            "content_block": [{
                "block_type": 10000,
                "content": {
                    "text_block": {"text": prompt, "icon_url": "", "icon_url_dark": "", "summary": ""},
                    "pc_event_block": ""
                },
                "block_id": format!("blk_{}", short_rand()),
                "parent_id": "",
                "meta_info": [],
                "extra_info": {},
                "append_fields": []
            }]
        }],
        "option": {
            "send_message_scene": "",
            "create_time_ms": crate::util::unix_millis(),
            "collect_id": "",
            "is_audio": false,
            "answer_with_suggest": false,
            "agent_mode": 1,
            "tts_switch": false,
            "need_deep_think": 10001,
            "click_clear_context": false,
            "from_suggest": false,
            "is_regen": false,
            "is_replace": false,
            "is_from_click_option": false,
            "is_from_click_softlink": false,
            "disable_sse_cache": false,
            "select_text_action": "",
            "is_select_text": false,
            "resend_for_regen": false,
            "scene_type": 0,
            "unique_key": random_uuid(),
            "start_seq": 0,
            "need_create_conversation": need_create,
            "conversation_init_option": {"project_id": "", "need_ack_conversation": need_create},
            "conversation_init_ext": {
                "agent_task_param": task_json,
                "model_item_key": model_key,
                "reasoning_effort": effort.to_string(),
                "mode_id": "3",
            },
            "regen_query_id": [],
            "edit_query_id": [],
            "regen_instruction": "",
            "no_replace_for_regen": false,
            "message_from": 0,
            "shared_app_name": "",
            "shared_app_id": "",
            "sse_recv_event_options": {"support_chunk_delta": true},
            "support_lazy_fetch_stream": true,
            "is_ai_playground": false,
            "is_old_user": true,
            "general_task_param": general_task_param,
            "recovery_option": {
                "is_recovery": false,
                "req_create_time_sec": (crate::util::unix_millis() / 1000),
                "append_sse_event_scene": 0,
            },
            "message_storage_type": 0,
            "related_deleted_message_ids": {},
            "connector_info_list": [],
            "model_config": {"model_item_key": model_key, "reasoning_effort": effort},
            "aggregate_params": {
                "mention_skill_list": "[]",
                "mention_plugin_list": "[]",
                "mention_ext": "[{}]",
                "conversation_mode": "",
                "mode_id": "3",
                "model_item_key": model_key,
                "agent_mode": "1",
                "reasoning_effort": effort.to_string(),
                "provider_id": "",
            },
        },
        "user_context": [],
        "ext": {
            "general_task_param": general_json,
            "use_deep_think": "10001",
            "agent_mode": "1",
            "conversation_init_option": serde_json::json!({"project_id":"","need_ack_conversation":need_create}).to_string(),
            "sub_conv_firstmet_type": "1",
            "collection_id": "",
            "is_finish": "1",
            "commerce_credit_config_enable": "0",
        }
    })
}

/// Map a client-facing model id to a Doubao `model_item_key`. Unknown ids fall
/// back to the default desktop model so the request still routes.
/// Map a client-facing model name to Doubao's `model_item_key`.
///
/// The fetched model list (and the channel picker) hands clients the real
/// upstream key as `id`, so a key that already matches the menu shape is passed
/// through unchanged — that is what makes picking Kimi K3 vs K3.1 vs K3.1 Pro
/// actually select the right one. Friendly aliases still fuzzy-map.
fn map_model(model: &str) -> String {
    let m = model.trim();
    // Already an upstream key the menu uses (numeric ids, or `person-*`/`seed-*`
    // / `<name>-<ver>`): forward as-is.
    let looks_like_key = !m.is_empty()
        && m.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '+'))
        && (m.chars().all(|c| c.is_ascii_digit())
            || m.starts_with("person-")
            || m.starts_with("seed-"));
    if looks_like_key {
        return m.to_string();
    }
    let l = m.to_ascii_lowercase();
    if l.contains("lite") {
        "seed-lite-7b".to_string()
    } else if l.contains("kimi") {
        "person-kimi-k3-1-pro-261111".to_string()
    } else {
        // Default, and the fallback for any unrecognised name.
        "person-deepseek-v4-1-flash-261017".to_string()
    }
}

fn short_rand() -> String {
    format!("{:016x}", rand::random::<u64>())
}

/// Extract visible answer text from one parsed SSE event.
///
/// Returns `Some(full_text)` when the event carries a complete message snapshot
/// (FULL_MSG_NOTIFY with the assistant's text_block), or `Some(delta)` for a
/// CHUNK_DELTA. Reasoning blocks (10040) are ignored.
fn text_from_event(event: &str, data: &serde_json::Value) -> Option<String> {
    match event {
        "STREAM_MSG_NOTIFY" => {
            // `content.content_block[]` carries the streaming assistant text.
            let blocks = data.get("content")?.get("content_block")?.as_array()?;
            Some(blocks_text(blocks))
        }
        "FULL_MSG_NOTIFY" => {
            let message = data.get("message")?;
            // user_type 2 = assistant; 1 is the caller's own echo.
            if message.get("user_type").and_then(|v| v.as_i64()) != Some(2) {
                return None;
            }
            // `content_block` (array) or `content` (JSON string) both occur.
            if let Some(blocks) = message.get("content_block").and_then(|v| v.as_array()) {
                return Some(blocks_text(blocks));
            }
            if let Some(s) = message.get("content").and_then(|v| v.as_str()) {
                if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(s) {
                    return Some(blocks_text(&arr));
                }
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
            None
        }
        "CHUNK_DELTA" => data.get("text").and_then(|v| v.as_str()).map(str::to_string),
        "STREAM_CHUNK" => {
            // Incremental patches: `patch_op[]` where `patch_object == 1`
            // (message body) and `patch_value.content_block[].text_block.text`
            // holds the newly streamed text. Other patch objects (tss, ext,
            // elapsed) carry no answer text.
            let ops = data.get("patch_op")?.as_array()?;
            let mut out = String::new();
            for op in ops {
                if op.get("patch_object").and_then(|v| v.as_i64()) != Some(1) {
                    continue;
                }
                if let Some(blocks) = op
                    .get("patch_value")
                    .and_then(|p| p.get("content_block"))
                    .and_then(|b| b.as_array())
                {
                    out.push_str(&blocks_text(blocks));
                }
            }
            (!out.is_empty()).then_some(out)
        }
        _ => None,
    }
}

/// POST a JSON body to a Doubao `alice` metadata endpoint for this account and
/// return the parsed JSON. Used by quota / daily check-in, which share the same
/// auth (cookies + csrf + query) as chat but live under `/alice/...`.
pub async fn alice_post(
    cred: &DoubaoCredential,
    path: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let client = reqwest::Client::new();
    let (cookie, csrf) = cookie_header(cred);
    let url = format!("{}{}?{}", upstream_base(), path, build_query(cred, &cookie));
    let mut builder = client
        .post(&url)
        .header("cookie", &cookie)
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .header("origin", upstream_base())
        .header("referer", format!("{}/chat/", upstream_base()))
        .header("agw-js-conv", "str")
        .header("user-agent", crate::channels::doubao::DOUBAO_WORK_USER_AGENT)
        .json(&body)
        .timeout(std::time::Duration::from_secs(25));
    if !csrf.is_empty() {
        builder = builder.header("x-tt-passport-csrf-token", csrf);
    }
    let resp = builder.send().await.map_err(|e| format!("豆包元数据请求失败: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("豆包元数据接口 {}: {}", status.as_u16(), truncate(&text, 200)));
    }
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("元数据响应格式错误: {e}"))?;
    // Business error code inside a 200 body.
    if let Some(code) = v.get("code").and_then(|c| c.as_i64()) {
        if code != 0 {
            let msg = v.get("msg").or_else(|| v.get("message")).and_then(|m| m.as_str()).unwrap_or("");
            return Err(format!("豆包元数据错误 {code}: {msg}"));
        }
    }
    Ok(v)
}

fn blocks_text(blocks: &[serde_json::Value]) -> String {
    let mut out = String::new();
    for block in blocks {
        if block.get("block_type").and_then(|v| v.as_i64()) != Some(10000) {
            continue;
        }
        if let Some(text) = block
            .get("content")
            .and_then(|c| c.get("text_block"))
            .and_then(|t| t.get("text"))
            .and_then(|v| v.as_str())
        {
            out.push_str(text);
        }
    }
    out
}

/// Fetch the account's live model menu (name, upstream key, credit ratio).
///
/// Doubao has no OpenAI `/models`; the desktop client reads
/// `POST /alice/slot/action_bar_v3/brief_list`, which returns the model menu
/// under `entry_list[].active_switch_conf.menu_conf_v2.model_list.item_list`.
/// Each entry carries `model_item_key` (the upstream key), `name`, and a
/// `tag_list` whose text is the credit ratio (`0.80x`, `限时优惠 0.01x`) or a
/// free badge (`小额免费`). We parse that shape tolerantly (the tree nests
/// several views) and dedupe by key.
pub async fn fetch_models(cred: &DoubaoCredential) -> Result<Vec<serde_json::Value>, String> {
    let client = reqwest::Client::new();
    let (cookie, csrf) = cookie_header(cred);
    let url = format!(
        "{}/alice/slot/action_bar_v3/brief_list?{}",
        upstream_base(),
        build_query(cred, &cookie)
    );
    let body = json!({ "language_code": "zh", "bot_id": DEFAULT_BOT_ID });
    let mut builder = client
        .post(&url)
        .header("cookie", &cookie)
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .header("origin", upstream_base())
        .header("referer", format!("{}/chat/", upstream_base()))
        .header("agw-js-conv", "str")
        .header("user-agent", crate::channels::doubao::DOUBAO_WORK_USER_AGENT)
        .json(&body)
        .timeout(std::time::Duration::from_secs(25));
    if !csrf.is_empty() {
        builder = builder.header("x-tt-passport-csrf-token", csrf);
    }
    let resp = builder.send().await.map_err(|e| format!("拉取模型失败: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("豆包模型接口 {}: {}", status.as_u16(), truncate(&text, 200)));
    }
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("模型响应格式错误: {e}"))?;

    let mut items = Vec::new();
    collect_model_items(&v, &mut items);
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for it in items {
        let key = it.get("model_item_key").and_then(|x| x.as_str()).unwrap_or("");
        if key.is_empty() || !seen.insert(key.to_string()) {
            continue;
        }
        let name = it.get("name").and_then(|x| x.as_str()).unwrap_or("");
        let tags: Vec<String> = it
            .get("tag_list")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.get("text").and_then(|x| x.as_str()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let (ratio, badge) = parse_price(&tags);
        let mut obj = json!({ "id": key, "name": name });
        if let Some((num, disp)) = ratio {
            obj["points_ratio"] = json!(num);
            if let Some(b) = disp {
                obj["free_badge"] = json!(b);
            }
        } else if let Some(b) = badge {
            obj["free_badge"] = json!(b);
        }
        out.push(obj);
    }
    if out.is_empty() {
        return Err("豆包模型接口未返回可解析的模型".into());
    }
    Ok(out)
}

/// Recursively collect every object that has both `model_item_key` and `name`.
fn collect_model_items<'a>(v: &'a serde_json::Value, out: &mut Vec<&'a serde_json::Value>) {
    match v {
        serde_json::Value::Array(a) => a.iter().for_each(|x| collect_model_items(x, out)),
        serde_json::Value::Object(o) => {
            let has_key = o.get("model_item_key").and_then(|x| x.as_str()).map(|s| !s.is_empty());
            let has_name = o.get("name").and_then(|x| x.as_str()).is_some();
            if has_key == Some(true) && has_name {
                out.push(v);
            }
            o.values().for_each(|x| collect_model_items(x, out));
        }
        _ => {}
    }
}

/// Parse `tag_list` text into a credit ratio and/or a free badge.
///
/// `0.80x` / `限时优惠 0.01x` → `(Some(0.80), None)`; `小额免费` / `免费` →
/// `(None, Some("小额免费"))`. A ratio tag also yields a badge when it carries
/// extra words (`限时优惠 0.01x`), so the "限时" context is not lost.
fn parse_price(tags: &[String]) -> (Option<(f64, Option<String>)>, Option<String>) {
    for t in tags {
        if let Some(x_pos) = t.find('x') {
            let digits: String = t[..x_pos]
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if let Ok(n) = digits.parse::<f64>() {
                let prefix: String = t[..x_pos].chars().take_while(|c| !c.is_ascii_digit()).collect();
                let prefix = prefix.trim();
                let badge = (!prefix.is_empty()).then(|| prefix.to_string());
                return (Some((n, badge)), None);
            }
        }
    }
    for t in tags {
        if t.contains("免费") {
            return (None, Some(t.clone()));
        }
    }
    (None, None)
}

/// One reusable upstream conversation, keyed by the caller's stable session id
/// (Claude/Codex/DSH session). Lets every request from the same client
/// conversation land in the same Doubao conversation instead of spawning a new
/// one each turn.
#[derive(Debug, Clone, Default)]
struct ReusableConv {
    conversation_id: String,
    section_id: String,
    last_message_index: i64,
    /// Bound Doubao account; a different account can't continue this conv.
    account_id: String,
}

static CONVS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, ReusableConv>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Look up the reusable conversation for a caller session, if the bound account
/// still matches (otherwise a different account must start fresh).
fn lookup_conv(session_key: &str, account_id: &str) -> Option<ReusableConv> {
    let map = CONVS.lock().ok()?;
    map.get(session_key).filter(|c| c.account_id == account_id).cloned()
}

fn save_conv(session_key: &str, account_id: &str, reply: &ParsedReply) {
    if reply.conversation_id.is_empty() {
        return;
    }
    if let Ok(mut map) = CONVS.lock() {
        // Bound so a long-running server does not accumulate every session forever.
        if map.len() > 512 {
            map.clear();
        }
        map.insert(
            session_key.to_string(),
            ReusableConv {
                conversation_id: reply.conversation_id.clone(),
                section_id: reply.section_id.clone(),
                last_message_index: reply.last_message_index,
                account_id: account_id.to_string(),
            },
        );
    }
}

/// State shared by the buffered and streaming chat paths: the tool-bridge flag
/// (tool turns must start a fresh upstream conversation) and the request
/// builder already pointed at the upstream with the caller's body.
struct PreparedRequest {
    tools_enabled: bool,
    builder: reqwest::RequestBuilder,
}

/// Build the upstream request for one chat call. Both `chat` and `chat_stream`
/// go through here so headers, cookies and conversation reuse stay identical.
fn prepare_request(
    client: &reqwest::Client,
    cred: &DoubaoCredential,
    req: &openai::OpenAIRequest,
    session_key: Option<&str>,
) -> PreparedRequest {
    let tools_enabled = req.tools.as_ref().is_some_and(|t| !t.is_empty())
        && req.tool_choice.as_ref().and_then(|v| v.as_str()) != Some("none");
    let preamble = render_tool_instructions(req);
    let prompt = render_prompt(&req.messages, &preamble);
    // A tool turn must start fresh: the upstream would otherwise replay its own
    // earlier tool envelopes as assistant context and get confused.
    let conv = if tools_enabled {
        None
    } else {
        session_key.and_then(|k| lookup_conv(k, &cred.id))
    };
    let body = build_body(&prompt, &req.model, &cred.uid, conv.as_ref());
    let (cookie, csrf) = cookie_header(cred);
    let url = format!(
        "{}/chat/completion?{}",
        upstream_base(),
        build_query(cred, &cookie)
    );

    let mut builder = client
        .post(&url)
        .header("cookie", &cookie)
        .header("accept", "text/event-stream")
        .header("content-type", "application/json")
        .header("origin", upstream_base())
        .header("referer", format!("{}/chat/", upstream_base()))
        .header("user-agent", crate::channels::doubao::DOUBAO_WORK_USER_AGENT)
        .header("agw-js-conv", "str")
        .header("last-event-id", "undefined")
        .header("x-lgw-req-sdk-type", "3")
        .header("x-net-sdk-domain-dispatch", "1")
        .header("x-request-id", random_uuid())
        .header("x-ttnet-bypass-decompression", "1")
        .header("x-flow-trace", format!("04-{}", short_rand()))
        .json(&body)
        .timeout(std::time::Duration::from_secs(120));
    if !csrf.is_empty() {
        builder = builder.header("x-tt-passport-csrf-token", csrf);
    }
    PreparedRequest { tools_enabled, builder }
}

/// Send one chat request and return the aggregated assistant reply.
///
/// When `session_key` is given, the request continues the caller's existing
/// Doubao conversation (same client → same Doubao conversation). Without it
/// (or on the first turn) a new conversation is created.
pub async fn chat(
    client: &reqwest::Client,
    cred: &DoubaoCredential,
    req: &openai::OpenAIRequest,
    session_key: Option<&str>,
) -> Result<openai::OpenAIResponse, String> {
    let prepared = prepare_request(client, cred, req, session_key);
    let resp = prepared
        .builder
        .send()
        .await
        .map_err(|e| format!("豆包上游请求失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("豆包上游 {}: {}", status.as_u16(), truncate(&text, 300)));
    }

    let text = resp.text().await.map_err(|e| format!("读取豆包响应失败: {e}"))?;
    if std::env::var_os("PROXY_DOUBAO_DEBUG_SSE").is_some() {
        eprintln!("[doubao raw sse]\n{}", truncate(&text, 100000));
    }
    let parsed = parse_sse(&text)?;
    // Remember the conversation so the caller's next turn continues it. Tool
    // turns are self-contained; their envelopes must not poison later context.
    if let Some(key) = session_key {
        if !prepared.tools_enabled {
            save_conv(key, &cred.id, &parsed);
        }
    }
    let mut resp = build_response(&req.model, parsed.text.clone(), req);
    if prepared.tools_enabled {
        if let Some(result) = parse_tool_response(&parsed.text, req.tools.as_ref().unwrap()) {
            let (content, calls) = result.map_err(|e| format!("豆包工具调用错误: {e}"))?;
            let choice = &mut resp.choices[0];
            choice.message.content = (!content.is_empty()).then_some(content);
            choice.message.tool_calls = Some(calls);
            choice.finish_reason = Some("tool_calls".to_string());
        }
    }
    Ok(resp)
}

/// Stream a chat reply as OpenAI-compatible `StreamChunk` SSE frames.
///
/// The upstream is a browser conversation stream (proprietary SSE). This
/// bridges it to the same `data: {...}\n\n` frame shape every other provider
/// emits, so the proxy's existing flavor pipeline can translate it to Chat,
/// Anthropic or Responses verbatim. Each yielded `Bytes` is one complete SSE
/// frame; a terminal `data: [DONE]\n\n` is always emitted after the last chunk.
///
/// Only incremental text events (`STREAM_CHUNK`, `CHUNK_DELTA`,
/// `STREAM_MSG_NOTIFY`) are forwarded as deltas. `FULL_MSG_NOTIFY` carries a
/// full snapshot of the answer and would duplicate already-streamed text, so
/// it is ignored here (the buffered [`chat`] path still uses it as the
/// authoritative final text). Conversation identity is recorded opportunistically
/// from every event so the next turn can still continue the same conversation.
pub fn chat_stream(
    client: &reqwest::Client,
    cred: &DoubaoCredential,
    req: &openai::OpenAIRequest,
    session_key: Option<&str>,
) -> impl futures::Stream<Item = Result<Bytes, String>> + Send + 'static {
    let prepared = prepare_request(client, cred, req, session_key);
    let model = req.model.clone();
    let session_key = session_key.map(str::to_string);
    let account_id = cred.id.clone();
    let estimated_input = req.estimate_input_tokens() as u32;
    let conv_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<ParsedReply>));

    async_stream::stream! {
        let resp = match prepared.builder.send().await {
            Ok(r) => r,
            Err(e) => {
                yield Err(format!("豆包上游请求失败: {e}"));
                return;
            }
        };
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            yield Err(format!("豆包上游 {}: {}", status.as_u16(), truncate(&text, 300)));
            return;
        }
        if std::env::var_os("PROXY_DOUBAO_DEBUG_SSE").is_some() {
            eprintln!("[doubao streaming upstream connected model={model}]");
        }

        let bridged = bridge_doubao_sse(
            resp.bytes_stream(),
            &model,
            estimated_input,
            conv_slot.clone(),
        );
        tokio::pin!(bridged);
        while let Some(item) = bridged.next().await {
            match item {
                Ok(frame) => yield Ok(frame),
                Err(e) => yield Err(e),
            }
        }

        // The bridged stream records conversation identity in the shared slot;
        // mirror the buffered path's tool-turn exception so tool envelopes never
        // poison a later context.
        if let Some(key) = session_key {
            if prepared.tools_enabled {
                if let Ok(mut map) = CONVS.lock() {
                    map.remove(&key);
                }
            } else if let Ok(reply) = conv_slot.lock() {
                if let Some(reply) = reply.as_ref() {
                    save_conv(&key, &account_id, reply);
                }
            }
        }
    }
}

/// Pure bridge: turn a byte stream of Doubao's browser SSE into OpenAI
/// `StreamChunk` SSE frames (ending with `data: [DONE]\n\n`). Kept separate
/// from the HTTP send so it can be unit-tested against recorded frames.
fn bridge_doubao_sse(
    byte_stream: impl futures::Stream<Item = Result<Bytes, impl std::error::Error + Send + Sync + 'static>> + Send + 'static,
    model: &str,
    estimated_input: u32,
    conv_slot: std::sync::Arc<std::sync::Mutex<Option<ParsedReply>>>,
) -> impl futures::Stream<Item = Result<Bytes, String>> + Send + 'static {
    let model = model.to_string();
    async_stream::stream! {
        tokio::pin!(byte_stream);
        let mut byte_buffer: Vec<u8> = Vec::new();
        let mut buffer = String::new();
        let mut answer = String::new();
        let mut conv = ParsedReply::default();
        let mut event = String::new();
        let mut data_lines: Vec<String> = Vec::new();
        let mut chunk_index = 0usize;
        let id = format!("chatcmpl-{}", short_rand());
        let debug = std::env::var_os("PROXY_DOUBAO_DEBUG_SSE").is_some();

        // One frame → either an error string, or an optional content chunk.
        let handle = |event: &str, data: &str, answer: &mut String, conv: &mut ParsedReply| -> Result<Option<String>, String> {
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                return Ok(None);
            }
            if debug {
                eprintln!("[doubao raw sse frame]\nevent: {event}\ndata: {}", truncate(data, 10000));
            }
            let v: Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => return Ok(None),
            };
            if let Some(code) = v.get("code").and_then(|c| c.as_i64()) {
                if code != 0 {
                    let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
                    return Err(format!("豆包上游错误 {code}: {msg}"));
                }
            }
            record_conversation(&v, conv);
            // Incremental text only. FULL_MSG_NOTIFY is a full snapshot and
            // would duplicate the deltas already streamed downstream.
            if event == "FULL_MSG_NOTIFY" {
                return Ok(None);
            }
            let Some(delta) = text_from_event(event, &v) else {
                return Ok(None);
            };
            if delta.is_empty() {
                return Ok(None);
            }
            answer.push_str(&delta);
            let chunk = openai::StreamChunk {
                id: Some(id.clone()),
                object: Some("chat.completion.chunk".to_string()),
                created: Some((crate::util::unix_millis() / 1000) as u64),
                model: Some(model.clone()),
                choices: vec![openai::StreamChoice {
                    index: 0,
                    delta: openai::Delta {
                        content: Some(delta),
                        ..Default::default()
                    },
                    ..Default::default()
                }],
                usage: None,
            };
            Ok(serde_json::to_string(&chunk).ok())
        };

        while let Some(item) = byte_stream.next().await {
            let bytes = match item {
                Ok(b) => b,
                Err(e) => {
                    yield Err(format!("读取豆包响应失败: {e}"));
                    return;
                }
            };
            // Network chunks can split a multi-byte UTF-8 character. Hold the
            // incomplete tail until the next chunk instead of lossy-decoding
            // each fragment (which would corrupt Chinese text).
            byte_buffer.extend_from_slice(&bytes);
            let valid = match std::str::from_utf8(&byte_buffer) {
                Ok(_) => byte_buffer.len(),
                Err(e) => e.valid_up_to(),
            };
            let text = String::from_utf8_lossy(&byte_buffer[..valid]);
            buffer.push_str(&text);
            byte_buffer.drain(..valid);
            // Guard against an upstream that never terminates a frame.
            if buffer.len() > 1024 * 1024 {
                yield Err("豆包上游 SSE 帧过长（未终止）".to_string());
                return;
            }

            while let Some(pos) = buffer.find("\n\n") {
                let frame = buffer[..pos].to_string();
                buffer.drain(..pos + 2);
                for line in frame.lines() {
                    if let Some(rest) = line.strip_prefix("event:") {
                        event = rest.trim().to_string();
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
                    }
                }
                if data_lines.is_empty() {
                    event.clear();
                    continue;
                }
                let data = data_lines.join("\n");
                data_lines.clear();
                match handle(&event, &data, &mut answer, &mut conv) {
                    Ok(Some(json)) => {
                        yield Ok(Bytes::from(format!("data: {json}\n\n")));
                        chunk_index += 1;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        yield Err(e);
                        return;
                    }
                }
                event.clear();
            }
        }

        // Flush any incomplete UTF-8 tail at EOF (a valid stream ends on a
        // character boundary, but be defensive).
        if !byte_buffer.is_empty() {
            buffer.push_str(&String::from_utf8_lossy(&byte_buffer));
            byte_buffer.clear();
        }
        // Flush a trailing frame that had no blank line at EOF.
        if !data_lines.is_empty() && !buffer.trim().is_empty() {
            let data = data_lines.join("\n");
            match handle(&event, &data, &mut answer, &mut conv) {
                Ok(Some(json)) => {
                    yield Ok(Bytes::from(format!("data: {json}\n\n")));
                    chunk_index += 1;
                }
                Ok(None) => {}
                Err(e) => {
                    yield Err(e);
                    return;
                }
            }
        }
        event.clear();

        // Publish the conversation identity so the caller can persist it.
        if !conv.conversation_id.is_empty() {
            if let Ok(mut slot) = conv_slot.lock() {
                *slot = Some(conv);
            }
        }

        // The browser stream carries no token counts. Emit a final usage frame
        // with estimates so clients that rely on `usage` see real numbers.
        if chunk_index > 0 {
            let completion = estimate_tokens(&answer);
            let usage = openai::Usage {
                prompt_tokens: estimated_input,
                completion_tokens: completion,
                total_tokens: estimated_input + completion,
                ..Default::default()
            };
            let chunk = openai::StreamChunk {
                id: Some(id.clone()),
                object: Some("chat.completion.chunk".to_string()),
                created: Some((crate::util::unix_millis() / 1000) as u64),
                model: Some(model.clone()),
                choices: vec![],
                usage: Some(usage),
            };
            if let Ok(json) = serde_json::to_string(&chunk) {
                yield Ok(Bytes::from(format!("data: {json}\n\n")));
            }
        }
        yield Ok(Bytes::from("data: [DONE]\n\n"));
    }
}

/// Rough token estimate for a reply, consistent with
/// [`openai::OpenAIRequest::estimate_input_tokens`] (≈3.5 chars/token).
fn estimate_tokens(text: &str) -> u32 {
    (text.len() as f64 / 3.5).ceil() as u32
}

/// Everything a reply yields besides the answer text: the upstream conversation
/// it lives in (so a caller can continue the *same* Doubao conversation on the
/// next turn instead of spawning a new one) and the last message index.
#[derive(Debug, Default, Clone)]
pub struct ParsedReply {
    pub text: String,
    pub conversation_id: String,
    pub section_id: String,
    pub last_message_index: i64,
}

/// Text-only view used by tests and callers that don't care about continuity.
#[cfg(test)]
fn parse_sse_text(raw: &str) -> Result<String, String> {
    parse_sse(raw).map(|r| r.text)
}

/// Walk an SSE body, keeping the latest full message text and applying deltas.
///
/// Also collects generated-image URLs (`gen_image_block`, block_type 10010):
/// asking the model to draw in a plain chat makes Doubao run its `image_gen`
/// tool and stream the finished picture back. Those URLs are appended to the
/// answer as Markdown so any client can show/download them.
///
/// And records the conversation identity from `SSE_ACK` / message events so a
/// caller can reuse the same upstream conversation on the next turn.
fn parse_sse(raw: &str) -> Result<ParsedReply, String> {
    let mut answer = String::new();
    let mut images: Vec<String> = Vec::new();
    let mut conv = ParsedReply::default();
    let mut event = String::new();
    let mut data_lines: Vec<String> = Vec::new();
    let handle = |event: &str, data: &str, answer: &mut String, images: &mut Vec<String>, conv: &mut ParsedReply| -> Result<(), String> {
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(data) {
            // Business error inside an event (e.g. 710022002) is a failure.
            if let Some(code) = v.get("code").and_then(|c| c.as_i64()) {
                if code != 0 {
                    let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
                    return Err(format!("豆包上游错误 {code}: {msg}"));
                }
            }
            // Conversation identity comes from SSE_ACK (the ack client meta) and
            // is reinforced by every assistant message's own conversation_id.
            record_conversation(&v, conv);
            if let Some(t) = text_from_event(event, &v) {
                if event == "FULL_MSG_NOTIFY" {
                    // Assistant full-message snapshot: authoritative, replaces
                    // whatever the deltas accumulated (avoids duplication).
                    if !t.is_empty() {
                        *answer = t;
                    }
                } else {
                    // STREAM_CHUNK / CHUNK_DELTA are incremental; append.
                    answer.push_str(&t);
                }
            }
            // Generated images ride alongside the text in either event type.
            collect_images(&v, images);
        }
        Ok(())
    };

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        } else if line.is_empty() {
            if !data_lines.is_empty() {
                let data = data_lines.join("\n");
                handle(&event, &data, &mut answer, &mut images, &mut conv)?;
                data_lines.clear();
            }
            event.clear();
        }
    }
    if !data_lines.is_empty() {
        let data = data_lines.join("\n");
        handle(&event, &data, &mut answer, &mut images, &mut conv)?;
    }
    if !images.is_empty() {
        let mut seen = std::collections::HashSet::new();
        let mut md = String::new();
        for url in images.drain(..) {
            if seen.insert(url.clone()) {
                md.push_str(&format!("\n![图片]({url})"));
            }
        }
        if !answer.trim().is_empty() {
            answer.push('\n');
        }
        answer.push_str(md.trim_start_matches('\n'));
    }
    if answer.is_empty() {
        return Err("豆包上游未返回文本内容".into());
    }
    conv.text = answer;
    Ok(conv)
}

/// Pull conversation/section ids and the highest message index out of an event.
fn record_conversation(v: &serde_json::Value, conv: &mut ParsedReply) {
    fn take_str(v: &serde_json::Value, path: &[&str]) -> Option<String> {
        let mut cur = v;
        for k in path {
            cur = cur.get(*k)?;
        }
        cur.as_str().filter(|s| !s.is_empty()).map(str::to_string)
    }
    // ACK path: ack_client_meta.conversation_info / section_id.
    if let Some(cid) = take_str(v, &["ack_client_meta", "conversation_info", "conversation_id"])
        .or_else(|| take_str(v, &["ack_client_meta", "conversation_id"]))
    {
        conv.conversation_id = cid;
    }
    if let Some(sid) = take_str(v, &["ack_client_meta", "section_id"]) {
        conv.section_id = sid;
    }
    // Message path: meta.conversation_id / section_id / index_in_conv.
    if conv.conversation_id.is_empty() {
        if let Some(cid) = take_str(v, &["meta", "conversation_id"])
            .or_else(|| take_str(v, &["message", "conversation_id"]))
        {
            conv.conversation_id = cid;
        }
    }
    if conv.section_id.is_empty() {
        if let Some(sid) = take_str(v, &["meta", "section_id"]) {
            conv.section_id = sid;
        }
    }
    for path in [["meta", "index_in_conv"], ["message", "index_in_conv"]] {
        if let Some(n) = v.get(path[0]).and_then(|x| x.get(path[1])).and_then(|x| x.as_i64()) {
            if n > conv.last_message_index {
                conv.last_message_index = n;
            }
        }
    }
}

/// Collect `gen_image_block.images[].full_size_url`/`uri` URLs from any event.
fn collect_images(v: &serde_json::Value, out: &mut Vec<String>) {
    fn walk(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            serde_json::Value::Object(o) => {
                if let Some(block) = o.get("gen_image_block") {
                    if let Some(imgs) = block.get("images").and_then(|x| x.as_array()) {
                        for img in imgs {
                            let url = img
                                .get("full_size_url")
                                .and_then(|x| x.as_array())
                                .and_then(|a| a.first())
                                .and_then(|x| x.as_str())
                                .or_else(|| img.get("uri").and_then(|x| x.as_str()))
                                .or_else(|| img.get("thumb_url").and_then(|x| x.as_str()));
                            if let Some(u) = url.filter(|u| u.starts_with("http")) {
                                out.push(u.to_string());
                            }
                        }
                    }
                }
                o.values().for_each(|x| walk(x, out));
            }
            _ => {}
        }
    }
    walk(v, out);
}

/// Turn a tool-enabled upstream answer into OpenAI `tool_calls`.
///
/// Accepts the strict envelope (`{"type":"tool_calls","tool_calls":[...]}`),
/// optionally wrapped in a single JSON fence or encoded as a JSON string a
/// couple of layers deep (models love to double-encode). Returns `None` when
/// the answer is ordinary text, and `Some(Err(..))` when an envelope was
/// present but malformed — a malformed call must not masquerade as an answer.
fn parse_tool_response(raw: &str, tools: &[openai::Tool]) -> Option<Result<(String, Vec<openai::ToolCall>), String>> {
    let mut candidate = raw.trim();
    // Strip one optional ```json fence.
    if let Some(rest) = candidate.strip_prefix("```") {
        if let Some(end) = rest.rfind("```") {
            let inner = &rest[3..end];
            candidate = inner.strip_prefix("json").unwrap_or(inner).trim();
        }
    }
    if !candidate.starts_with('{') && !candidate.starts_with('"') {
        return None;
    }
    let mut value: Value = match serde_json::from_str(candidate) {
        Ok(v) => v,
        Err(_) => return None,
    };
    // Unwrap string layers (max 4, then give up).
    for _ in 0..4 {
        if let Value::String(s) = &value {
            match serde_json::from_str::<Value>(s) {
                Ok(v) => value = v,
                Err(_) => return None,
            }
        } else {
            break;
        }
    }
    let Value::Object(obj) = &value else {
        return None;
    };
    if obj.get("type").and_then(|v| v.as_str()) != Some("tool_calls") {
        return None;
    }
    let calls = match obj.get("tool_calls").and_then(|v| v.as_array()) {
        Some(c) => c,
        None => {
            return Some(Err("工具调用响应缺少 tool_calls 列表".into()));
        }
    };
    let declared: std::collections::HashSet<&str> = tools.iter().map(|t| t.function.name.as_str()).collect();
    let mut out = Vec::new();
    for call in calls {
        let name = match call.get("name").and_then(|v| v.as_str()) {
            Some(n) => n.to_string(),
            None => return Some(Err("工具调用缺少 name".into())),
        };
        if !declared.contains(name.as_str()) {
            return Some(Err(format!("模型调用了未声明的工具: {name}")));
        }
        let mut args = match call.get("arguments") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Object(_)) => compact_json(call.get("arguments").unwrap()),
            Some(Value::Null) | None => "{}".to_string(),
            _ => return Some(Err(format!("工具 {name} 的 arguments 格式错误"))),
        };
        if args.trim().is_empty() {
            args = "{}".to_string();
        }
        if serde_json::from_str::<Value>(&args).ok().and_then(|v| v.as_object().cloned()).is_none() {
            return Some(Err(format!("工具 {name} 的 arguments 不是 JSON 对象")));
        }
        out.push(openai::ToolCall {
            id: format!("call_{}", short_rand()),
            call_type: "function".to_string(),
            function: openai::FunctionCall { name, arguments: args },
        });
    }
    if out.is_empty() {
        return Some(Err("工具调用响应没有有效调用".into()));
    }
    let content = obj
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Some(Ok((content, out)))
}

fn build_response(model: &str, answer: String, req: &openai::OpenAIRequest) -> openai::OpenAIResponse {
    // The browser conversation stream carries no token counts. Estimate them
    // with the same heuristic the request side uses so the response is usable
    // by clients that rely on `usage` (and by the stats DB).
    let prompt_tokens = req.estimate_input_tokens() as u32;
    let completion_tokens = estimate_tokens(&answer);
    openai::OpenAIResponse {
        id: Some(format!("chatcmpl-{}", short_rand())),
        object: Some("chat.completion".to_string()),
        created: Some((crate::util::unix_millis() / 1000) as u64),
        model: Some(model.to_string()),
        choices: vec![openai::Choice {
            index: 0,
            message: openai::ChoiceMessage {
                role: "assistant".to_string(),
                content: Some(answer),
                ..Default::default()
            },
            finish_reason: Some("stop".to_string()),
            logprobs: None,
        }],
        usage: openai::Usage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
            ..Default::default()
        },
        system_fingerprint: None,
    }
}

fn truncate(s: &str, max: usize) -> String {
    let body: String = s.chars().take(max).collect();
    if s.chars().count() > max { format!("{body}…") } else { body }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive the pure SSE bridge with recorded Doubao frames and collect every
    /// byte a client would receive (including the terminal `[DONE]`).
    async fn drain_bridge(raw: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Option<ParsedReply>>>) {
        let stream = futures::stream::iter(
            raw.as_bytes()
                .chunks(7)
                .map(|c| Ok::<_, std::io::Error>(Bytes::copy_from_slice(c)))
                .collect::<Vec<_>>(),
        );
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let bridged = bridge_doubao_sse(stream, "seed-lite-7b", 12, slot.clone());
        tokio::pin!(bridged);
        let mut out = String::new();
        while let Some(item) = bridged.next().await {
            out.push_str(&String::from_utf8_lossy(&item.expect("bridge must not error")));
        }
        (out, slot)
    }

    #[tokio::test]
    async fn bridge_emits_openai_chunks_then_done() {
        // Two incremental deltas, a FULL snapshot (must be ignored — it would
        // duplicate text), and an ACK carrying the conversation identity.
        let raw = concat!(
            "event: STREAM_CHUNK\ndata: {\"patch_op\":[{\"patch_object\":1,\"patch_value\":{\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"你好\"}}}]}}]}\n\n",
            "event: STREAM_CHUNK\ndata: {\"patch_op\":[{\"patch_object\":1,\"patch_value\":{\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"，世界\"}}}]}}]}\n\n",
            "event: FULL_MSG_NOTIFY\ndata: {\"message\":{\"user_type\":2,\"conversation_id\":\"conv-1\",\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"你好，世界\"}}}]}}\n\n",
            "event: SSE_ACK\ndata: {\"ack_client_meta\":{\"conversation_id\":\"conv-1\"}}\n\n",
        );
        let (out, slot) = drain_bridge(raw).await;

        // Every content frame parses as an OpenAI StreamChunk.
        let deltas: Vec<String> = out
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|d| *d != "[DONE]")
            .filter_map(|d| serde_json::from_str::<openai::StreamChunk>(d).ok())
            .filter_map(|c| c.choices.first()?.delta.content.clone())
            .collect();
        assert_eq!(deltas, ["你好", "，世界"], "no duplicated FULL snapshot");

        // The full snapshot's text must never appear twice.
        assert_eq!(out.matches("你好，世界").count(), 0);

        // A usage frame with nonzero estimates and the terminator are present.
        let usage = out
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<openai::StreamChunk>(d).ok())
            .find_map(|c| c.usage);
        let usage = usage.expect("usage frame emitted");
        assert_eq!(usage.prompt_tokens, 12);
        assert!(usage.completion_tokens > 0);
        assert_eq!(usage.total_tokens, 12 + usage.completion_tokens);
        assert!(out.contains("data: [DONE]\n\n"), "stream terminates");

        // Conversation identity was captured for the next turn.
        let reply = slot.lock().unwrap();
        assert_eq!(reply.as_ref().unwrap().conversation_id, "conv-1");
    }

    #[tokio::test]
    async fn bridge_surfaces_business_error_inside_stream() {
        let raw = "event: X\ndata: {\"code\":710012001,\"message\":\"登录已过期\"}\n\n";
        let stream = futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(raw.as_bytes()))]);
        let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let bridged = bridge_doubao_sse(stream, "seed-lite-7b", 5, slot);
        tokio::pin!(bridged);
        let err = bridged.next().await.expect("an error item is yielded").unwrap_err();
        assert!(err.contains("710012001") && err.contains("登录已过期"));
    }

    /// The SSE carries the conversation identity in `SSE_ACK`; capturing it is
    /// what lets the next turn continue the same Doubao conversation.
    #[test]
    fn captures_conversation_ids_from_ack() {
        let body = concat!(
            "event: SSE_ACK\ndata: {\"ack_client_meta\":{\"conversation_id\":\"38457795778410498\",\"section_id\":\"38457795778410754\",\"conversation_info\":{\"conversation_id\":\"38457795778410498\"}}}\n\n",
            "event: STREAM_CHUNK\ndata: {\"patch_op\":[{\"patch_object\":1,\"patch_value\":{\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"hi\"}}}]}}]}\n\n",
            "event: FULL_MSG_NOTIFY\ndata: {\"meta\":{\"section_id\":\"38457795778410754\",\"index_in_conv\":2,\"user_type\":2},\"message\":{\"user_type\":2,\"conversation_id\":\"38457795778410498\",\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"hi there\"}}}]}}\n\n",
        );
        let r = parse_sse(body).unwrap();
        assert_eq!(r.conversation_id, "38457795778410498");
        assert_eq!(r.section_id, "38457795778410754");
        assert_eq!(r.last_message_index, 2);
        assert_eq!(r.text, "hi there");
    }

    /// A reused conversation tells the server not to create a new one and
    /// carries the conversation/section ids; a fresh one asks to create.
    #[test]
    fn build_body_reuses_or_creates_conversation() {
        let fresh = build_body("hi", "", "uid", None);
        assert_eq!(fresh.pointer("/client_meta/conversation_id").unwrap(), "0");
        assert_eq!(fresh.pointer("/option/need_create_conversation").unwrap(), true);

        let conv = ReusableConv {
            conversation_id: "38457795778410498".into(),
            section_id: "38457795778410754".into(),
            last_message_index: 4,
            account_id: "acc".into(),
        };
        let reused = build_body("hi", "", "uid", Some(&conv));
        assert_eq!(reused.pointer("/client_meta/conversation_id").unwrap(), "38457795778410498");
        assert_eq!(reused.pointer("/client_meta/last_section_id").unwrap(), "38457795778410754");
        assert_eq!(reused.pointer("/client_meta/last_message_index").unwrap(), 4);
        assert_eq!(reused.pointer("/option/need_create_conversation").unwrap(), false);
    }

    #[test]
    fn parses_credit_ratio_and_free_badges() {
        assert_eq!(parse_price(&["0.80x".into()]), (Some((0.80, None)), None));
        // A ratio with a leading word keeps the word as a badge.
        assert_eq!(parse_price(&["限时优惠 0.01x".into()]), (Some((0.01, Some("限时优惠".into()))), None));
        assert_eq!(parse_price(&["新上线 0.47x".into()]), (Some((0.47, Some("新上线".into()))), None));
        assert_eq!(parse_price(&["小额免费".into()]), (None, Some("小额免费".into())));
        assert_eq!(parse_price(&["0.05x".into()]), (Some((0.05, None)), None));
        assert_eq!(parse_price(&["".into()]), (None, None));
    }

    /// The model key the menu returns is passed through unchanged, so picking
    /// Kimi K3 vs K3.1 vs K3.1 Pro selects the right upstream model.
    #[test]
    fn model_keys_pass_through_and_aliases_fuzzy_map() {
        assert_eq!(map_model("person-kimi-k3-261111"), "person-kimi-k3-261111");
        assert_eq!(map_model("person-kimi-k3-1-pro-261111"), "person-kimi-k3-1-pro-261111");
        assert_eq!(map_model("seed-lite-7b"), "seed-lite-7b");
        assert_eq!(map_model("5"), "5");
        assert_eq!(map_model("some other name"), "person-deepseek-v4-1-flash-261017");
        assert_eq!(map_model(""), "person-deepseek-v4-1-flash-261017");
    }

    #[test]
    fn renders_labelled_prompt_with_system_prefix() {
        let msgs = vec![
            openai::Message {
                role: "system".into(),
                content: Some(openai::MessageContent::Text("be brief".into())),
                reasoning_content: None, tool_calls: None, tool_call_id: None, name: None,
            },
            openai::Message {
                role: "user".into(),
                content: Some(openai::MessageContent::Text("hi".into())),
                reasoning_content: None, tool_calls: None, tool_call_id: None, name: None,
            },
        ];
        let p = render_prompt(&msgs, "");
        assert!(p.starts_with("System instructions:\nbe brief"));
        assert!(p.contains("User: hi"));
    }

    fn tool_req() -> openai::OpenAIRequest {
        openai::OpenAIRequest {
            model: "doubao-x".into(),
            messages: vec![],
            max_tokens: None, max_completion_tokens: None, temperature: None, top_p: None,
            stop: None, stream: None, stream_options: None,
            tools: Some(vec![openai::Tool {
                tool_type: "function".into(),
                function: openai::Function {
                    name: "get_weather".into(),
                    description: Some("Get the weather".into()),
                    parameters: json!({"type": "object", "properties": {"city": {"type": "string"}}}),
                },
            }]),
            tool_choice: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn tool_instructions_include_declarations_and_envelope_shape() {
        let p = render_tool_instructions(&tool_req());
        assert!(p.contains("TOOL CALLING PROTOCOL"));
        assert!(p.contains("get_weather"));
        assert!(p.contains("\"type\":\"tool_calls\""));
    }

    #[test]
    fn parses_tool_call_envelope() {
        let tools = tool_req().tools.unwrap();
        let raw = r#"{"type":"tool_calls","tool_calls":[{"name":"get_weather","arguments":"{\"city\":\"北京\"}"}],"content":null}"#;
        let (content, calls) = parse_tool_response(raw, &tools).unwrap().unwrap();
        assert!(content.is_empty());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_type, "function");
        assert_eq!(calls[0].function.name, "get_weather");
        assert_eq!(calls[0].function.arguments, r#"{"city":"北京"}"#);
    }

    #[test]
    fn rejects_undeclared_tool_and_plain_text_is_not_a_call() {
        let tools = tool_req().tools.unwrap();
        assert!(parse_tool_response("Just an answer", &tools).is_none());
        let raw = r#"{"type":"tool_calls","tool_calls":[{"name":"evil","arguments":"{}"}]}"#;
        assert!(parse_tool_response(raw, &tools).unwrap().is_err());
    }

    #[test]
    fn renders_tool_history_as_json() {
        let m = openai::Message {
            role: "assistant".into(),
            content: None,
            reasoning_content: None,
            tool_calls: Some(vec![openai::ToolCall {
                id: "call_1".into(),
                call_type: "function".into(),
                function: openai::FunctionCall { name: "get_weather".into(), arguments: "{}".into() },
            }]),
            tool_call_id: None,
            name: None,
        };
        let rendered = render_tool_message(&m).unwrap();
        assert!(rendered.contains("\"type\":\"tool_calls\""));
        assert!(rendered.contains("get_weather"));
    }

    #[test]
    fn parses_full_msg_notify_text() {
        let body = "event: SSE_ACK\ndata: {}\n\nevent: FULL_MSG_NOTIFY\ndata: {\"message\":{\"user_type\":2,\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"pong\"}}}]}}\n\n";
        assert_eq!(parse_sse_text(body).unwrap(), "pong");
    }

    #[test]
    fn accumulates_chunk_deltas() {
        let body = "event: CHUNK_DELTA\ndata: {\"text\":\"po\"}\n\nevent: CHUNK_DELTA\ndata: {\"text\":\"ng\"}\n\n";
        assert_eq!(parse_sse_text(body).unwrap(), "pong");
    }

    #[test]
    fn accumulates_stream_chunk_patch_ops() {
        // The real answer arrives as STREAM_CHUNK patch_ops (patch_object 1).
        // TTS (111) and elapsed (non-1) ops must not contribute text.
        let body = concat!(
            "event: STREAM_MSG_NOTIFY\ndata: {\"content\":{\"content_block\":[{\"block_type\":10091,\"content\":{\"elapsed_block\":{}}}]}}\n\n",
            "event: STREAM_CHUNK\ndata: {\"patch_op\":[{\"patch_object\":1,\"patch_value\":{\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"你好！\"}}}]}}]}\n\n",
            "event: STREAM_CHUNK\ndata: {\"patch_op\":[{\"patch_object\":1,\"patch_value\":{\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"有什么可以\"}}}]}}]}\n\n",
            "event: STREAM_CHUNK\ndata: {\"patch_op\":[{\"patch_object\":111,\"patch_value\":{\"tts_content\":\"IGNORED\"}}]}\n\n",
            "event: STREAM_CHUNK\ndata: {\"patch_op\":[{\"patch_object\":1,\"patch_value\":{\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"帮你的吗？\"}}}]}}]}\n\n",
        );
        assert_eq!(parse_sse_text(body).unwrap(), "你好！有什么可以帮你的吗？");
    }

    #[test]
    fn ignores_user_echo_full_msg() {
        // user_type 1 is the caller's own echo, not the answer.
        let body = "event: FULL_MSG_NOTIFY\ndata: {\"message\":{\"user_type\":1,\"content_block\":[{\"block_type\":10000,\"content\":{\"text_block\":{\"text\":\"User: hi\"}}}]}}\n\n";
        assert!(parse_sse_text(body).is_err());
    }

    #[test]
    fn surfaces_business_error_code() {
        let body = "event: X\ndata: {\"code\":710012001,\"message\":\"登录已过期\"}\n\n";
        assert!(parse_sse_text(body).unwrap_err().contains("710012001"));
    }
}
