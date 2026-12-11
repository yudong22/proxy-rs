//! Antigravity access-token renewal.
//!
//! Google's token endpoint returns a fresh `access_token` for a `refresh_token`
//! grant. Two concurrent renewals of the same account are wasteful and can race
//! the store, so refreshes are serialised per credential id exactly like
//! [`crate::workbuddy_auth::refresh`]: a process-global map of `tokio::Mutex`
//! keyed by id, and a re-read of the store under the lock so a loser adopts the
//! winner's token instead of spending the refresh token a second time.

use super::{AntigravityCredential, RefreshReport, RefreshResult};
use anyhow::Result;

/// Per-account refresh locks (id → mutex).
fn refresh_locks() -> &'static std::sync::Mutex<
    std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>,
> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    LOCKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn refresh_lock_for(id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    let mut map = refresh_locks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.entry(id.to_string())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Refresh one credential's access token and persist the result.
///
/// On success `cred` is updated in place and the store holds the fresh copy.
/// A refresh response that omits `refresh_token` keeps the existing one (Google
/// does this on routine renewals; clearing it would strand the account).
pub async fn refresh_access_token(
    client: &reqwest::Client,
    cred: &mut AntigravityCredential,
) -> Result<()> {
    let lock = refresh_lock_for(&cred.id);
    let _guard = lock.lock().await;

    // Another task may have refreshed while we waited — adopt its result. The
    // test is "the stored access token differs from ours", not usability:
    // a cooled/disabled account still has a valid fresh token we must not
    // re-spend the refresh token for.
    if let Some(stored) = super::store::load_credentials()
        .into_iter()
        .find(|c| c.id == cred.id)
    {
        if stored.access_token != cred.access_token
            && !stored.access_token.is_empty()
            && stored.refresh_token == cred.refresh_token
        {
            *cred = stored;
            return Ok(());
        }
    }

    if cred.refresh_token.trim().is_empty() {
        anyhow::bail!("该账号没有 refresh_token，无法自动续期；请重新粘贴");
    }

    let client_id = super::client_id()?;
    let client_secret = super::client_secret()?;
    let now = crate::util::unix_millis();
    let resp = client
        .post(super::token_url())
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("User-Agent", "Go-http-client/2.0")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("refresh_token", cred.refresh_token.as_str()),
        ])
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("刷新请求失败: {e}"))?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(
            "刷新端点返回 {}: {}",
            status,
            crate::util::truncate(&body, 300)
        );
    }
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| anyhow::anyhow!("刷新响应非 JSON: {e}"))?;
    let access = v
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("刷新响应缺少 access_token: {}", crate::util::truncate(&body, 200)))?
        .to_string();

    cred.access_token = access;
    if let Some(rt) = v.get("refresh_token").and_then(serde_json::Value::as_str) {
        if !rt.is_empty() {
            cred.refresh_token = rt.to_string();
        }
    }
    if let Some(secs) = v.get("expires_in").and_then(serde_json::Value::as_i64) {
        if secs > 0 {
            cred.expires_at_ms = Some(now.saturating_add(secs.saturating_mul(1000)));
        }
    }
    cred.last_error.clear();
    cred.relogin_required_since_ms = None;
    cred.last_refresh_at_ms = Some(now);
    super::store::upsert_credential(cred.clone())?;
    Ok(())
}

/// Whether a refresh failure means the account needs a fresh login.
///
/// `invalid_grant` and a missing refresh token are terminal (the grant was
/// revoked); transient network/5xx errors are not.
pub fn refresh_failure_needs_relogin(cred: &AntigravityCredential, error: &str) -> bool {
    cred.refresh_token.trim().is_empty()
        || error.contains("invalid_grant")
        || error.contains("invalid_request")
}

/// Persist a refresh failure verdict (so the GUI badge keeps showing it).
pub fn mark_refresh_failure(cred: &AntigravityCredential, error: &str, needs_relogin: bool) {
    let mut updated = cred.clone();
    updated.last_error = error.to_string();
    if needs_relogin && updated.relogin_required_since_ms.is_none() {
        updated.relogin_required_since_ms = Some(crate::util::unix_millis());
    }
    let _ = super::store::upsert_credential(updated);
}

/// Renew every enabled account due for a refresh. Sequential by design: the
/// token endpoint penalises bursts, and the pass is cheap when nothing is due.
pub async fn refresh_due(client: &reqwest::Client) -> RefreshReport {
    let now = crate::util::unix_millis();
    let candidates: Vec<AntigravityCredential> = super::store::load_credentials()
        .into_iter()
        .filter(|c| c.enabled && c.needs_refresh(now))
        .collect();
    let mut report = RefreshReport {
        total: candidates.len(),
        ..Default::default()
    };
    for mut cred in candidates {
        match refresh_access_token(client, &mut cred).await {
            Ok(()) => {
                report.refreshed += 1;
                report.details.push(RefreshResult {
                    id: cred.id.clone(),
                    label: cred.label.clone(),
                    refreshed: true,
                    error: String::new(),
                    needs_relogin: false,
                });
            }
            Err(e) => {
                let msg = e.to_string();
                let needs_relogin = refresh_failure_needs_relogin(&cred, &msg);
                mark_refresh_failure(&cred, &msg, needs_relogin);
                report.failed += 1;
                if needs_relogin {
                    report.needs_relogin += 1;
                }
                report.details.push(RefreshResult {
                    id: cred.id.clone(),
                    label: cred.label.clone(),
                    refreshed: false,
                    error: msg,
                    needs_relogin,
                });
            }
        }
    }
    report
}
