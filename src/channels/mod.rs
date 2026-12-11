//! Multi-channel account discovery and import.
//!
//! One built-in channel: `workbuddy`, sourced from `*.info` desktop login files
//! and stored in `workbuddy-credentials.json`.
//!
//! Discovery is read-only and never silently adopts a login. It returns masked
//! rows plus a short-lived preview token; import requires that token, which
//! maps back to real paths only in memory (the Buddy2api `preview_token`
//! pattern). Nothing here starts or talks to the vendor desktop client.

pub mod antigravity;
pub mod store;
pub mod types;
pub mod workbuddy;

pub use store::*;
pub use types::*;

/// The channels shown in the UI picker, in display order.
pub fn channel_info() -> Vec<ChannelInfo> {
    let workbuddy_count = crate::workbuddy_auth::load_credentials()
        .iter()
        .filter(|c| c.enabled)
        .count();
    vec![ChannelInfo {
        id: ChannelId::Workbuddy.as_str().into(),
        display_name: "WorkBuddy / CodeBuddy".into(),
        enabled: true,
        auth_hint: workbuddy::auth_hint(),
        account_count: workbuddy_count,
    }]
}
