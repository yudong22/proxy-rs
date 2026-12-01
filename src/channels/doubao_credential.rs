//! The Doubao Work identity kind: a login-state token plus its browser cookies.
//!
//! Doubao Work is an Electron client. Its login state lives on disk, not in a
//! vendor OAuth service we can drive: an `msToken` in Chromium Local Storage,
//! and a set of `*.doubao.com` cookies in the Chromium cookie store. Importing
//! that state lets the gateway call the upstream directly, with the desktop
//! client closed.

use serde::{Deserialize, Serialize};
use sha2::Digest;

/// One cookie carried into an upstream request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
}

/// One imported Doubao Work login state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoCredential {
    /// Stable short id (`db-<6 hex>`), derived from the account id so a token
    /// rotation is an update of the same row, not a new account.
    pub id: String,
    #[serde(default)]
    pub label: String,
    /// The `msToken` from Local Storage / Cookies. Opaque to us.
    #[serde(default)]
    pub ms_token: String,
    #[serde(default)]
    pub cookies: Vec<DoubaoCookie>,
    /// ByteDance user id from `rtokens.user_unique_id` / `/saman` — this is the
    /// upstream `device_id` (tea_uuid) the chat endpoint requires.
    #[serde(default)]
    pub uid: String,
    /// Doubao `web_id` from `rtokens.web_id`. Sent as the upstream `web_id`
    /// query param; without it (and `uid`) the chat endpoint rejects the user.
    #[serde(default)]
    pub web_id: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub sec_user_id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub cooldown_until_ms: Option<i64>,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub created_at_ms: i64,
    /// Doubao "额度" (quota) remaining, as reported by the commerce quota API.
    /// `None` until refreshed. This is Doubao's analogue of WorkBuddy points.
    #[serde(default)]
    pub quota_remaining: Option<f64>,
    /// Total granted quota in the current window, for a "150/200" display.
    #[serde(default)]
    pub quota_total: Option<f64>,
    /// Last daily check-in date (server-local YYYY-MM-DD), for the UI to show
    /// whether today's 「从容开工」 daily sign-in is done.
    #[serde(default)]
    pub last_checkin_date: String,
}

fn default_true() -> bool {
    true
}

impl DoubaoCredential {
    /// The bearer value sent upstream. Doubao's own client uses `msToken`;
    /// cookies are sent alongside it rather than instead of it.
    pub fn bearer(&self) -> &str {
        &self.ms_token
    }

    /// Whether this credential may serve a request right now.
    pub fn is_usable(&self, now_ms: i64) -> bool {
        self.enabled
            && !self.ms_token.is_empty()
            && !matches!(self.cooldown_until_ms, Some(until) if now_ms < until)
    }

    /// A `Cookie` header value built from the stored cookies.
    pub fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .filter(|c| !c.value.is_empty())
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// A short id that does not change when the token is refreshed.
    pub fn id_for(uid: &str) -> String {
        let digest = sha2::Sha256::digest(uid.as_bytes());
        let hex: String = digest.iter().take(3).map(|b| format!("{b:02x}")).collect();
        format!("db-{hex}")
    }
}

/// First credential that can serve a request right now (enabled, not cooling,
/// has a token). Used by the minimal Doubao chat path; a full pool/rotation can
/// replace this without touching callers.
pub fn first_usable() -> Option<DoubaoCredential> {
    let now = crate::util::unix_millis();
    super::load_doubao_credentials()
        .into_iter()
        .find(|c| c.is_usable(now))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_is_stable_and_short() {
        let a = DoubaoCredential::id_for("1967442514159468");
        let b = DoubaoCredential::id_for("1967442514159468");
        assert_eq!(a, b);
        assert!(a.starts_with("db-"));
        assert_eq!(a.len(), 9);
        assert_ne!(a, DoubaoCredential::id_for("other-uid"));
    }

    #[test]
    fn cookie_header_skips_empty_values() {
        let c = DoubaoCredential {
            cookies: vec![
                DoubaoCookie { name: "msToken".into(), value: "a".into(), domain: ".doubao.com".into() },
                DoubaoCookie { name: "empty".into(), value: "".into(), domain: ".doubao.com".into() },
            ],
            ..Default::default()
        };
        assert_eq!(c.cookie_header(), "msToken=a");
    }
}
