//! Antigravity account operations for the admin console.
//!
//! Parallels [`super::ops_identities`] but over [`crate::antigravity`]'s store:
//! add by pasting a refresh token / auth code, list (masked), toggle, delete and
//! refresh. The pool reload is driven by the RPC layer after each mutation.

use super::*;
use crate::antigravity::{AntigravityCredential, LoginInput};

/// Masked row shape the console renders (never the raw token).
pub fn antigravity_credential_json(c: &AntigravityCredential) -> Value {
    let now = crate::util::unix_millis();
    let state = if !c.enabled {
        "disabled"
    } else if c.is_cooling_down(now) {
        "cooldown"
    } else if c.relogin_required_since_ms.is_some() {
        "relogin"
    } else if !c.is_usable(now) {
        "expired"
    } else {
        "ok"
    };
    json!({
        "id": c.id,
        "label": c.label,
        "email": c.email,
        "projectId": c.project_id,
        "enabled": c.enabled,
        "state": state,
        "maskedToken": c.masked_token(),
        "expiresAtMs": c.expires_at_ms,
        "lastError": c.last_error,
        "hasProject": !c.project_id.trim().is_empty(),
        "needsRelogin": c.enabled && c.relogin_required_since_ms.is_some(),
        "quotaRemaining": c.quota_remaining,
        "quotaFetchedAtMs": c.quota_fetched_at_ms,
    })
}

/// All accounts, masked, in store order.
pub fn antigravity_accounts_json() -> Value {
    let rows: Vec<Value> = crate::antigravity::load_credentials()
        .iter()
        .map(antigravity_credential_json)
        .collect();
    json!({ "accounts": rows })
}

/// Add (or replace) an account from a pasted login.
pub async fn add_antigravity_account(
    client: &reqwest::Client,
    input: &Value,
    label: &str,
) -> Result<Value> {
    let input = LoginInput::from_json(input)?;
    let cred = crate::antigravity::exchange_and_build(client, input, label).await?;
    Ok(json!({
        "ok": true,
        "id": cred.id,
        "label": cred.label,
        "email": cred.email,
        "projectId": cred.project_id,
        "project_error": if cred.project_id.trim().is_empty() { cred.last_error.clone() } else { String::new() },
    }))
}

/// Mint a Google consent URL the console can open/copy (step 1 of the login).
pub fn start_antigravity_login(redirect_uri: Option<&str>, label: &str) -> Result<Value> {
    let started = crate::antigravity::start_login(redirect_uri, label);
    Ok(json!({
        "ok": true,
        "state": started.state,
        "url": started.url,
        "redirect_uri": started.redirect_uri,
    }))
}

/// Poll a pending consent. `code` comes from the browser's redirect URL; when
/// it is supplied the account is exchanged and stored here (auto-fill).
pub async fn poll_antigravity_login(
    client: &reqwest::Client,
    state: &str,
    code: Option<&str>,
) -> Result<Value> {
    let poll = crate::antigravity::poll_login(client, state, code).await;
    Ok(serde_json::to_value(poll)?)
}

pub fn delete_antigravity_account(id: &str) -> Result<Value> {
    if !crate::antigravity::delete_credential(id)? {
        bail!("账号不存在: {id}");
    }
    Ok(json!({ "ok": true }))
}

pub fn set_antigravity_enabled(id: &str, enabled: bool) -> Result<Value> {
    let mut items = crate::antigravity::load_credentials();
    let Some(slot) = items.iter_mut().find(|c| c.id == id) else {
        bail!("账号不存在: {id}");
    };
    slot.enabled = enabled;
    crate::antigravity::save_credentials(&items)?;
    Ok(json!({ "ok": true, "enabled": enabled }))
}

/// Force a token refresh (and re-resolve the project if it was missing).
pub async fn refresh_antigravity_account(client: &reqwest::Client, id: &str) -> Result<Value> {
    let Some(mut cred) = crate::antigravity::load_credentials()
        .into_iter()
        .find(|c| c.id == id)
    else {
        bail!("账号不存在: {id}");
    };
    crate::antigravity::refresh_access_token(client, &mut cred)
        .await
        .map_err(|e| anyhow!("刷新失败: {e}"))?;
    if cred.project_id.trim().is_empty() {
        let _ = crate::antigravity::resolve_project(client, &mut cred).await;
    }
    Ok(antigravity_credential_json(&cred))
}

/// Fetch the live model list through a usable account, in the account pool.
///
/// Mirrors `ops_channels::fetch_models` for Doubao: prefer a live account, fall
/// back to the curated static ladder so the picker is never empty. Every id is
/// prefixed with `antigravity/` — the gateway routes on that prefix.
pub async fn fetch_antigravity_models(client: &reqwest::Client) -> Result<Value> {
    let mut cred = crate::antigravity::ordered()
        .into_iter()
        .find(|c| c.enabled && c.is_usable(crate::util::unix_millis()))
        .or_else(crate::antigravity::first_enabled);
    let mut from_live = false;
    let mut models: Vec<Value> = Vec::new();
    if let Some(c) = cred.as_mut() {
        if c.needs_refresh(crate::util::unix_millis()) {
            let _ = crate::antigravity::refresh_access_token(client, c).await;
        }
        if c.project_id.trim().is_empty() {
            let _ = crate::antigravity::resolve_project(client, c).await;
        }
        if let Ok(live) = crate::antigravity::fetch_models(client, c).await {
            from_live = !live.is_empty();
            models = live
                .into_iter()
                // `disabled` = paid-only; `is_chat_model` drops the IDE's Tab,
                // image-generation and helper models that cannot serve a chat
                // request (see its doc for the per-id evidence).
                .filter(|m| !m.disabled && crate::antigravity::is_chat_model(&m.id))
                .map(|m| {
                    json!({
                        "id": format!("antigravity/{}", m.id),
                        "name": m.display_name,
                        "points_ratio": null,
                        "quota_remaining": m.remaining_fraction,
                        // Capabilities are taken from the gateway's own
                        // `fetchAvailableModels` answer rather than assumed:
                        // every serving model reports 1M context, image support
                        // and an `audio/*` mime entry.
                        "context_window": m.context_window,
                        "max_output_tokens": m.max_output_tokens,
                        "supports_images": m.supports_images,
                        "supports_audio": m.supports_audio,
                        "supports_reasoning": m.supports_thinking,
                        // Gemini's thinking budget maps cleanly onto the three
                        // tiers DSH/Codex understand, so the picker gets a real
                        // Effort menu instead of the historical single `high`.
                        "reasoning_efforts": if m.supports_thinking {
                            Some(vec!["low", "medium", "high"])
                        } else {
                            None
                        },
                        "default_reasoning_effort": if m.supports_thinking {
                            Some("medium")
                        } else {
                            None
                        },
                    })
                })
                .collect();
        }
    }
    if models.is_empty() {
        models = crate::antigravity::model_ids()
            .into_iter()
            .map(|id| json!({"id": format!("antigravity/{id}"), "name": id}))
            .collect();
    }
    Ok(json!({ "models": models, "source": if from_live { "live" } else { "builtin" } }))
}

/// Refresh quota for one account (the "刷新积分" button).
pub async fn refresh_antigravity_quota(client: &reqwest::Client, id: &str) -> Result<Value> {
    let mut cred = crate::antigravity::load_credentials()
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| anyhow!("账号不存在: {id}"))?;
    if cred.needs_refresh(crate::util::unix_millis()) {
        crate::antigravity::refresh_access_token(client, &mut cred)
            .await
            .map_err(|e| anyhow!("刷新令牌失败: {e}"))?;
    }
    let fraction = crate::antigravity::catalog::refresh_quota(client, &mut cred)
        .await
        .map_err(|e| anyhow!("刷新额度失败: {e}"))?;
    Ok(json!({"ok": true, "remainingFraction": fraction, "row": antigravity_credential_json(&cred)}))
}

/// Refresh quota for every enabled account (the pool-wide "刷新全部积分").
pub async fn refresh_all_antigravity_quotas(client: &reqwest::Client) -> Result<Value> {
    let report = crate::antigravity::catalog::refresh_all_quotas(client).await;
    Ok(json!({
        "total": report.total,
        "ok": report.ok,
        "details": report.details,
    }))
}

/// Antigravity models as `GuiModel`s for the DSH / Codex config writers.
///
/// Empty when no Antigravity account is configured, so a writer never offers
/// ids this gateway cannot route. Ids carry the `antigravity/` prefix the
/// forwarder routes on.
pub async fn antigravity_gui_models() -> Vec<crate::providers::GuiModel> {
    if crate::antigravity::load_credentials()
        .iter()
        .all(|c| !c.enabled)
    {
        return Vec::new();
    }
    let Ok(v) = fetch_antigravity_models(&reqwest::Client::new()).await else {
        return Vec::new();
    };
    v.get("models")
        .and_then(|m| serde_json::from_value::<Vec<crate::providers::GuiModel>>(m.clone()).ok())
        .unwrap_or_default()
}
