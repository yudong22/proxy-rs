//! Live model discovery and quota ("积分") refresh for Antigravity accounts.
//!
//! Both operations use the same `v1internal` gateway as generation, with the
//! account's own OAuth token and cached project id — the analogue of
//! WorkBuddy's point refresh and Doubao's quota probe, but keyed by
//! `remainingFraction` instead of a currency amount.

use super::AntigravityCredential;
use anyhow::Result;
use serde_json::{json, Value};

/// One model from `v1internal:fetchAvailableModels`, projected into the same
/// `GuiModel`-ish shape the channel model picker renders.
#[derive(Debug, Clone, PartialEq)]
pub struct AgModel {
    pub id: String,
    pub display_name: String,
    pub remaining_fraction: Option<f64>,
    pub disabled: bool,
    /// Context window from the upstream `maxTokens` (1M on every serving model).
    pub context_window: Option<u64>,
    /// Max output tokens from the upstream `maxOutputTokens`.
    pub max_output_tokens: Option<u64>,
    /// `supportsImages` as reported by the gateway.
    pub supports_images: bool,
    /// `supportsThinking` as reported by the gateway.
    pub supports_thinking: bool,
    /// The gateway accepts audio parts when any `supportedMimeTypes` entry is
    /// `audio/*`; all current models advertise mp3/flac/aac/wav/etc.
    pub supports_audio: bool,
}

/// `POST /v1internal:fetchAvailableModels {"project": ...}` via one account.
///
/// The caller must have ensured the token is fresh; this function does not
/// mutate or persist the credential.
pub async fn fetch_models(client: &reqwest::Client, cred: &AntigravityCredential) -> Result<Vec<AgModel>> {
    if cred.project_id.trim().is_empty() {
        anyhow::bail!("账号 {} 尚未发现 project", cred.email);
    }
    let v = post_action(client, cred, "fetchAvailableModels", &json!({"project": cred.project_id})).await?;
    let models = v.get("models").and_then(Value::as_object);
    let Some(models) = models else {
        anyhow::bail!("fetchAvailableModels 响应缺少 models");
    };
    let mut out: Vec<AgModel> = models
        .iter()
        .map(|(id, m)| AgModel {
            id: id.clone(),
            display_name: m
                .get("displayName")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(id)
                .to_string(),
            remaining_fraction: m
                .get("quotaInfo")
                .and_then(|q| q.get("remainingFraction"))
                .and_then(Value::as_f64),
            disabled: m.get("disabled").and_then(Value::as_bool).unwrap_or(false),
            context_window: m.get("maxTokens").and_then(Value::as_u64),
            max_output_tokens: m.get("maxOutputTokens").and_then(Value::as_u64),
            supports_images: m
                .get("supportsImages")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            supports_thinking: m
                .get("supportsThinking")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            supports_audio: m
                .get("supportedMimeTypes")
                .and_then(Value::as_object)
                .map(|t| {
                    t.iter()
                        .any(|(k, v)| v.as_bool().unwrap_or(false) && k.starts_with("audio/"))
                })
                .unwrap_or(false),
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// One quota bucket from `v1internal:retrieveUserQuota`.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaBucket {
    pub model_id: String,
    pub remaining_fraction: f64,
    pub reset_time: Option<String>,
}

/// `POST /v1internal:retrieveUserQuota {"project": ...}` via one account.
pub async fn fetch_quota(client: &reqwest::Client, cred: &AntigravityCredential) -> Result<Vec<QuotaBucket>> {
    if cred.project_id.trim().is_empty() {
        anyhow::bail!("账号 {} 尚未发现 project", cred.email);
    }
    let v = post_action(client, cred, "retrieveUserQuota", &json!({"project": cred.project_id})).await?;
    let buckets = v.get("buckets").and_then(Value::as_array).cloned().unwrap_or_default();
    Ok(buckets
        .iter()
        .filter_map(|b| {
            Some(QuotaBucket {
                model_id: b.get("modelId")?.as_str()?.to_string(),
                remaining_fraction: b.get("remainingFraction")?.as_f64()?,
                reset_time: b.get("resetTime").and_then(Value::as_str).map(str::to_string),
            })
        })
        .collect())
}

/// Refresh one account's cached quota: store the minimum `remainingFraction`
/// across all buckets as `quota_remaining`, plus the fetch timestamp.
///
/// Mirrors Doubao's `quota_remaining` field so the pool table can render the
/// same chip. Returns the stored fraction.
pub async fn refresh_quota(
    client: &reqwest::Client,
    cred: &mut AntigravityCredential,
) -> Result<f64> {
    let fraction = apply_quota(client, cred).await?;
    super::store::upsert_credential(cred.clone())?;
    Ok(fraction)
}

/// Read the quota and write it onto the credential *in memory* — no persistence.
///
/// Split out so the batch refresh can update a whole list and save once,
/// instead of rewriting the store file once per account.
async fn apply_quota(
    client: &reqwest::Client,
    cred: &mut AntigravityCredential,
) -> Result<f64> {
    let buckets = fetch_quota(client, cred).await?;
    let fraction = buckets
        .iter()
        .map(|b| b.remaining_fraction)
        .fold(f64::INFINITY, f64::min);
    let fraction = if fraction.is_finite() { fraction } else { 1.0 };
    cred.quota_remaining = Some(fraction);
    cred.quota_fetched_at_ms = Some(crate::util::unix_millis());
    // A live, authorised quota read proves the login works; clear stale errors.
    cred.last_error.clear();
    Ok(fraction)
}

/// Refresh every enabled account's quota, persisting each result. Returns a
/// report shaped like Doubao's, so the pool-wide refresh can log one line.
pub async fn refresh_all_quotas(client: &reqwest::Client) -> QuotaRefreshReport {
    let mut report = QuotaRefreshReport::default();
    let mut items = super::load_credentials();
    for cred in items.iter_mut() {
        if !cred.enabled {
            continue;
        }
        report.total += 1;
        match apply_quota(client, cred).await {
            Ok(f) => {
                report.ok += 1;
                report.details.push(json!({"id": cred.id, "label": cred.label, "remainingFraction": f}));
            }
            Err(e) => {
                let msg = e.to_string();
                cred.last_error = msg.clone();
                report.details.push(json!({"id": cred.id, "label": cred.label, "error": msg}));
            }
        }
    }
    let _ = super::save_credentials(&items);
    report
}

#[derive(Debug, Clone, Default)]
pub struct QuotaRefreshReport {
    pub total: usize,
    pub ok: usize,
    pub details: Vec<Value>,
}

async fn post_action(
    client: &reqwest::Client,
    cred: &AntigravityCredential,
    action: &str,
    body: &Value,
) -> Result<Value> {
    let url = super::action_url(action, "");
    let resp = super::apply_headers(client.post(&url), cred.bearer())
        .json(body)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("{action} 请求失败: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("{action} 返回 {status}: {}", crate::util::truncate(&text, 300));
    }
    serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("{action} 非 JSON: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_fraction_min_across_buckets() {
        let buckets = vec![
            QuotaBucket { model_id: "a".into(), remaining_fraction: 0.5, reset_time: None },
            QuotaBucket { model_id: "b".into(), remaining_fraction: 0.25, reset_time: None },
        ];
        let f = buckets.iter().map(|b| b.remaining_fraction).fold(f64::INFINITY, f64::min);
        assert_eq!(f, 0.25);
    }
}
