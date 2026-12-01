//! Doubao Work (豆包工作) login-state discovery.
//!
//! Reads the Electron client's Chromium user-data directory **without starting
//! the client**. Three sources:
//!
//! 1. `Default/Local Storage/leveldb/*.ldb|*.log` — `msToken` and `rtokens`
//!    under the `https://www.doubao.com` origin. Values are Snappy-compressed
//!    inside LevelDB data blocks.
//! 2. `Default/Cookies` (SQLite) — `sid_tt`/`sessionid`/`msToken`/… cookies in
//!    `encrypted_value` with the Chromium macOS `v10` envelope (AES-128-CBC,
//!    key = PBKDF2-HMAC-SHA1 of the Safe Storage password). The password comes
//!    from the macOS Keychain via `security(1)`; nothing is written and the
//!    desktop client need not be running.
//! 3. `Default/Preferences` — `/saman/last_user` account metadata (display
//!    name / sec_user_id), no raw tokens.
//!
//! When a key cannot be obtained (e.g. Keychain locked, non-macOS), the cookie
//! row is reported with an honest error instead of being silently skipped.
//!
//! ## Live-request findings (verified 2026-12, on this machine)
//!
//! The scanned cookies authenticate against `www.doubao.com` **after** the
//! 32-byte host digest is stripped (see [`strip_host_digest`]). Chat is
//! `POST https://www.doubao.com/chat/completion?<query>` (a proprietary SSE
//! backend). Authentication is **identity, not a signature**: the `sessionid`
//! cookies plus `device_id` (= `user_unique_id`) and `web_id` as query params
//! — there is no msToken / a_bogus / PoW to compute (confirmed against the
//! `doubaowork2api` reference). The request body is the desktop client's
//! `content_block` + `option` structure. [`super::doubao_chat`] implements the
//! minimal bridge and was verified to receive a real, coherent model reply.

use super::{DetectedCredential, DiscoveryResult, ScannedDir};
use crate::channels::types::mask_uid;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Environment override for the Chromium user-data directory.
const USER_DATA_ENV: &str = "PROXY_DOUBAO_USER_DATA_DIR";

/// Cookies worth carrying upstream (ByteDance passport + Doubao session).
const AUTH_COOKIES: &[&str] = &[
    "msToken", "sid_tt", "sessionid", "sessionid_ss", "sid_ucp_v1", "ssid_ucp_v1",
    "uid_tt", "uid_tt_ss", "sid_guard", "odin_tt", "user_token", "passport_csrf_token",
    "passport_csrf_token_default", "ttwid", "s_v_web_id", "ttcid",
];

/// User agent of the installed client (used when building upstream headers).
pub const DOUBAO_WORK_USER_AGENT: &str = "DoubaoWork/2.39.7";

pub fn auth_hint() -> String {
    "豆包工作: 本机 DoubaoWork 用户目录的 Local Storage + Cookies（客户端无需运行）".into()
}

/// Candidate Chromium profile directories (`Default`, `Profile 1`, …).
///
/// The Doubao Work client creates a new profile when the user signs into a
/// *different* account ("添加账号"), so the currently active account may not be
/// in `Default` at all — enumerating every profile is what makes detection
/// follow an account switch.
pub fn candidate_profile_dirs() -> Vec<PathBuf> {
    if let Some(dir) = std::env::var_os(USER_DATA_ENV) {
        let p = PathBuf::from(dir);
        return if p.join("Default").is_dir() { vec![p.join("Default")] } else { vec![p] };
    }
    let mut roots = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(home).join("Library/Application Support/DoubaoWork"));
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            roots.push(PathBuf::from(local).join("DoubaoWork/User Data"));
            roots.push(PathBuf::from(local).join("DoubaoWork"));
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(home) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(home).join(".config/DoubaoWork"));
        }
    }

    let mut out = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            // `Default` always, plus any `Profile N` Chromium profile dir.
            let is_profile = name == "Default" || name.starts_with("Profile ");
            if is_profile
                && path.join("Local Storage/leveldb").is_dir()
                && path.join("Cookies").is_file()
            {
                out.push(path);
            }
        }
        // Stable order: Default first, then Profile N by name.
        out.sort_by_key(|p| {
            let n = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            (n != "Default", n)
        });
    }
    out
}

/// Read-only discovery.
pub fn discover() -> DiscoveryResult {
    let dirs = candidate_profile_dirs();
    let mut scanned_dirs = Vec::new();
    let mut files = Vec::new();
    let existing = super::load_doubao_credentials();

    for profile in &dirs {
        let exists = profile.is_dir();
        let mut count = 0usize;
        if exists {
            // One logical row per profile: the token + cookies together form
            // one usable login state.
            let storage = read_local_storage(profile);
            let cookies = read_cookies(profile);
            count = storage.len() + usize::from(cookies.is_ok());

            let ms_token = storage.get("msToken").cloned().unwrap_or_default();
            let rtokens = storage.get("rtokens").cloned().unwrap_or_default();
            let (rt_uid, web_id) = parse_rtokens(&rtokens);
            let (nickname, sec_user_id, pref_uid) = read_preferences(profile);
            // The account id comes from `Preferences.saman.last_user.user_id` —
            // that is the *currently signed-in* account, and it is the only
            // place that reflects an account switch. `rtokens`' `user_unique_id`
            // is a device/session id (identical across profiles and accounts)
            // and is stale after a switch, so it is never used as the identity.
            let uid = if !pref_uid.is_empty() { pref_uid } else { rt_uid };

            let cookie_error = cookies.as_ref().err().cloned().unwrap_or_default();
            let cookie_list = cookies.clone().unwrap_or_default();
            // `msToken` is only a secondary client hint — the chat endpoint does
            // not authenticate with it (verified: a request with an empty
            // msToken still gets a real reply). Take it from Local Storage when
            // present, else from the cookie jar, but never require it.
            let ms_token = if ms_token.is_empty() {
                cookie_list
                    .iter()
                    .find(|c| c.name == "msToken")
                    .map(|c| c.value.clone())
                    .unwrap_or_default()
            } else {
                ms_token
            };
            // The real signal of a usable login is the passport session cookie
            // (`sessionid` / `sessionid_ss`) plus the account uid. Profiles that
            // were added later may have no `msToken` yet but are fully logged in,
            // so requiring msToken would wrongly hide them.
            let has_session = cookie_list.iter().any(|c| {
                matches!(c.name.as_str(), "sessionid" | "sessionid_ss") && !c.value.is_empty()
            });
            let valid = has_session && !uid.is_empty();
            let id = super::DoubaoCredential::id_for(if uid.is_empty() {
                &ms_token[..ms_token.len().min(24)]
            } else {
                &uid
            });
            let already = existing.iter().any(|c| c.id == id);

            let mut error = String::new();
            if cookie_error.contains("Keychain") || cookie_error.contains("denied") {
                error = "凭据已加密：请在弹出的系统对话框中允许访问钥匙串，然后重新检测".into();
            } else if !cookie_error.is_empty() {
                error = cookie_error;
            } else if !has_session {
                error = "未找到有效的登录会话（sessionid），该账号可能未登录".into();
            } else if uid.is_empty() {
                error = "未识别到账号信息（Preferences 缺少 last_user）".into();
            }

            files.push(DetectedCredential {
                path: profile.to_string_lossy().to_string(),
                channel: "doubao".into(),
                file_name: "DoubaoWork login state".into(),
                uid_masked: if uid.is_empty() { "***".into() } else { mask_uid(&uid) },
                nickname,
                domain: "www.doubao.com".into(),
                valid,
                already_imported: already,
                error,
                mtime_ms: profile
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0),
                size: 0,
            });

            // Keep the discovered token/cookies in a process-local map keyed by
            // profile path, so import can build the credential from the real
            // values without ever sending them through the UI.
            let mut guard = match DISCOVERED.lock() {
                Ok(g) => g,
                Err(_) => break,
            };
            guard.insert(profile.to_string_lossy().to_string(), Discovered {
                ms_token,
                cookies: cookie_list,
                uid,
                web_id,
                nickname: files.last().map(|f| f.nickname.clone()).unwrap_or_default(),
                sec_user_id,
            });
        }
        scanned_dirs.push(ScannedDir {
            path: profile.to_string_lossy().to_string(),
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
        channel: "doubao".into(),
        dirs: scanned_dirs,
        files,
        preview_token,
        valid_count,
        importable_count,
    }
}

#[derive(Debug, Clone)]
struct Discovered {
    ms_token: String,
    cookies: Vec<super::DoubaoCookie>,
    uid: String,
    /// Doubao's `web_id` from `rtokens`. Sent as the upstream `web_id` query
    /// param — required for the chat endpoint to accept the user.
    web_id: String,
    nickname: String,
    sec_user_id: String,
}

static DISCOVERED: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Discovered>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Import a discovered Doubao login state into the channel store.
pub fn import(paths: &[String]) -> serde_json::Value {
    let mut imported = 0usize;
    let mut updated = 0usize;
    let mut errors = Vec::new();
    let guard = match DISCOVERED.lock() { Ok(g) => g, Err(_) => {
        return serde_json::json!({"imported":0,"updated":0,"skipped":0,
            "errors":[{"path":"","error":"discovery state unavailable"}]});
    }};
    for path in paths {
        let Some(found) = guard.get(path) else {
            errors.push(serde_json::json!({"path":path,"error":"未找到对应的检测结果，请重新检测"}));
            continue;
        };
        if found.cookies.is_empty() {
            errors.push(serde_json::json!({"path":path,"error":"未找到登录 cookie，无法导入"}));
            continue;
        }
        let id = super::DoubaoCredential::id_for(if found.uid.is_empty() {
            &found.ms_token[..found.ms_token.len().min(24)]
        } else {
            &found.uid
        });
        let cred = super::DoubaoCredential {
            id,
            label: if found.nickname.is_empty() { found.uid.clone() } else { found.nickname.clone() },
            ms_token: found.ms_token.clone(),
            cookies: found.cookies.clone(),
            uid: found.uid.clone(),
            web_id: found.web_id.clone(),
            nickname: found.nickname.clone(),
            sec_user_id: found.sec_user_id.clone(),
            enabled: true,
            cooldown_until_ms: None,
            last_error: String::new(),
            created_at_ms: crate::util::unix_millis(),
            quota_remaining: None,
            quota_total: None,
            last_checkin_date: String::new(),
        };
        match super::upsert_doubao(cred) {
            Ok(true) => imported += 1,
            Ok(false) => updated += 1,
            Err(e) => errors.push(serde_json::json!({"path":path,"error":e.to_string()})),
        }
    }
    serde_json::json!({"imported":imported,"updated":updated,"skipped":0,"errors":errors})
}

// ── Local Storage (LevelDB) ────────────────────────────────────────────

/// Extract auth keys from the `https://www.doubao.com` origins in Local Storage.
///
/// LevelDB is append-only: switching accounts leaves the *old* accounts'
/// `rtokens`/`msToken` records in place, and `.ldb` files are not rewritten in
/// place, so the same key exists many times with different values. Taking the
/// first match (in file-name order, oldest file first) pins the previous
/// account — which is exactly the "switched account but detection still shows
/// the old one" bug. Each record carries a write time (the `timestamp` field
/// inside `rtokens`, or the LevelDB sequence number for `msToken`), so we keep
/// the **newest** value per key instead.
fn read_local_storage(profile: &Path) -> HashMap<String, String> {
    let dir = profile.join("Local Storage/leveldb");
    let Ok(entries) = std::fs::read_dir(dir) else { return HashMap::new() };
    // (key) -> (sort_key, value); larger sort_key wins.
    let mut best: HashMap<&'static str, (u128, String)> = HashMap::new();
    // Newer files sort last; `.log` (the live WAL) sorts after every `.ldb`.
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("ldb" | "log")))
        .collect();
    paths.sort();

    for (file_rank, path) in paths.iter().enumerate() {
        let Ok(bytes) = std::fs::read(path) else { continue };
        let file_bias = (file_rank as u128) << 40;
        for (pos, (key, value)) in leveldb_records(&bytes)
            .into_iter()
            .chain(anchored_scan(&bytes))
            .enumerate()
        {
            if !(key.contains("www.doubao.com") || key.contains("doubao.com")) {
                continue;
            }
            let name = if key.ends_with("msToken") {
                "msToken"
            } else if key.ends_with("rtokens") {
                "rtokens"
            } else {
                continue;
            };
            if value.is_empty() {
                continue;
            }
            // `rtokens` carries its own write time; `msToken` does not, so use
            // file recency plus position within the file (later = newer).
            let rank = if name == "rtokens" {
                json_u128(&value, "timestamp").map(|ts| ts << 16).unwrap_or(file_bias | pos as u128)
            } else {
                file_bias | pos as u128
            };
            match best.get(name) {
                Some((cur, _)) if *cur >= rank => {}
                _ => {
                    best.insert(name, (rank, value));
                }
            }
        }
    }
    best.into_iter().map(|(k, (_, v))| (k.to_string(), v)).collect()
}

/// Pull a numeric field out of a possibly-prefix-compressed JSON fragment.
fn json_u128(text: &str, field: &str) -> Option<u128> {
    let start = text.find(&format!("\"{field}\""))? + field.len() + 2;
    let rest = &text[start..];
    let digits: String = rest
        .trim_start_matches(|c: char| c == ':' || c.is_whitespace())
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Key-anchored, format-tolerant scan: find `msToken` / `rtokens` in the raw
/// bytes and read the token value that follows.
///
/// Local Storage keys are prefix-compressed, so the `doubao.com` origin is only
/// stored once and later keys share it by reference — a positional window check
/// is unreliable. This whole directory is the Doubao profile's Local Storage, so
/// key presence plus a value of the right shape is the real signal.
fn anchored_scan(bytes: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for name in ["msToken", "rtokens"] {
        let needle = name.as_bytes();
        let mut from = 0usize;
        while let Some(rel) = find_sub(&bytes[from..], needle) {
            let at = from + rel;
            if let Some(value) = token_after(&bytes[at + needle.len()..], name) {
                out.push((format!("_https://www.doubao.com\x00\x01{name}"), value));
                break;
            }
            from = at + needle.len();
            if from >= bytes.len() { break; }
        }
    }
    out
}

/// From the bytes right after a key name, extract the stored value.
///
/// `msToken` value is a base64url string (~160 chars); `rtokens` is JSON. The
/// bytes between the key and the value are a length varint plus a record-type
/// byte, so we skip non-printable bytes then read the run.
fn token_after(bytes: &[u8], name: &str) -> Option<String> {
    if name == "rtokens" {
        // The stored value is a JSON object, but LevelDB prefix compression and
        // record framing split the field names from their values (e.g.
        // `"user_unique_\x05'\xf0I1967…"`). Match the *field name loosely* and
        // then read the next long digit run, which is the id. `rtokens` is only
        // used for uid/nickname, so a tolerant parse is better than a strict
        // JSON one that never matches here.
        let window: String = bytes.iter().take(300).map(|&b| b as char).collect();
        // `user_unique_id` is itself fragmented (`user_unique_\x05'\xf0I1967…`),
        // so anchor on its stable prefix and read the first digit run after it.
        let uid = digits_after(&window, "user_unique_")?;
        // `web_id` appears before it; anchoring from the start still finds it.
        let web_id = digits_after(&window, "web_id").unwrap_or_default();
        return Some(serde_json::json!({
            "user_unique_id": uid,
            "web_id": web_id,
        }).to_string());
    }
    // msToken: the value is the longest base64url run in the window right after
    // the key. Short fragments before it (`K`/`\r` record-type bytes) are
    // skipped naturally because we take the longest run, not the first.
    let mut best = (0usize, 0usize); // (start, end)
    let mut i = 0;
    while i < bytes.len() && i < 64 {
        if is_b64url(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_b64url(bytes[i]) {
                i += 1;
            }
            if i - start > best.1 - best.0 {
                best = (start, i);
            }
        } else {
            i += 1;
        }
    }
    if best.1 - best.0 >= 40 {
        std::str::from_utf8(&bytes[best.0..best.1]).ok().map(str::to_string)
    } else {
        None
    }
}

fn is_b64url(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// After the loose text `field`, return the first run of ≥6 digits (a
/// ByteDance id). First-run, not longest: both `user_unique_id` and `web_id` are
/// adjacent numeric fields, and we anchor on a specific field name so the run
/// that follows it is the one we want.
fn digits_after(text: &str, field: &str) -> Option<String> {
    let start = text.find(field)? + field.len();
    let mut cur = String::new();
    for c in text[start..].chars() {
        if c.is_ascii_digit() {
            cur.push(c);
        } else if !cur.is_empty() {
            break;
        }
    }
    (cur.len() >= 6).then_some(cur)
}

fn find_sub(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Minimal read-only LevelDB record scanner for Chromium Local Storage.
///
/// `.ldb` (table) files are made of data blocks, each optionally
/// Snappy-compressed and followed by a 5-byte trailer (1 type byte + 4-byte
/// CRC32C). The footer (last 48 bytes) points at the index block, whose entries
/// are `(key, block_handle)` pairs giving each data block's offset+size. We walk
/// that index, decompress every data block, and scan its `key/value` records.
/// `.log` (write-ahead log) files are scanned raw. Anything unrecognisable is
/// skipped rather than guessed at.
fn leveldb_records(bytes: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    // `.ldb` table format: last 8 bytes are a fixed magic.
    const TABLE_MAGIC: [u8; 8] = [0x57, 0xfb, 0x80, 0x8b, 0x24, 0x75, 0x47, 0xdb];
    let is_table = bytes.len() >= 48 && bytes[bytes.len() - 8..] == TABLE_MAGIC;
    if is_table {
        let footer = &bytes[bytes.len() - 48..];
        // footer = metaindex_handle | index_handle | magic
        if let Some((_, meta_end)) = read_block_handle(footer, 0) {
            if let Some(((idx_off, idx_len), _)) = read_block_handle(footer, meta_end) {
                if let Some(index_block) = decompress_block(bytes, idx_off, idx_len) {
                    for (_, handle_bytes) in records_in_block(&index_block) {
                        if let Some(((off, len), _)) = read_block_handle(&handle_bytes, 0) {
                            if let Some(data_block) = decompress_block(bytes, off, len) {
                                scan_key_values(&data_block, &mut out);
                            }
                        }
                    }
                }
            }
        }
    }
    // Write-ahead log or plain data: scan raw bytes (catches .log files and any
    // table the block walk could not parse).
    scan_key_values(bytes, &mut out);
    out
}

/// Read a block handle (varint offset, varint size) at `pos`. Returns
/// `((offset, size), next_pos)`.
fn read_block_handle(bytes: &[u8], pos: usize) -> Option<((usize, usize), usize)> {
    let (off, p) = read_varint(bytes, pos)?;
    let (size, p) = read_varint(bytes, p)?;
    Some(((off, size), p))
}

/// Extract offset,size from a block trailer: return the decompressed block
/// contents, or `None` if the block is out of range or cannot be decoded.
fn decompress_block(bytes: &[u8], off: usize, size: usize) -> Option<Vec<u8>> {
    if size == 0 || off + size > bytes.len() {
        return None;
    }
    let block = &bytes[off..off + size];
    // Trailer: last 5 bytes = 1 compression type + 4 CRC.
    if block.len() < 5 {
        // Small block with no trailer; treat as uncompressed body.
        return Some(block.to_vec());
    }
    let body = &block[..block.len() - 5];
    let ctype = block[block.len() - 5];
    match ctype {
        0 => Some(body.to_vec()),
        1 => snap::raw::Decoder::new().decompress_vec(body).ok(),
        _ => None,
    }
}

/// Decode the `key/value` entries of a (decompressed) block. LevelDB prefix
/// compression: `shared, non_shared, value_len` varints then the key suffix.
fn records_in_block(block: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut last_key: Vec<u8> = Vec::new();
    while pos < block.len() {
        let Some((shared, p)) = read_varint(block, pos) else { break };
        let Some((non_shared, p)) = read_varint(block, p) else { break };
        let Some((value_len, p)) = read_varint(block, p) else { break };
        if p + non_shared + value_len > block.len() || shared > last_key.len() {
            break;
        }
        let mut key = last_key[..shared].to_vec();
        key.extend_from_slice(&block[p..p + non_shared]);
        let vstart = p + non_shared;
        let value = block[vstart..vstart + value_len].to_vec();
        pos = vstart + value_len;
        last_key = key.clone();
        out.push((key, value));
    }
    out
}

/// Walk a byte buffer for `key_len key value_len value` records.
fn scan_key_values(blob: &[u8], out: &mut Vec<(String, String)>) {
    let mut pos = 0usize;
    while pos + 2 <= blob.len() {
        // LevelDB uses varint32 for lengths. Handle the common 1-byte case and
        // a 2-byte continuation; larger lengths are not cred keys.
        let (key_len, after_key_len) = match read_varint(blob, pos) {
            Some(v) => v,
            None => { pos += 1; continue; }
        };
        if key_len == 0 || key_len > 4096 || after_key_len + key_len > blob.len() {
            pos += 1;
            continue;
        }
        let key_bytes = &blob[after_key_len..after_key_len + key_len];
        let (value_len, after_value_len) = match read_varint(blob, after_key_len + key_len) {
            Some(v) => v,
            None => { pos += 1; continue; }
        };
        if value_len > 1_000_000 || after_value_len + value_len > blob.len() {
            pos += 1;
            continue;
        }
        let value_bytes = &blob[after_value_len..after_value_len + value_len];
        if let Ok(key) = std::str::from_utf8(key_bytes) {
            if key.starts_with('_') && (key.contains("doubao.com")) {
                if let Ok(value) = std::str::from_utf8(value_bytes) {
                    out.push((key.to_string(), value.to_string()));
                }
            }
        }
        pos = after_value_len + value_len;
    }
}

fn read_varint(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    let mut result = 0usize;
    let mut shift = 0;
    let mut i = pos;
    while i < bytes.len() && shift < 28 {
        let b = bytes[i];
        result |= ((b & 0x7f) as usize) << shift;
        i += 1;
        if b & 0x80 == 0 { return Some((result, i)); }
        shift += 7;
    }
    None
}

/// Parse `rtokens` JSON into `(uid, web_id)`.
fn parse_rtokens(raw: &str) -> (String, String) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else { return Default::default() };
    let uid = v.get("user_unique_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let web_id = v.get("web_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
    (uid, web_id)
}

// ── Cookies (SQLite) ───────────────────────────────────────────────────

/// Read and decrypt auth cookies. Returns the list, or an error string that
/// the UI can display (e.g. "Keychain denied").
// ── Cookies (SQLite) ────────────────────────────────────────────────

/// Read and decrypt auth cookies. Returns the list, or an error string that
/// the UI can display (e.g. "Keychain denied").
fn read_cookies(profile: &Path) -> Result<Vec<super::DoubaoCookie>, String> {
    let db_path = profile.join("Cookies");
    if !db_path.exists() { return Err("未找到 Cookies 数据库".into()); }
    // Open read-only against an immutable URI so we never take a write lock on
    // the client's live database. `immutable=1` tells SQLite the file cannot
    // change underneath us, which avoids fighting the running client's WAL.
    let uri = format!("file:{}?immutable=1", db_path.display());
    let conn = rusqlite::Connection::open_with_flags(
        &uri,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_URI
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ).map_err(|e| e.to_string())?;
    let mut stmt = conn.prepare(
        "SELECT host_key, name, encrypted_value, value FROM cookies WHERE name IN (\
         'msToken','sid_tt','sessionid','sessionid_ss','sid_ucp_v1','ssid_ucp_v1',\
         'uid_tt','uid_tt_ss','sid_guard','odin_tt','user_token','passport_csrf_token',\
         'passport_csrf_token_default','ttwid','s_v_web_id','ttcid')"
    ).map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Vec<u8>>(2)?,
            row.get::<_, String>(3).unwrap_or_default(),
        ))
    }).map_err(|e| e.to_string())?;

    let mut key: Option<[u8; 16]> = None;
    let mut out = Vec::new();
    let mut key_error = false;
    for row in rows.flatten() {
        let (domain, name, encrypted, plaintext) = row;
        if !AUTH_COOKIES.contains(&name.as_str()) {
            continue;
        }
        let value = if !plaintext.is_empty() {
            plaintext
        } else if encrypted.starts_with(b"v10") || encrypted.starts_with(b"v11") {
            if key.is_none() {
                match chromium_safe_storage_key() {
                    Ok(k) => key = Some(k),
                    Err(_) => { key_error = true; break; }
                }
            }
            match decrypt_chromium_value(&encrypted, &key.unwrap()) {
                Ok(v) => v,
                Err(_) => { key_error = true; break; }
            }
        } else {
            continue;
        };
        out.push(super::DoubaoCookie { name, value, domain });
    }
    if key_error && out.is_empty() {
        return Err("凭据已加密：需要 macOS 钥匙串授权（DoubaoWork Safe Storage）".into());
    }
    Ok(out)
}

/// Derive the Chromium cookie AES-128 key from the macOS Keychain "Safe Storage"
/// password. Chromium derives it as `PBKDF2-HMAC-SHA1(password, "saltysalt",
/// 1003 iters, 16 bytes)`. The doubao client may register its password under any
/// of several service names, so we try each in turn (all read-only).
#[cfg(target_os = "macos")]
fn chromium_safe_storage_key() -> Result<[u8; 16], String> {
    use std::process::Command;
    const SERVICES: &[&str] = &[
        "DoubaoWork Browser Safe Storage",
        "DoubaoWork Safe Storage",
        "BDdr_doubaowork",
        "Chromium Safe Storage",
    ];
    let mut last_err = String::from("Keychain: no safe storage entry found");
    for svc in SERVICES {
        let output = Command::new("security")
            .args(["find-generic-password", "-w", "-s", svc])
            .output();
        let Ok(output) = output else { continue };
        if !output.status.success() {
            last_err = format!("Keychain denied for {svc}");
            continue;
        }
        let password = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if password.is_empty() {
            continue;
        }
        let mut key = [0u8; 16];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", 1003, &mut key);
        return Ok(key);
    }
    Err(last_err)
}

#[cfg(not(target_os = "macos"))]
fn chromium_safe_storage_key() -> Result<[u8; 16], String> {
    Err("当前平台不支持自动解密 Chromium Cookie（需要 macOS Keychain）".into())
}

/// Chromium macOS cookie envelope: `v10`/`v11` + AES-128-CBC(IV = 16 spaces),
/// PKCS#7 padded. (Windows/Linux `v10` is AES-256-GCM with a DIFFERENT key; this
/// path is macOS only.)
#[cfg(target_os = "macos")]
fn decrypt_chromium_value(blob: &[u8], key: &[u8; 16]) -> Result<String, String> {
    use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
    type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
    if blob.len() < 3 + 16 {
        return Err("invalid cookie blob".into());
    }
    // Skip the 3-byte version tag (`v10`/`v11`).
    let ciphertext = &blob[3..];
    let iv = [b' '; 16];
    let dec = Aes128CbcDec::new(key.into(), &iv.into());
    let plain = dec
        .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
        .map_err(|_| "cookie decrypt failed".to_string())?;
    Ok(String::from_utf8_lossy(strip_host_digest(&plain)).to_string())
}

/// Strip the 32-byte SHA-256(host_key) digest Chromium prepends to the cookie
/// plaintext from DB version 24 onward.
///
/// Verified against the live DoubaoWork DB: the real `sessionid` value
/// (`24041422…`) followed a 32-byte binary digest. The strip is conditional so
/// an older blob whose value is already printable is left intact — the digest is
/// binary, a real value is not.
fn strip_host_digest(plain: &[u8]) -> &[u8] {
    if plain.len() > 32 && !plain[..32].iter().all(|b| b.is_ascii_graphic()) {
        &plain[32..]
    } else {
        plain
    }
}

#[cfg(not(target_os = "macos"))]
fn decrypt_chromium_value(_blob: &[u8], _key: &[u8; 16]) -> Result<String, String> {
    Err("unsupported platform".into())
}

// ── Preferences ────────────────────────────────────────────────────────

fn read_preferences(profile: &Path) -> (String, String, String) {
    let path = profile.join("Preferences");
    let Ok(text) = std::fs::read_to_string(path) else { return Default::default() };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return Default::default() };
    // `last_user` may be stored either as a flat `"/saman/last_user"` key or
    // nested under `saman.last_user` depending on the client version. Check
    // both. Its `user_id` is the authoritative *current* account.
    let user = v.get("/saman/last_user")
        .or_else(|| v.pointer("/saman/last_user"));
    let Some(user) = user else { return Default::default() };
    let nickname = user.get("user_name").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let sec = user.get("sec_user_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let uid = user.get("user_id").map(|x| match x {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => String::new(),
    }).unwrap_or_default();
    (nickname, sec, uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rtokens_shape() {
        let raw = r#"{"web_id":"7714247277279938048","user_unique_id":"1967442514159468","timestamp":1796113211685,"_type_":"default"}"#;
        let (uid, web) = parse_rtokens(raw);
        assert_eq!(uid, "1967442514159468");
        assert_eq!(web, "7714247277279938048");
    }

    /// `last_user.user_id` is the authoritative *current* account (it updates
    /// on an account switch), and both the nested and flat Preferences shapes
    /// must yield it. This is what makes detection follow a switch.
    #[test]
    fn preferences_yield_current_account_uid() {
        let dir = std::env::temp_dir().join(format!("doubao-prefs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let nested = r#"{"saman":{"last_user":{"user_id":"2404007408050617","user_name":"new-guy","sec_user_id":"sec"}}}"#;
        std::fs::write(dir.join("Preferences"), nested).unwrap();
        let (nick, sec, uid) = read_preferences(&dir);
        assert_eq!(uid, "2404007408050617");
        assert_eq!(nick, "new-guy");
        assert_eq!(sec, "sec");

        let flat = r#"{"/saman/last_user":{"user_id":"1052648888105431","user_name":"other"}}"#;
        std::fs::write(dir.join("Preferences"), flat).unwrap();
        let (_, _, uid2) = read_preferences(&dir);
        assert_eq!(uid2, "1052648888105431");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn varint_handles_two_bytes() {        assert_eq!(read_varint(&[0x80, 0x01, 0x00], 0), Some((128, 2)));
        assert_eq!(read_varint(&[0x05, 0x00], 0), Some((5, 1)));
    }

    /// The real client stores `rtokens` with a fragmented field name and a
    /// leading-JSON-less fragment. The anchored scan must still recover the
    /// token, and `rtokens` must recover the uid from `user_unique_`.
    #[test]
    fn anchored_scan_finds_ms_token_past_record_noise() {
        // Mirrors the real bytes: `msToken` then `\x01K\r` record bytes, then a
        // 128-char base64url token.
        let token = "hQdXkFHTkjnGDTenoaVDUOmOaEdZCFw5OtvoBzWgJMlZUVoFA-zIFynAVHrQTMT9".to_string();
        let token = format!("{token}{}", &token); // ~128 chars
        let mut blob = Vec::new();
        blob.extend_from_slice(b"\x81\x01msToken\x01K\r1\xf0\x90");
        blob.extend_from_slice(token.as_bytes());
        let recs = anchored_scan(&blob);
        let ms = recs.iter().find(|(k, _)| k.ends_with("msToken")).unwrap();
        assert_eq!(ms.1, token);
    }

    #[test]
    fn rtokens_extracts_uid_around_fragmented_field() {
        // Real rtokens payload: `web_id` first, then a fragmented `user_unique_`.
        let raw = b"\x15k\x00Zweb_id\":\"7714247264935970304\",\"user_unique_\x05'\xf0I1967442514159468\",\"timestamp\":1796113211728";
        let value = token_after(raw, "rtokens").unwrap();
        let v: serde_json::Value = serde_json::from_str(&value).unwrap();
        assert_eq!(v["user_unique_id"], "1967442514159468");
        assert_eq!(v["web_id"], "7714247264935970304");
    }

    /// The cookie plaintext carries a 32-byte host digest before the real value
    /// (Chromium DB v24+). Reproduction of the real DoubaoWork `sessionid`.
    #[test]
    fn strips_the_32_byte_host_digest() {
        let mut plain = vec![0u8; 32];
        plain[0] = 0x55;
        plain[1] = 0xf7;
        plain.extend_from_slice(b"24041422eff84c188a9d93143fbfa45b");
        assert_eq!(
            strip_host_digest(&plain),
            b"24041422eff84c188a9d93143fbfa45b"
        );
        // A short printable value (no digest) is returned unchanged.
        assert_eq!(strip_host_digest(b"short-value"), b"short-value");
    }
}
