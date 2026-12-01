//! Shared types for the multi-channel account manager.
//!
//! These are the wire shapes exchanged between the admin RPC and the settings
//! UI. They deliberately carry no secrets: discovery rows show masked uids and
//! a preview token, and the preview token maps to real paths only in memory.

use serde::{Deserialize, Serialize};

/// Built-in channels the account manager can scan and import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelId {
    /// WorkBuddy / CodeBuddy login-state credentials (`workbuddy-credentials.json`).
    Workbuddy,
    /// Doubao Work (豆包工作) login state from Chromium Local Storage + Cookies.
    Doubao,
}

impl ChannelId {
    pub fn as_str(self) -> &'static str {
        match self {
            ChannelId::Workbuddy => "workbuddy",
            ChannelId::Doubao => "doubao",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "workbuddy" | "workbuddy-cn" | "workbuddy-i" => Some(ChannelId::Workbuddy),
            "doubao" | "doubao-work" | "豆包工作" => Some(ChannelId::Doubao),
            _ => None,
        }
    }
}

/// One scanned credential file/entry, as shown in the UI's discovery table.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DetectedCredential {
    /// Opaque channel-local path/key. Never a token; used only as the identity
    /// of a discovery row when the operator asks to import it.
    pub path: String,
    pub channel: String,
    pub file_name: String,
    pub uid_masked: String,
    pub nickname: String,
    pub domain: String,
    /// Whether the credential is parseable (not whether the upstream accepts it).
    pub valid: bool,
    pub already_imported: bool,
    /// Human-readable reason when `valid` is false or import needs a step.
    pub error: String,
    pub mtime_ms: i64,
    pub size: u64,
}

/// One candidate directory scanned for credentials.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ScannedDir {
    pub path: String,
    pub exists: bool,
    pub file_count: usize,
}

/// The full response of a `channels_discover` call.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiscoveryResult {
    pub channel: String,
    pub dirs: Vec<ScannedDir>,
    pub files: Vec<DetectedCredential>,
    /// Short-lived token that must be echoed back by `channels_import`.
    pub preview_token: String,
    pub valid_count: usize,
    pub importable_count: usize,
}

/// One entry in the channel picker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelInfo {
    pub id: String,
    pub display_name: String,
    pub enabled: bool,
    /// Where the scanner looks by default, for UI display.
    pub auth_hint: String,
    /// Number of imported, enabled accounts in this channel's pool. Lets the UI
    /// show which provider(s) actually have credentials to serve.
    #[serde(default)]
    pub account_count: usize,
}

/// Mask a uid the same way `workbuddy_auth` masks tokens: keep a short prefix
/// and suffix so the operator can recognise an account without leaking it.
pub fn mask_uid(uid: &str) -> String {
    let chars: Vec<char> = uid.chars().collect();
    if chars.len() <= 8 {
        return "***".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_ids_parse_from_display_names() {
        assert_eq!(ChannelId::parse("doubao"), Some(ChannelId::Doubao));
        assert_eq!(ChannelId::parse("豆包工作"), Some(ChannelId::Doubao));
        assert_eq!(ChannelId::parse("workbuddy-cn"), Some(ChannelId::Workbuddy));
        assert_eq!(ChannelId::parse("nonsense"), None);
    }

    #[test]
    fn masking_keeps_only_the_edges() {
        assert_eq!(mask_uid("12345678"), "***");
        assert_eq!(mask_uid("1234567890"), "1234…7890");
    }

    /// The settings UI reads these payloads in snake_case (`valid_count`,
    /// `already_imported`, …). A `camelCase` rename here silently produced
    /// "检测到 0 个有效登录态" while rows still showed 可导入 — pin the keys.
    #[test]
    fn discovery_payload_is_snake_case_for_the_ui() {
        let result = DiscoveryResult {
            channel: "doubao".into(),
            valid_count: 1,
            preview_token: "t".into(),
            files: vec![DetectedCredential {
                valid: true,
                already_imported: false,
                file_name: "f".into(),
                uid_masked: "u".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let v = serde_json::to_value(&result).unwrap();
        for key in ["valid_count", "preview_token", "importable_count"] {
            assert!(v.get(key).is_some(), "missing {key}: {v}");
            assert!(v.get("validCount").is_none());
        }
        let file = &v["files"][0];
        for key in ["already_imported", "file_name", "uid_masked", "mtime_ms"] {
            assert!(file.get(key).is_some(), "missing {key}: {file}");
        }
        let info = serde_json::to_value(ChannelInfo {
            id: "x".into(),
            display_name: "X".into(),
            enabled: true,
            auth_hint: "h".into(),
            account_count: 0,
        })
        .unwrap();
        assert!(info.get("display_name").is_some());
        assert!(info.get("auth_hint").is_some());
    }
}
