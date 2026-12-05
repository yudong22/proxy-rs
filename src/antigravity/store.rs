//! Antigravity credential persistence (`~/.proxy-rs/antigravity-credentials.json`).
//!
//! A flat JSON array of [`AntigravityCredential`], written mode 0600 because it
//! holds live OAuth tokens. Mirrors [`crate::workbuddy_auth::api_keys`]'s store:
//! no ordering or default-account preference — the MVP pool is selection-only.

use super::AntigravityCredential;
use anyhow::Result;
use std::path::PathBuf;

/// The credential file path, following [`crate::settings::data_dir`] so a dev
/// instance never touches the installed app's credentials.
pub fn credentials_path() -> PathBuf {
    crate::settings::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("antigravity-credentials.json")
}

/// Load all accounts. A missing/corrupt file reads as an empty list.
pub fn load_credentials() -> Vec<AntigravityCredential> {
    let Ok(text) = std::fs::read_to_string(credentials_path()) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// Persist all accounts (mode 0600).
pub fn save_credentials(items: &[AntigravityCredential]) -> Result<()> {
    let path = credentials_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(items)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Insert or replace one account, matched by its stable id.
pub fn upsert_credential(item: AntigravityCredential) -> Result<AntigravityCredential> {
    let mut items = load_credentials();
    if let Some(slot) = items.iter_mut().find(|c| c.id == item.id) {
        *slot = item.clone();
    } else {
        items.push(item.clone());
    }
    save_credentials(&items)?;
    Ok(item)
}

/// Delete one account by id; returns whether a row was removed.
pub fn delete_credential(id: &str) -> Result<bool> {
    let mut items = load_credentials();
    let before = items.len();
    items.retain(|c| c.id != id);
    if items.len() == before {
        return Ok(false);
    }
    save_credentials(&items)?;
    Ok(true)
}

/// The pool's ordered credential list (currently store order).
pub fn ordered() -> Vec<AntigravityCredential> {
    load_credentials()
}
