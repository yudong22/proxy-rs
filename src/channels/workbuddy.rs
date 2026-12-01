//! WorkBuddy / CodeBuddy desktop login-file discovery.
//!
//! Mirrors Buddy2api's `discover_auth_files`: walk the known auth directories,
//! list `*.info` JSON files, and describe them without exposing token values.
//! Import reuses `parse_login_state` + `upsert_credential` so the existing
//! WorkBuddy pool, refresh scheduler and pool transfer stay authoritative.

use super::{DetectedCredential, DiscoveryResult, ScannedDir};
use crate::channels::types::mask_uid;
use crate::workbuddy_auth;
use std::path::PathBuf;

/// Human-readable default location for the UI hint.
pub fn auth_hint() -> String {
    "WorkBuddy: ~/.proxy-rs/workbuddy-credentials.json (导入自桌面客户端 *.info)".into()
}

/// Candidate auth directories, mirroring Buddy2api's `candidate_auth_dirs`.
pub fn candidate_auth_dirs(override_dir: Option<&str>) -> Vec<PathBuf> {
    if let Some(dir) = override_dir.filter(|s| !s.trim().is_empty()) {
        return vec![PathBuf::from(dir.trim())];
    }
    let mut out = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let base = PathBuf::from(home).join("Library/Application Support");
            for app in ["CodeBuddyExtension", "WorkBuddy", "CodeBuddy"] {
                out.push(base.join(app).join("Data/Public/auth"));
                out.push(base.join(app).join("auth"));
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("AppData/Local")));
        if let Some(local) = local {
            out.push(local.join("CodeBuddyExtension/Data/Public/auth"));
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let base = PathBuf::from(home).join(".local/share");
            for app in ["CodeBuddyExtension", "WorkBuddy", "CodeBuddy"] {
                out.push(base.join(app).join("Data/Public/auth"));
                out.push(base.join(app).join("auth"));
            }
        }
    }
    out
}

/// Read-only discovery of WorkBuddy login files.
pub fn discover(override_dir: Option<&str>) -> DiscoveryResult {
    let dirs = candidate_auth_dirs(override_dir);
    let mut scanned_dirs = Vec::new();
    let mut files = Vec::new();
    let existing = workbuddy_auth::load_credentials();

    for dir in &dirs {
        let exists = dir.is_dir();
        let mut count = 0usize;
        if exists {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("info") {
                        continue;
                    }
                    count += 1;
                    let path_str = path.to_string_lossy().to_string();
                    let meta = entry.metadata().ok();
                    let (valid, uid_masked, nickname, domain, error, already_imported) =
                        match std::fs::read_to_string(&path)
                            .map_err(|e| e.to_string())
                            .and_then(|text| workbuddy_auth::parse_login_state(&text).map_err(|e| e.to_string()))
                        {
                            Ok(cred) => {
                                let already = existing.iter().any(|c| {
                                    c.id == cred.id
                                        || (!c.account.uid.is_empty() && c.account.uid == cred.account.uid)
                                });
                                (true, mask_uid(&cred.account.uid), cred.account.nickname.clone(),
                                 cred.domain.clone(), String::new(), already)
                            }
                            Err(e) => (false, String::new(), String::new(), String::new(), e, false),
                        };
                    files.push(DetectedCredential {
                        path: path_str,
                        channel: "workbuddy".into(),
                        file_name: entry.file_name().to_string_lossy().to_string(),
                        uid_masked,
                        nickname,
                        domain,
                        valid,
                        already_imported,
                        error,
                        mtime_ms: meta
                            .as_ref()
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0),
                        size: meta.map(|m| m.len()).unwrap_or(0),
                    });
                }
            }
        }
        scanned_dirs.push(ScannedDir {
            path: dir.to_string_lossy().to_string(),
            exists,
            file_count: count,
        });
    }

    let valid_count = files.iter().filter(|f| f.valid).count();
    let importable_count = files.iter().filter(|f| f.valid && !f.already_imported).count();
    // The preview covers only the importable rows (valid and not yet imported),
    // so 一键导入 imports exactly what the table shows as 可导入 — not invalid or
    // already-present entries.
    let importable: Vec<String> = files
        .iter()
        .filter(|f| f.valid && !f.already_imported)
        .map(|f| f.path.clone())
        .collect();
    let preview_token = super::issue_preview(&importable);

    DiscoveryResult {
        channel: "workbuddy".into(),
        dirs: scanned_dirs,
        files,
        preview_token,
        valid_count,
        importable_count,
    }
}

/// Import selected discovered WorkBuddy files into the existing credential store.
pub fn import(paths: &[String]) -> serde_json::Value {
    let mut imported = 0usize;
    let mut updated = 0usize;
    let mut errors = Vec::new();
    let mut items = workbuddy_auth::load_credentials();

    for path in paths {
        let result = std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|text| workbuddy_auth::parse_login_state(&text).map_err(|e| e.to_string()));
        match result {
            Ok(cred) => {
                // Reuse the same dedupe rule as the store's own upsert.
                if let Some(slot) = items.iter_mut().find(|c| {
                    c.id == cred.id
                        || (!c.account.uid.is_empty() && c.account.uid == cred.account.uid)
                }) {
                    slot.access_token = cred.access_token;
                    slot.refresh_token = cred.refresh_token;
                    slot.expires_at_ms = cred.expires_at_ms;
                    slot.domain = cred.domain;
                    slot.last_error.clear();
                    slot.cooldown_until_ms = None;
                    updated += 1;
                } else {
                    items.push(cred);
                    imported += 1;
                }
            }
            Err(e) => errors.push(serde_json::json!({ "path": path, "error": e })),
        }
    }

    if imported + updated > 0 {
        if let Err(e) = workbuddy_auth::save_credentials(&items) {
            errors.push(serde_json::json!({ "path": "", "error": e.to_string() }));
        }
    }
    serde_json::json!({
        "imported": imported,
        "updated": updated,
        "skipped": 0,
        "errors": errors,
    })
}
