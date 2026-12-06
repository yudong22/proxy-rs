//! Antigravity OAuth credential shapes, ids and usability rules.
//!
//! An Antigravity account is a Google OAuth login against the Cloud Code
//! gateway: a short-lived `access_token` (~1h), a long-lived `refresh_token`,
//! and a `project_id` discovered via `loadCodeAssist`. Presenting the access
//! token as a Bearer credential (plus the IDE fingerprint headers) reproduces a
//! genuine Antigravity client's requests.
//!
//! Storage shape deliberately mirrors [`crate::workbuddy_auth::ApiKeyEntry`] —
//! a flat list keyed by a stable id, with no ordering/default machinery — since
//! the Antigravity pool is selection-only in the MVP.

use crate::workbuddy_auth::mask_secret;

/// One Antigravity account.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityCredential {
    /// Stable short id (`ag-<6 hex>`), derived from the Google account identity
    /// (email → sub → refresh token hash), so a token rotation updates the same
    /// row instead of adding a new one.
    pub id: String,
    #[serde(default)]
    pub label: String,
    /// Google account email from `userinfo`; the human handle for the row.
    #[serde(default)]
    pub email: String,
    /// Google account `sub` (stable numeric id). Preferred identity key.
    #[serde(default)]
    pub sub: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// Epoch ms when `access_token` expires. `None` if unknown.
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
    /// Cloud Code project id from `loadCodeAssist`; cached after first fetch.
    #[serde(default)]
    pub project_id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub cooldown_until_ms: Option<i64>,
    #[serde(default)]
    pub last_error: String,
    /// Set when a refresh was rejected (invalid_grant / revoked): the account
    /// needs a fresh login, and the GUI badge should keep saying so.
    #[serde(default)]
    pub relogin_required_since_ms: Option<i64>,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub last_refresh_at_ms: Option<i64>,
    /// Lowest `remainingFraction` from `retrieveUserQuota`, cached by the
    /// account-pool quota refresh (the Antigravity analogue of WorkBuddy points
    /// and Doubao's `quota_remaining`).
    #[serde(default)]
    pub quota_remaining: Option<f64>,
    /// Epoch ms of the last successful quota read.
    #[serde(default)]
    pub quota_fetched_at_ms: Option<i64>,
}

fn default_true() -> bool {
    true
}

/// Access tokens live ~1h; renew this long before they lapse so an in-flight
/// request never starts with a token that dies mid-generation.
const REFRESH_MARGIN_MS: i64 = 60_000;

/// Unknown-expiry backstop: if the token endpoint gave no `expires_in`, renew
/// after this long so the credential is not treated as eternally fresh.
pub(crate) const UNKNOWN_EXPIRY_REFRESH_AFTER_MS: i64 = 6 * 60 * 60 * 1000;

impl AntigravityCredential {
    /// Stable id from the account identity, preferring the immutable Google
    /// `sub`, then email, and finally the refresh token (last resort so a
    /// token-only import still gets a deterministic id).
    pub fn id_for(sub: &str, email: &str, refresh_token: &str) -> String {
        let material = if !sub.trim().is_empty() {
            sub.trim()
        } else if !email.trim().is_empty() {
            email.trim()
        } else {
            refresh_token.trim()
        };
        crate::workbuddy_auth::short_id("ag", material.as_bytes())
    }

    pub fn is_cooling_down(&self, now_ms: i64) -> bool {
        matches!(self.cooldown_until_ms, Some(until) if now_ms < until)
    }

    /// Healthy enough to serve right now: enabled, not cooling, token present
    /// and not within the refresh margin of expiry.
    pub fn is_usable(&self, now_ms: i64) -> bool {
        self.enabled
            && !self.access_token.is_empty()
            && !self.is_cooling_down(now_ms)
            && match self.expires_at_ms {
                Some(exp) => now_ms < exp - REFRESH_MARGIN_MS,
                None => true,
            }
    }

    /// Whether to renew the access token before spending a request.
    pub fn needs_refresh(&self, now_ms: i64) -> bool {
        if !self.enabled || self.refresh_token.is_empty() {
            return false;
        }
        match self.expires_at_ms {
            Some(exp) => now_ms >= exp - REFRESH_MARGIN_MS,
            None => match self.last_refresh_at_ms {
                Some(last) => now_ms - last >= UNKNOWN_EXPIRY_REFRESH_AFTER_MS,
                None => false,
            },
        }
    }

    pub fn bearer(&self) -> &str {
        &self.access_token
    }

    pub fn masked_token(&self) -> String {
        mask_secret(&self.access_token)
    }
}

/// `CredentialPool<AntigravityCredential>` compatibility (kept out of
/// `session_pool.rs` so that module does not depend on `antigravity`, which
/// would form a new import cycle).
impl crate::session_pool::PoolCredential for AntigravityCredential {
    fn id(&self) -> &str {
        &self.id
    }
    fn label(&self) -> &str {
        &self.label
    }
    fn is_enabled(&self) -> bool {
        self.enabled
    }
    fn is_usable(&self, now_ms: i64) -> bool {
        AntigravityCredential::is_usable(self, now_ms)
    }
    fn needs_refresh(&self, now_ms: i64) -> bool {
        AntigravityCredential::needs_refresh(self, now_ms)
    }
    fn points(&self) -> Option<f64> {
        self.quota_remaining
    }
    fn set_cooldown(&mut self, until_ms: i64, message: &str) {
        self.cooldown_until_ms = Some(until_ms);
        self.last_error = message.to_string();
    }
    fn clear_cooldown(&mut self) {
        self.cooldown_until_ms = None;
        self.last_error.clear();
    }
    fn cooldown_until_ms(&self) -> Option<i64> {
        self.cooldown_until_ms
    }
    fn inherit_cooldown_from(&mut self, previous: &Self) {
        self.cooldown_until_ms = previous.cooldown_until_ms;
        self.last_error = previous.last_error.clone();
    }
}

/// Antigravity-specific pool helpers: reloading from its own store.
impl crate::session_pool::CredentialPool<AntigravityCredential> {
    pub async fn reload_from_store(&self) {
        self.reload(super::ordered()).await;
    }
}

/// Antigravity pool handle.
pub type SharedAntigravityPool =
    std::sync::Arc<crate::session_pool::CredentialPool<AntigravityCredential>>;

#[cfg(test)]
mod tests {
    use super::*;

    fn cred() -> AntigravityCredential {
        AntigravityCredential {
            access_token: "ya29.aaaaaaaaaaaa".into(),
            refresh_token: "1//rrrrrrrrrrrr".into(),
            enabled: true,
            expires_at_ms: Some(10_000_000),
            ..Default::default()
        }
    }

    #[test]
    fn id_is_stable_and_prefers_sub() {
        let a = AntigravityCredential::id_for("123", "a@x.com", "rt");
        let b = AntigravityCredential::id_for("123", "other@x.com", "rt2");
        assert_eq!(a, b);
        assert!(a.starts_with("ag-"));
    }

    #[test]
    fn needs_refresh_within_margin() {
        let c = cred();
        assert!(c.needs_refresh(10_000_000 - 60_000));
        assert!(!c.needs_refresh(10_000_000 - 120_000));
    }

    #[test]
    fn is_usable_respects_cooldown() {
        let mut c = cred();
        c.cooldown_until_ms = Some(5_000);
        assert!(!c.is_usable(1_000));
        assert!(c.is_usable(6_000));
    }
}
