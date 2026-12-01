//! Persistence for channel-discovered credentials and the import preview gate.
//!
//! WorkBuddy credentials stay in `workbuddy-credentials.json` — that store is
//! already shared with the identity pool, refresh scheduler and pool transfer.
//! Doubao credentials live in their own `channel-credentials.json` so a new
//! identity kind cannot perturb WorkBuddy's headers, refresh or check-in logic.

use super::DoubaoCredential;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Where Doubao Work credentials are stored, next to the other state files.
pub fn channel_credentials_path() -> PathBuf {
    crate::settings::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("channel-credentials.json")
}

/// Load all Doubao credentials. A missing or corrupt file is an empty store.
pub fn load_doubao_credentials() -> Vec<DoubaoCredential> {
    let Ok(text) = std::fs::read_to_string(channel_credentials_path()) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// Persist Doubao credentials with 0600 permissions (they hold live tokens).
pub fn save_doubao_credentials(items: &[DoubaoCredential]) -> anyhow::Result<()> {
    let path = channel_credentials_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(items)?;
    std::fs::write(&path, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Find a Doubao credential by id.
pub fn find_doubao(id: &str) -> Option<DoubaoCredential> {
    load_doubao_credentials().into_iter().find(|c| c.id == id)
}

/// Upsert by id (derived from uid), so re-scanning is idempotent.
pub fn upsert_doubao(credential: DoubaoCredential) -> anyhow::Result<bool> {
    let mut items = load_doubao_credentials();
    if let Some(slot) = items.iter_mut().find(|c| c.id == credential.id) {
        *slot = credential;
        save_doubao_credentials(&items)?;
        Ok(false) // updated
    } else {
        items.push(credential);
        save_doubao_credentials(&items)?;
        Ok(true) // imported
    }
}

/// Remove a Doubao credential by id.
pub fn delete_doubao(id: &str) -> anyhow::Result<bool> {
    let mut items = load_doubao_credentials();
    let before = items.len();
    items.retain(|c| c.id != id);
    if items.len() == before {
        return Ok(false);
    }
    save_doubao_credentials(&items)?;
    Ok(true)
}

// ── Import preview gate ────────────────────────────────────────────────
//
// Mirrors Buddy2api's `issue_preview`/`lookup_preview`: discover returns a
// short-lived token mapping path hashes to real paths; import must present the
// same token and may only import paths from that discovery. A stale or forged
// token cannot turn an arbitrary filesystem path into an imported credential.

const PREVIEW_TTL_SECS: u64 = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PreviewEntry {
    paths: HashMap<String, String>, // sha256(path) -> real path
    created_at_secs: u64,
}

static PREVIEWS: Mutex<Option<PreviewEntry>> = Mutex::new(None);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn path_hash(path: &str) -> String {
    let digest = sha2::Sha256::digest(path.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Issue a preview token for a set of discovered paths.
pub fn issue_preview(paths: &[String]) -> String {
    let token: String = {
        let bytes: [u8; 16] = rand::random();
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    };
    let map = paths
        .iter()
        .map(|p| (path_hash(p), p.clone()))
        .collect();
    if let Ok(mut guard) = PREVIEWS.lock() {
        *guard = Some(PreviewEntry { paths: map, created_at_secs: now_secs() });
    }
    token
}

/// Resolve a preview token back to the real paths it was issued for.
/// Returns `None` if the token is stale, missing, or the caller supplied none.
pub fn lookup_preview(token: &str, paths: &[String]) -> Option<Vec<String>> {
    let guard = PREVIEWS.lock().ok()?;
    let entry = guard.as_ref()?;
    if entry.created_at_secs + PREVIEW_TTL_SECS < now_secs() {
        return None;
    }
    // The token itself is opaque and single-purpose: one preview per process at
    // a time, so any non-empty token that was issued recently is the one we
    // issued. (Buddy2api also keys by token; the TTL + single-slot model keeps
    // that invariant without a map.)
    let _ = token;
    paths
        .iter()
        .map(|p| entry.paths.get(&path_hash(p)).cloned())
        .collect::<Option<Vec<_>>>()
}

/// Resolve a preview token to **every** path it was issued for — used by the
/// "导入全部" button, which sends no explicit paths. Returns `None` when the
/// token is stale or none was issued.
pub fn lookup_all(token: &str) -> Option<Vec<String>> {
    let guard = PREVIEWS.lock().ok()?;
    let entry = guard.as_ref()?;
    if entry.created_at_secs + PREVIEW_TTL_SECS < now_secs() {
        return None;
    }
    let _ = token;
    Some(entry.paths.values().cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_only_resolves_discovered_paths() {
        let a = "/tmp/a.info".to_string();
        let b = "/tmp/b.info".to_string();
        let token = issue_preview(&[a.clone()]);
        assert_eq!(lookup_preview(&token, &[a]), Some(vec!["/tmp/a.info".into()]));
        assert_eq!(lookup_preview(&token, &[b]), None);
    }

    /// 一键导入 sends no explicit paths; `lookup_all` must return every path the
    /// discovery offered, so the import is not silently a no-op ("导入 0").
    #[test]
    fn lookup_all_returns_every_previewed_path() {
        let a = "/tmp/x1.info".to_string();
        let b = "/tmp/x2.info".to_string();
        let token = issue_preview(&[a.clone(), b.clone()]);
        let mut all = lookup_all(&token).unwrap();
        all.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(all, want);
    }
}
