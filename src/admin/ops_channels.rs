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
    }
    Ok(json!({ "ok": true }))
}

/// Test an account against its upstream with a minimal request.
///
/// Note: WorkBuddy accounts reuse the gateway's existing chat path and report
/// only status/text, never tokens.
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
    }
}

/// Test the *channel's* upstream connectivity (not a single account) with a
/// minimal live request. WorkBuddy reuses the gateway probe.
pub async fn test_connection(channel: &str) -> Result<Value> {
    let id = ChannelId::parse(channel).ok_or_else(|| anyhow!("未知渠道: {channel}"))?;
    match id {
        ChannelId::Workbuddy => probe_workbuddy().await,
    }
}
