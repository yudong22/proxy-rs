//! Multi-channel account discovery and import.
//!
//! Two built-in channels share one UI contract but keep separate stores:
//!
//! | channel | source | store |
//! |---|---|---|
//! | `workbuddy` | `*.info` desktop login files | `workbuddy-credentials.json` |
//! | `doubao` | Doubao Work Chromium Local Storage + Cookies | `channel-credentials.json` |
//!
//! Discovery is read-only and never silently adopts a login. It returns masked
//! rows plus a short-lived preview token; import requires that token, which
//! maps back to real paths only in memory (the Buddy2api `preview_token`
//! pattern). Nothing here starts or talks to the vendor desktop client.

pub mod doubao;
pub mod antigravity;
pub mod doubao_chat;
pub mod doubao_credential;
pub mod doubao_login;
pub mod batch;
pub mod store;
pub mod types;
pub mod workbuddy;

pub use doubao::*;
pub use doubao_credential::*;
pub use store::*;
pub use types::*;

/// The two channels shown in the UI picker, in display order.
pub fn channel_info() -> Vec<ChannelInfo> {
    let workbuddy_count = crate::workbuddy_auth::load_credentials()
        .iter()
        .filter(|c| c.enabled)
        .count();
    let doubao_count = load_doubao_credentials()
        .iter()
        .filter(|c| c.enabled)
        .count();
    vec![
        ChannelInfo {
            id: ChannelId::Workbuddy.as_str().into(),
            display_name: "WorkBuddy / CodeBuddy".into(),
            enabled: true,
            auth_hint: workbuddy::auth_hint(),
            account_count: workbuddy_count,
        },
        ChannelInfo {
            id: ChannelId::Doubao.as_str().into(),
            display_name: "豆包工作 (Doubao Work)".into(),
            enabled: true,
            auth_hint: doubao::auth_hint(),
            account_count: doubao_count,
        },
    ]
}
