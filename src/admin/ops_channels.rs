//! Admin operations for the multi-channel account manager.
//!
//! Think thin adapter: all discovery/import logic lives in `crate::channels`,
//! this module only marshals JSON args and results for the RPC/REST surface.

use super::*;
use crate::channels::{self, ChannelId};
use serde_json::{json, Value};

/// Channel picker payload.
pub fn channels_json() -> Value {
    json!({ "channels": channels::channel_info() })
}

/// Run a read-only discovery for one channel.
pub fn discover(channel: &str, auth_dir: Option<&str>) -> Result<Value> {
    let id = ChannelId::parse(channel)
        .ok_or_else(|| anyhow!("未知渠道: {channel}"))?;
    let result = match id {
        ChannelId::Workbuddy => channels::workbuddy::discover(auth_dir),
        ChannelId::Doubao => channels::doubao::discover(),
    };
    Ok(serde_json::to_value(result)?)
}

/// Import selected discovered credentials. `preview_token` must come from a
/// recent discovery; paths are resolved through the in-memory preview map.
pub fn import(channel: &str, preview_token: &str, paths: &[String]) -> Result<Value> {
    let id = ChannelId::parse(channel)
        .ok_or_else(|| anyhow!("未知渠道: {channel}"))?;
    if preview_token.is_empty() {
        bail!("缺少 preview_token，请先重新检测");
    }
    // Empty `paths` means "import everything from this discovery" — the UI's
    // 一键导入 sends only the token. A non-empty list is validated against the
    // preview so an operator cannot import an arbitrary filesystem path.
    let resolved = if paths.is_empty() {
        channels::lookup_all(preview_token)
            .ok_or_else(|| anyhow!("检测结果已过期，请重新检测"))?
    } else {
        channels::lookup_preview(preview_token, paths)
            .ok_or_else(|| anyhow!("检测结果已过期或包含未检测的路径，请重新检测"))?
    };
    if resolved.is_empty() {
        bail!("没有可导入的登录态，请先重新检测");
    }
    let result = match id {
        ChannelId::Workbuddy => channels::workbuddy::import(&resolved),
        ChannelId::Doubao => channels::doubao::import(&resolved),
    };
    Ok(result)
}

/// Masked account rows for one channel.
pub fn accounts(channel: &str) -> Result<Value> {
    let id = ChannelId::parse(channel)
        .ok_or_else(|| anyhow!("未知渠道: {channel}"))?;
    match id {
        ChannelId::Workbuddy => {
            let creds = workbuddy_auth::load_credentials();
            let rows: Vec<Value> = creds.iter().map(|c| json!({
                "id": c.id,
                "nickname": c.account.nickname,
                "uid": channels::mask_uid(&c.account.uid),
                "enabled": c.enabled,
                "state": if c.enabled { "ok" } else { "disabled" },
                "last_error": c.last_error,
            })).collect();
            Ok(json!({ "accounts": rows }))
        }
        ChannelId::Doubao => {
            let creds = channels::load_doubao_credentials();
            let rows: Vec<Value> = creds.iter().map(|c| json!({
                "id": c.id,
                "nickname": c.nickname,
                "uid": channels::mask_uid(&c.uid),
                "enabled": c.enabled,
                "state": if c.enabled { "ok" } else { "disabled" },
                "last_error": c.last_error,
                "quota_remaining": c.quota_remaining,
                "quota_total": c.quota_total,
                "last_checkin_date": c.last_checkin_date,
            })).collect();
            Ok(json!({ "accounts": rows }))
        }
    }
}

/// Toggle one account's enabled flag.
pub fn toggle(channel: &str, id: &str, enabled: bool) -> Result<Value> {
    let channel_id = ChannelId::parse(channel)
        .ok_or_else(|| anyhow!("未知渠道: {channel}"))?;
    match channel_id {
        ChannelId::Workbuddy => {
            let mut items = workbuddy_auth::load_credentials();
            let Some(c) = items.iter_mut().find(|c| c.id == id) else {
                bail!("账号不存在: {id}");
            };
            c.enabled = enabled;
            if enabled { c.cooldown_until_ms = None; c.last_error.clear(); }
            workbuddy_auth::save_credentials(&items)?;
        }
        ChannelId::Doubao => {
            let mut items = channels::load_doubao_credentials();
            let Some(c) = items.iter_mut().find(|c| c.id == id) else {
                bail!("账号不存在: {id}");
            };
            c.enabled = enabled;
            if enabled { c.cooldown_until_ms = None; c.last_error.clear(); }
            channels::save_doubao_credentials(&items)?;
        }
    }
    Ok(json!({ "ok": true }))
}

/// Delete one account.
pub fn delete(channel: &str, id: &str) -> Result<Value> {
    let channel_id = ChannelId::parse(channel)
        .ok_or_else(|| anyhow!("未知渠道: {channel}"))?;
    match channel_id {
        ChannelId::Workbuddy => {
            let mut items = workbuddy_auth::load_credentials();
            let before = items.len();
            items.retain(|c| c.id != id);
            if items.len() == before { bail!("账号不存在: {id}"); }
            workbuddy_auth::save_credentials(&items)?;
        }
        ChannelId::Doubao => {
            if !channels::delete_doubao(id)? { bail!("账号不存在: {id}"); }
        }
    }
    Ok(json!({ "ok": true }))
}

/// Test an account against its upstream with a minimal request.
///
/// Note: WorkBuddy accounts reuse the gateway's existing chat path; Doubao
/// accounts make a direct minimal request to the vendor endpoint with the
/// stored msToken + cookies. Both report only status/text, never tokens.
pub async fn test(channel: &str, id: &str, model: Option<&str>, prompt: Option<&str>) -> Result<Value> {
    let channel_id = ChannelId::parse(channel)
        .ok_or_else(|| anyhow!("未知渠道: {channel}"))?;
    let prompt = prompt.filter(|s| !s.trim().is_empty()).unwrap_or("ping");
    match channel_id {
        ChannelId::Workbuddy => {
            let cred = workbuddy_auth::load_credentials().into_iter()
                .find(|c| c.id == id)
                .ok_or_else(|| anyhow!("账号不存在: {id}"))?;
            let url = workbuddy_auth::auth_endpoint_for(&cred);
            let resp = reqwest::Client::new()
                .post(url)
                .bearer_auth(cred.bearer())
                .json(&json!({
                    "model": model.unwrap_or("auto"),
                    "messages": [{"role": "user", "content": prompt}],
                    "stream": false,
                }))
                .send().await
                .map_err(|e| anyhow!("请求失败: {e}"))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            Ok(json!({ "ok": status < 400, "status": status, "message": truncate_text(&text, 300) }))
        }
        ChannelId::Doubao => {
            let cred = channels::find_doubao(id)
                .ok_or_else(|| anyhow!("账号不存在: {id}"))?;
            let resp = reqwest::Client::new()
                .post("https://api-normal.doubao.com/chat/completion")
                .bearer_auth(cred.bearer())
                .header("cookie", cred.cookie_header())
                .header("user-agent", channels::doubao::DOUBAO_WORK_USER_AGENT)
                .json(&json!({
                    "model": model.unwrap_or("Doubao-Seed-2.1-Turbo"),
                    "messages": [{"role": "user", "content": prompt}],
                    "stream": false,
                }))
                .send().await
                .map_err(|e| anyhow!("请求失败: {e}"))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            Ok(json!({ "ok": status < 400, "status": status, "message": truncate_text(&text, 300) }))
        }
    }
}

fn truncate_text(s: &str, max: usize) -> String {
    let body: String = s.chars().take(max).collect();
    if s.chars().count() > max { format!("{body}…") } else { body }
}

/// Probe the configured (WorkBuddy/gateway) upstream with a trivial streaming
/// request. Mirrors the settings page's "测试连接" so the channel picker can run
/// the exact same check without depending on the admin_rpc module.
async fn probe_workbuddy() -> Result<Value> {
    let started = std::time::Instant::now();
    let settings = crate::settings::GuiSettings::load();
    let presets = crate::providers::builtin_presets();
    let url = settings.chat_url(&presets);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .unwrap_or_default();
    let model = if settings.completion_model.trim().is_empty() {
        "hy4std".to_string()
    } else {
        settings.completion_model.trim().to_string()
    };
    let body = json!({
        "model": model,
        "max_tokens": 8,
        "stream": true,
        "messages": [{ "role": "user", "content": "ping" }],
    });
    let resp = client
        .post(&url)
        .bearer_auth(&settings.api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow!("连接上游失败: {e}"))?;
    let status = resp.status();
    let ms = started.elapsed().as_millis() as u64;
    let body_text = resp.text().await.unwrap_or_default();
    let ok = status.is_success();
    let detail = if ok {
        format!("上游流式响应正常 · {} · {} ms", status.as_u16(), ms)
    } else {
        format!(
            "HTTP {} · {} ms · {}",
            status.as_u16(),
            ms,
            crate::util::truncate(body_text.trim(), 300)
        )
    };
    Ok(json!({
        "ok": ok,
        "detail": detail,
        "status": status.as_u16(),
        "url": url,
        "latency_ms": ms,
    }))
}

/// Built-in fallback list of Doubao Work chat models, mirroring the live
/// `action_bar_v3/brief_list` menu (verified 2026-12). Used only when no account
/// is available or the live call fails — the real ratios come from the menu's
/// `tag_list`. `points_ratio` is the credit multiplier the client shows.
fn doubao_models() -> Vec<Value> {
    let m = |id: &str, name: &str, ratio: Option<f64>, badge: Option<&str>| {
        let mut o = json!({ "id": id, "name": name });
        if let Some(r) = ratio { o["points_ratio"] = json!(r); }
        if let Some(b) = badge { o["free_badge"] = json!(b); }
        o
    };
    vec![
        m("9", "豆包 2.1 Auto", None, Some("小额免费")),
        m("person-deepseek-v4-1-flash-261017", "DeepSeek V4.1 Flash", Some(0.01), Some("限时优惠")),
        m("seed-lite-7b", "豆包 2.1 Lite", Some(0.01), Some("限时优惠")),
        m("5", "豆包 2.1 Pro", Some(0.65), None),
        m("person-mimo-v2-6-flash", "MiMo V2.6 Flash", Some(0.03), None),
        m("person-qwen3-8-flash", "Qwen 3.8 Flash", Some(0.05), None),
        m("person-mimo-v2-6-pro", "MiMo V2.6 Pro", Some(0.07), None),
        m("person-glm-5-3-flash-261111", "GLM 5.3 Flash", Some(0.08), None),
        m("person-deepseek-v4-pro-ga-260813", "DeepSeek V4 Pro", Some(0.46), None),
        m("person-qwen4-max", "Qwen 4 Max", Some(0.47), Some("新上线")),
        m("person-qwen3-8-max", "Qwen 3.8 Max", Some(0.74), None),
        m("person-glm-5-3-261111", "GLM 5.3", Some(0.80), None),
        m("person-glm-5-4", "GLM 5.4", Some(0.80), Some("新上线")),
        m("person-kimi-k3-1-pro-261111", "Kimi K3.1 Pro", Some(0.95), None),
        m("person-kimi-k3-1-pro-highspeed-261111", "Kimi K3.1 Pro 高速", Some(1.44), None),
        m("person-kimi-k3-261111", "Kimi K3", Some(1.48), None),
    ]
}

/// Fetch the model list for one channel (the channel picker drives this, so
/// switching provider in 渠道账号管理 fetches *that* provider's models).
pub async fn fetch_models(channel: &str) -> Result<Value> {
    let id = ChannelId::parse(channel).ok_or_else(|| anyhow!("未知渠道: {channel}"))?;
    match id {
        ChannelId::Workbuddy => {
            let settings = crate::settings::GuiSettings::load();
            let preset = settings.models_preset();
            let client = reqwest::Client::new();
            let models = crate::providers::fetch_models(&client, &preset, &settings.api_key)
                .await
                .map_err(|e| anyhow!("拉取模型失败: {e}"))?;
            Ok(json!({ "models": models }))
        }
        // Doubao has no OpenAI `/models`; read its live model menu through a
        // usable account. Fall back to the curated list when no account is
        // available or the interface changes, so the picker is never empty.
        ChannelId::Doubao => {
            let live = match channels::first_usable() {
                Some(cred) => crate::channels::doubao_chat::fetch_models(&cred)
                    .await
                    .ok()
                    .filter(|m| !m.is_empty()),
                None => None,
            };
            let from_live = live.is_some();
            let mut models = live.unwrap_or_else(doubao_models);
            // Present every Doubao model under a `doubao/` prefix. The gateway
            // routes on that prefix (forward.rs), so these ids work side-by-side
            // with WorkBuddy models in the same client; the DSH/Codex writers
            // and the copy button all use the id as-is.
            for m in &mut models {
                if let Some(id) = m.get("id").and_then(|v| v.as_str()) {
                    if !id.starts_with("doubao/") {
                        m["id"] = json!(format!("doubao/{id}"));
                    }
                }
            }
            Ok(json!({ "models": models, "source": if from_live { "live" } else { "builtin" } }))
        }
    }
}

/// Doubao's models as `GuiModel`s with `doubao/`-prefixed ids, for the DSH/Codex
/// catalog writers so they offer Doubao models alongside WorkBuddy. Empty when
/// there is no usable Doubao account (nothing to write).
pub async fn doubao_gui_models() -> Vec<crate::providers::GuiModel> {
    if channels::first_usable().is_none() {
        return Vec::new();
    }
    match fetch_models("doubao").await {
        Ok(v) => v
            .get("models")
            .and_then(|m| serde_json::from_value::<Vec<crate::providers::GuiModel>>(m.clone()).ok())
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

/// Test the *channel's* upstream connectivity (not a single account) with a
/// minimal live request. WorkBuddy reuses the gateway probe; Doubao sends one
/// short chat through its first usable credential.
pub async fn test_connection(channel: &str) -> Result<Value> {
    let id = ChannelId::parse(channel).ok_or_else(|| anyhow!("未知渠道: {channel}"))?;
    let started = std::time::Instant::now();
    match id {
        ChannelId::Workbuddy => probe_workbuddy().await,
        ChannelId::Doubao => {
            let Some(cred) = channels::first_usable() else {
                return Ok(json!({
                    "ok": false,
                    "detail": "豆包账号池中没有可用账号（请先导入或扫码登录）",
                    "latency_ms": started.elapsed().as_millis() as u64,
                }));
            };
            match probe_doubao_cred(&cred).await {
                Ok(text) => {
                    let ms = started.elapsed().as_millis() as u64;
                    Ok(json!({
                        "ok": true,
                        "detail": format!("豆包上游响应正常 · {} · {} ms", truncate_text(text.trim(), 40), ms),
                        "latency_ms": ms,
                        "account": cred.nickname,
                    }))
                }
                Err(e) => {
                    let ms = started.elapsed().as_millis() as u64;
                    Ok(json!({
                        "ok": false,
                        "detail": format!("{} · {} ms", e, ms),
                        "latency_ms": ms,
                    }))
                }
            }
        }
    }
}

/// One short live chat through a specific Doubao credential; returns its reply
/// text on success. Used as Doubao's "refresh/test" probe.
async fn probe_doubao_cred(cred: &channels::DoubaoCredential) -> Result<String> {
    let req = crate::models::openai::OpenAIRequest {
        model: String::new(),
        messages: vec![crate::models::openai::Message {
            role: "user".into(),
            content: Some(crate::models::openai::MessageContent::Text("ping".into())),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }],
        max_tokens: Some(8),
        max_completion_tokens: None,
        temperature: None,
        top_p: None,
        stop: None,
        stream: None,
        stream_options: None,
        tools: None,
        tool_choice: None,
        extra: Default::default(),
    };
    let resp = crate::channels::doubao_chat::chat(&reqwest::Client::new(), cred, &req, None)
        .await
        .map_err(|e| anyhow!(e))?;
    Ok(resp
        .choices
        .first()
        .and_then(|c| c.message.content.clone())
        .unwrap_or_default())
}

/// Result of refreshing every Doubao account.
pub struct DoubaoRefresh {
    pub total: usize,
    pub ok: usize,
}

/// Read this account's Doubao "额度" (quota): remaining and total in the
/// current window, from `commerce/sale/subscription/quota/summary/`.
async fn doubao_quota(cred: &channels::DoubaoCredential) -> Result<(f64, f64)> {
    let v = crate::channels::doubao_chat::alice_post(
        cred,
        "/alice/commerce/sale/subscription/quota/summary/",
        json!({}),
    )
    .await
    .map_err(|e| anyhow!(e))?;
    let data = v.get("data").cloned().unwrap_or(Value::Null);
    // Amounts come back as strings and may carry thousands separators
    // (`"2,342"`) — strip commas/spaces before parsing, or every account whose
    // balance reaches four digits would silently fail to refresh.
    let num = |x: &Value| -> Option<f64> {
        if let Some(n) = x.as_f64() {
            return Some(n);
        }
        x.as_str().and_then(|s| {
            let cleaned: String = s.chars().filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-').collect();
            cleaned.parse().ok()
        })
    };
    let remaining = data.get("quota_remaining_amount").and_then(&num);
    // Total = sum of every balance-usage window's total_amount (granted quota).
    let total = data
        .get("quota_blance_usage")
        .and_then(|a| a.as_array())
        .map(|rows| rows.iter().filter_map(|r| r.get("total_amount").and_then(&num)).sum::<f64>())
        .filter(|t| *t > 0.0);
    match (remaining, total) {
        (Some(r), t) => Ok((r, t.unwrap_or(r))),
        // The membership overview carries the same figures under entitlements.
        _ => bail!("未读取到额度"),
    }
}

/// Probe every enabled Doubao account: refresh its 额度 and validate the login
/// (a live chat probe updates last_error). This is Doubao's "刷新积分/额度".
pub async fn refresh_doubao_accounts() -> DoubaoRefresh {
    let mut items = channels::load_doubao_credentials();
    let mut total = 0usize;
    let mut ok = 0usize;
    let mut changed = false;
    for cred in items.iter_mut() {
        if !cred.enabled {
            continue;
        }
        total += 1;
        match probe_doubao_cred(cred).await {
            Ok(_) => {
                ok += 1;
                if !cred.last_error.is_empty() {
                    cred.last_error.clear();
                    changed = true;
                }
            }
            Err(e) => {
                let msg = e.to_string();
                if cred.last_error != msg {
                    cred.last_error = msg;
                    changed = true;
                }
            }
        }
        // Quota is independent of the chat probe: read it even if chat failed
        // (a quota read can succeed where a chat is rate-limited).
        if let Ok((remaining, total_q)) = doubao_quota(cred).await {
            cred.quota_remaining = Some(remaining);
            cred.quota_total = Some(total_q);
            changed = true;
        }
    }
    if changed {
        let _ = channels::save_doubao_credentials(&items);
    }
    DoubaoRefresh { total, ok }
}

/// Run one account's daily 「从容开工」 sign-in.
///
/// Reads the campaign detail to find the `daily_signin` task; if today is
/// already checked in returns `already`; otherwise POSTs the landing check-in.
pub async fn doubao_checkin(id: &str) -> Result<Value> {
    // Load fresh, then launch → campaign group code.
    let Some(mut cred) = channels::find_doubao(id) else {
        bail!("豆包账号不存在: {id}");
    };
    let launch = crate::channels::doubao_chat::alice_post(&cred, "/alice/user/launch", json!({}))
        .await
        .map_err(|e| anyhow!(e))?;
    let group = launch
        .pointer("/data/ug_campaign_info/campaign_group_code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if group.is_empty() {
        return Ok(json!({ "status": "inactive", "message": "此账号当前没有每日签到活动" }));
    }
    let detail = crate::channels::doubao_chat::alice_post(
        &cred,
        "/alice/ug/campaign/v3/detail/",
        json!({ "campaign_group_code": group }),
    )
    .await
    .map_err(|e| anyhow!(e))?;
    // Find the daily_signin task.
    let Some(task) = daily_signin_task(&detail) else {
        return Ok(json!({ "status": "inactive", "message": "未找到每日签到任务" }));
    };
    let checked = task
        .pointer("/daily_checkin/checked_in_today")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if checked {
        let date = task
            .pointer("/daily_checkin/last_checkin_date")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !date.is_empty() {
            cred.last_checkin_date = date.to_string();
            let mut all = channels::load_doubao_credentials();
            if let Some(slot) = all.iter_mut().find(|c| c.id == id) {
                slot.last_checkin_date = date.to_string();
                let _ = channels::save_doubao_credentials(&all);
            }
        }
        return Ok(json!({ "status": "already", "message": "今日已签到" }));
    }
    // Submit the daily landing check-in.
    let resp = crate::channels::doubao_chat::alice_post(
        &cred,
        "/alice/ug/campaign/landing/checkin",
        json!({ "scene": group, "biz_params": {} }),
    )
    .await
    .map_err(|e| anyhow!(e))?;
    let got = resp
        .pointer("/data/checked_in")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // Refresh quota after a successful check-in.
    if let Ok((remaining, total_q)) = doubao_quota(&cred).await {
        let mut all = channels::load_doubao_credentials();
        if let Some(slot) = all.iter_mut().find(|c| c.id == id) {
            slot.quota_remaining = Some(remaining);
            slot.quota_total = Some(total_q);
            let _ = channels::save_doubao_credentials(&all);
        }
    }
    Ok(json!({
        "status": if got { "success" } else { "unconfirmed" },
        "message": if got { "签到成功" } else { "已提交，结果待确认" },
    }))
}

/// Pick the daily sign-in task out of a campaign `detail` payload. Matches on
/// `task_kind` (newer shape) or `campaign_code` (older), both `"daily_signin"`.
fn daily_signin_task(detail: &Value) -> Option<&Value> {
    detail
        .pointer("/data/tasks")
        .and_then(|t| t.as_array())
        .and_then(|a| {
            a.iter().find(|t| {
                t.get("task_kind").and_then(|v| v.as_str()) == Some("daily_signin")
                    || t.get("campaign_code").and_then(|v| v.as_str()) == Some("daily_signin")
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_daily_signin_task() {
        // Real shape observed from the live detail endpoint (2026-12).
        let detail = json!({
            "data": { "tasks": [
                { "campaign_code": "other_task", "task_kind": "watch" },
                { "campaign_code": "daily_signin", "task_kind": "daily_signin",
                  "daily_checkin": { "checked_in_today": true, "last_checkin_date": "2026-12-01",
                                     "reward": { "reward_amount": 200, "reward_type": "quota_grant" } } }
            ]}
        });
        let t = daily_signin_task(&detail).expect("daily_signin task");
        assert_eq!(t.pointer("/daily_checkin/checked_in_today").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(t.pointer("/daily_checkin/reward/reward_amount").and_then(|v| v.as_i64()), Some(200));
    }

    #[test]
    fn no_daily_signin_task_is_none() {
        let detail = json!({ "data": { "tasks": [{ "task_kind": "watch" }] } });
        assert!(daily_signin_task(&detail).is_none());
    }
}

#[cfg(test)]
mod quota_tests {
    use serde_json::json;

    #[test]
    fn quota_amounts_parse_with_thousands_separators() {
        // Mirrors the real shape: amounts are strings, and can reach four digits
        // with commas ("2,342"). A bare f64 parse fails on those.
        let num = |x: &serde_json::Value| -> Option<f64> {
            if let Some(n) = x.as_f64() { return Some(n); }
            x.as_str().and_then(|s| {
                let cleaned: String = s.chars().filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-').collect();
                cleaned.parse().ok()
            })
        };
        assert_eq!(num(&json!("150")), Some(150.0));
        assert_eq!(num(&json!("2,342")), Some(2342.0));
        assert_eq!(num(&json!(200)), Some(200.0));
        assert_eq!(num(&json!("")), None);
    }
}
