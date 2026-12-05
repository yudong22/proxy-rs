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
