//! `loadCodeAssist` project discovery.
//!
//! Antigravity requests carry a `project`. A consumer login usually already has
//! one (`cloudaicompanionProject`); when it does not, the account must be
//! onboarded first. The MVP fetches and caches the project and reports a clear
//! error when none exists — it does **not** fall back to a random project id
//! (the community hack is unreliable for free accounts and the official client
//! never guesses).

use super::AntigravityCredential;

/// Fetch (and cache into the credential) the Cloud Code project id.
///
/// Returns the project id. When the account has no project and onboarding does
/// not produce one, this is an error the caller surfaces verbatim so the
/// operator knows the account is not eligible — not an opaque 400 later.
pub async fn resolve_project(
    client: &reqwest::Client,
    cred: &mut AntigravityCredential,
) -> anyhow::Result<String> {
    if !cred.project_id.trim().is_empty() {
        return Ok(cred.project_id.clone());
    }
    let project = load_code_assist(client, &cred.access_token).await?;
    cred.project_id = project.clone();
    super::store::upsert_credential(cred.clone())?;
    Ok(project)
}

/// One `POST /v1internal:loadCodeAssist` call.
pub async fn load_code_assist(
    client: &reqwest::Client,
    access_token: &str,
) -> anyhow::Result<String> {
    let url = super::action_url("loadCodeAssist", "");
    let body = serde_json::json!({"metadata": {"ideType": "ANTIGRAVITY"}});
    let resp = super::apply_headers(client.post(&url), access_token)
        .json(&body)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("loadCodeAssist 请求失败: {e}"))?;

    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(
            "loadCodeAssist 返回 {}: {}",
            status,
            crate::util::truncate(&text, 300)
        );
    }
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("loadCodeAssist 非 JSON: {e}"))?;

    // `cloudaicompanionProject` may be a bare string or an `{id}` object.
    let project = match v.get("cloudaicompanionProject") {
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(obj) => obj
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        None => String::new(),
    };

    if project.is_empty() {
        // Surface the tiers so the operator sees why the account has no project.
        let tiers = v
            .get("allowedTiers")
            .map(|t| t.to_string())
            .unwrap_or_else(|| "[]".to_string());
        anyhow::bail!(
            "该账号没有 Cloud Code 项目（未在 Antigravity 中开通）。allowedTiers={}",
            crate::util::truncate(&tiers, 300)
        );
    }
    Ok(project)
}
