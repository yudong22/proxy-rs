//! Doubao Work scan-QR login: add an account without the desktop client.
//!
//! Pure HTTP against the Doubao passport (`accounts.doubao.com/passport/web/`).
//! A server-held session keeps one cookie-jar client across the whole flow
//! (`get_qrcode` → `check_qrconnect` ��� redirect → `account/info/v2` →
//! `/chat/` scrape), because the login cookies are set incrementally and the
//! browser is never involved. On confirmation it produces the same
//! [`DoubaoCredential`] the local-scan path does: `sessionid` cookies +
//! `device_id` + `web_id`, which the chat bridge (`doubao_chat`) needs.
//!
//! Protocol verified against `~/Sites/doubaowork2api/doubao_work2api/qr_login.py`.

use super::DoubaoCredential;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Passport base. Overridable for tests.
const DEFAULT_PASSPORT: &str = "https://accounts.doubao.com/passport/web/";
const CHAT_HOME: &str = "https://www.doubao.com/chat/";
const ACCOUNT_INFO: &str = "https://www.doubao.com/passport/account/info/v2/";

/// Shared query params for get_qrcode / check_qrconnect.
const QR_PARAMS: &[(&str, &str)] = &[
    ("aid", "582478"),
    ("language", "zh"),
    ("next", "https://www.doubao.com/"),
    ("is_from_ttaccountsdk", "1"),
    ("passport_jssdk_version", "4.4.6"),
    ("passport_jssdk_type", "normal"),
    ("sdk_version", "2.2.11-doubao.0"),
    ("pkg_type", "release_version"),
    ("version_code", "20800"),
    ("device_platform", "desktop"),
];

/// Session lifetime, matching the reference (180 s).
const TTL_SECS: i64 = 180;
/// Minimum spacing between upstream polls of one session.
const POLL_THROTTLE_MS: i64 = 2000;
/// Cap on concurrent QR sessions.
const MAX_SESSIONS: usize = 4;

fn passport_base() -> String {
    crate::env::non_empty("PROXY_DOUBAO_PASSPORT").unwrap_or_else(|| DEFAULT_PASSPORT.to_string())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn urlencoded_query(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Map the upstream status word to our four states.
pub fn qr_status(value: &str) -> &'static str {
    let w = value.trim().to_ascii_lowercase();
    match w.as_str() {
        "new" | "0" | "1" | "waiting" => "waiting",
        "scanning" | "scanned" | "2" | "5" => "scanned",
        "confirmed" | "success" | "3" | "6" => "confirmed",
        "expired" | "4" | "7" => "expired",
        "canceled" | "cancelled" | "8" => "canceled",
        _ => "waiting",
    }
}

/// Passport errors that go away on their own. `2156 服务繁忙` is the common
/// one: it appears when the same account/IP has been hitting the passport flow
/// too often and rate-limits *temporarily*. The QR and session stay valid, so
/// the right move is to back off and retry, not to tear the flow down.
pub fn is_transient_error(code: i64) -> bool {
    matches!(code, 2156)
}

/// Whether an error bubbled up from a busy/rate-limited passport response, so a
/// caller can retry rather than fail. `get_json_with` bails on non-2xx HTTP
/// (carrying the status code), and a JSON body carrying 2156 is detected by the
/// caller before it becomes an error — this also covers the HTTP-shape case.
fn is_busy_error(err: &anyhow::Error) -> bool {
    let s = format!("{err:#}");
    s.contains("error_code=2156") || s.contains("服务繁忙") || s.contains("2156")
}

/// Only follow redirects that stay on `*.doubao.com:443` over https.
pub fn trusted_url(url: &str) -> bool {    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or("");
    parsed.scheme() == "https"
        && (host == "doubao.com" || host.ends_with(".doubao.com"))
        && matches!(parsed.port(), None | Some(443))
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

/// Extract `(web_id, aid, pc_version)` from the `/chat/` page's `_ROUTER_DATA`.
///
/// The page embeds `window._ROUTER_DATA = {…}`; the fields live under
/// `loaderData.chat_layout.chat_layout`. Returns the web_id (also used as the
/// web-profile device_id), or `None` if the shape is not found.
pub fn web_context(html: &str) -> Option<(String, String, String)> {
    let re = regex::Regex::new(r"window\._ROUTER_DATA\s*=\s*(\{.*?\})\s*;?\s*</script>")
        .ok()?;
    let cap = re.captures(html)?;
    let data: Value = serde_json::from_str(cap.get(1)?.as_str()).ok()?;
    let node = data.pointer("/loaderData/chat_layout/chat_layout")?;
    let launch = node.get("launchCore")?;
    let web_id = launch.get("web_id").and_then(json_scalar_string)?;
    if !web_id.chars().all(|c| c.is_ascii_digit()) || web_id.is_empty() {
        return None;
    }
    let aid = node.get("aid").and_then(json_scalar_string).unwrap_or_default();
    let pc_version = node.get("pc_version").and_then(json_scalar_string).unwrap_or_default();
    Some((web_id, aid, pc_version))
}

/// A JSON scalar as a string, whether it arrived as a number or a string.
fn json_scalar_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// One in-flight QR session.
struct QrSession {
    token: String,
    image: String,
    status: &'static str,
    expires_at_ms: i64,
    last_poll: Instant,
    client: reqwest::Client,
    /// The cookie jar backing `client`, kept so we can enumerate the login
    /// cookies once confirmation succeeds (reqwest does not expose it back).
    jar: std::sync::Arc<reqwest::cookie::Jar>,
    /// Set once the login confirmed and the credential was built + stored.
    account_id: Option<String>,
    /// Last transient rejection (e.g. 2156 服务繁忙) — informational only.
    last_error: Option<String>,
}

/// Server-held QR session store (one per admin server, shared via `AdminState`).
#[derive(Default)]
pub struct QrSessions {
    inner: Mutex<HashMap<String, QrSession>>,
}

impl QrSessions {
    /// Start a new QR session and return its public view.
    pub async fn start(&self) -> Result<Value> {
        // Sweep expired sessions; refuse when too many are open.
        {
            let mut map = self.inner.lock().map_err(|_| anyhow!("锁失败"))?;
            let now = now_ms();
            map.retain(|_, s| s.expires_at_ms > now);
            if map.len() >= MAX_SESSIONS {
                bail!("已有多个登录窗口，请先关闭或等待二维码过期");
            }
        }

        let jar = std::sync::Arc::new(reqwest::cookie::Jar::default());
        let client = reqwest::Client::builder()
            .cookie_provider(jar.clone())
            .user_agent(super::doubao::DOUBAO_WORK_USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(25))
            .build()
            .map_err(|e| anyhow!("创建登录客户端失败: {e}"))?;

        let url = format!("{}get_qrcode/?{}", passport_base(), urlencoded_query(QR_PARAMS));
        let resp = get_json(&client, &url).await?;
        let data = resp.get("data").cloned().unwrap_or(Value::Null);
        let code = data.get("error_code").map(scalar_to_i64).unwrap_or(Some(0));
        if code != Some(0) {
            bail!("官方拒绝生成二维码，请稍后重试");
        }
        let token = data
            .get("token")
            .and_then(|v| v.as_str())
            .filter(|t| !t.is_empty() && t.len() <= 8192)
            .ok_or_else(|| anyhow!("官方未返回二维码 token"))?
            .to_string();
        let image = qr_image(&data)
            .ok_or_else(|| anyhow!("官方未返回可显示的二维码"))?;

        let id = random_hex();
        let expires_at_ms = now_ms() + TTL_SECS * 1000;
        {
            let mut map = self.inner.lock().map_err(|_| anyhow!("锁失败"))?;
            map.insert(
                id.clone(),
                QrSession {
                    token,
                    image: image.clone(),
                    status: "waiting",
                    expires_at_ms,
                    last_poll: Instant::now() - std::time::Duration::from_secs(10),
                    client,
                    jar,
                    account_id: None,
                    last_error: None,
                },
            );
        }
        Ok(json!({
            "id": id,
            "status": "waiting",
            "image": image,
            "expires_at": expires_at_ms,
        }))
    }

    /// Poll one session; on confirmation builds and stores the credential.
    pub async fn poll(&self, id: &str) -> Result<Value> {
        // Clone what we need out of the lock; never hold it across await.
        let (token, status, last_poll, expired) = {
            let map = self.inner.lock().map_err(|_| anyhow!("登录会话不存在"))?;
            let s = map.get(id).ok_or_else(|| anyhow!("登录会话不存在"))?;
            (s.token.clone(), s.status, s.last_poll, s.expires_at_ms <= now_ms())
        };
        if expired || matches!(status, "confirmed" | "expired" | "canceled") {
            let account_id = self.account_id(id);
            return Ok(status_json(status, account_id));
        }
        // Throttle.
        if last_poll.elapsed().as_millis() < POLL_THROTTLE_MS as u128 {
            return Ok(status_json("waiting", None));
        }

        // One upstream check.
        let (client, jar) = {
            let map = self.inner.lock().map_err(|_| anyhow!("登录会话不存在"))?;
            let s = map.get(id).ok_or_else(|| anyhow!("登录会话不存在"))?;
            (s.client.clone(), s.jar.clone())
        };
        let url = format!(
            "{}check_qrconnect/?{}&token={}",
            passport_base(),
            urlencoded_query(QR_PARAMS),
            urlencode(&token)
        );
        let csrf = csrf_from_jar(&jar);
        let resp = get_json_with(&client, &url, Some(&csrf)).await?;
        let data = resp.get("data").cloned().unwrap_or(Value::Null);
        // A non-zero error_code with no `status` means the poll itself was
        // rejected. Two very different cases hide here:
        //
        // * `2156` (服务繁忙…) and similar are *transient* rate-limit/风控
        //   responses. The QR is still valid and the passport session still
        //   exists; re-scanning just adds more pressure and makes it worse.
        //   Keep the session alive, back off, and report "busy" so the UI can
        //   keep polling instead of ending the whole flow.
        // * everything else (e.g. `2035 非法请求`) is a hard client error that
        //   will never resolve on retry — surface it once.
        let err_code = data.get("error_code").and_then(scalar_to_i64).unwrap_or(0);
        let has_status = data.get("status").is_some() || data.get("status_str").is_some();
        if err_code != 0 && !has_status {
            let desc = data
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("请求被拒绝");
            if is_transient_error(err_code) {
                tracing::warn!(target: "doubao_qr", "check_qrconnect busy (retryable): {desc} (error_code={err_code})");
                // Mark the poll time so the next attempt is throttled.
                if let Ok(mut map) = self.inner.lock() {
                    if let Some(s) = map.get_mut(id) {
                        s.last_poll = Instant::now();
                        s.last_error = Some(format!("{desc} (error_code={err_code})"));
                    }
                }
                return Ok(json!({
                    "status": "busy",
                    "message": desc,
                    "error_code": err_code,
                }));
            }
            bail!("豆包登录轮询被拒绝: {desc} (error_code={err_code})");
        }
        let raw = data
            .get("status")
            .or_else(|| data.get("status_str"))
            .map(scalar_to_string)
            .unwrap_or_default();
        let status = qr_status(&raw);
        if status != "waiting" {
            tracing::info!(target: "doubao_qr", "check_qrconnect raw_status={raw:?} mapped={status} data={data}");
        }

        match status {
            "confirmed" => match finish_confirmed(&client, &jar, &data).await {
                Ok(credential) => {
                    let account_id = credential.id.clone();
                    super::upsert_doubao(credential)?;
                    if let Ok(mut map) = self.inner.lock() {
                        if let Some(s) = map.get_mut(id) {
                            s.status = "confirmed";
                            s.account_id = Some(account_id.clone());
                            s.image.clear();
                        }
                    }
                    tracing::info!(target: "doubao_qr", "scan login confirmed, account {account_id} saved");
                    Ok(status_json("confirmed", Some(account_id)))
                }
                Err(e) => {
                    // Identity resolution (account/info, /chat scrape) can also
                    // be rate-limited right after confirmation. If the passport
                    // is merely busy, keep the session on "scanned" so the next
                    // poll retries instead of forcing a fresh scan (more
                    // scans = more 风控). Only hard failures end the session.
                    if is_busy_error(&e) {
                        tracing::warn!(target: "doubao_qr", "scan login finish busy (retryable): {e}");
                        if let Ok(mut map) = self.inner.lock() {
                            if let Some(s) = map.get_mut(id) {
                                s.status = "scanned";
                                s.last_poll = Instant::now();
                                s.last_error = Some(e.to_string());
                            }
                        }
                        return Ok(json!({ "status": "busy", "message": "服务繁忙，正在重试…" }));
                    }
                    // Surface the real reason (cookie jar empty / scrape / uid) and
                    // stop re-polling, so the UI shows it once instead of looping.
                    tracing::warn!(target: "doubao_qr", "scan login finish failed: {e}");
                    if let Ok(mut map) = self.inner.lock() {
                        if let Some(s) = map.get_mut(id) {
                            s.status = "canceled";
                        }
                    }
                    Err(e)
                }
            },
            other => {
                let mut map = self.inner.lock().map_err(|_| anyhow!("锁失败"))?;
                if let Some(s) = map.get_mut(id) {
                    s.status = match other {
                        "scanned" => "scanned",
                        "expired" => "expired",
                        "canceled" => "canceled",
                        _ => "waiting",
                    };
                    s.last_poll = Instant::now();
                }
                Ok(status_json(other, None))
            }
        }
    }

    fn account_id(&self, id: &str) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|m| m.get(id).and_then(|s| s.account_id.clone()))
    }

    /// Drop a session.
    pub fn cancel(&self, id: &str) {
        if let Ok(mut map) = self.inner.lock() {
            map.remove(id);
        }
    }
}

fn status_json(status: &str, account_id: Option<String>) -> Value {
    match account_id {
        Some(a) => json!({ "status": status, "account_id": a }),
        None => json!({ "status": status }),
    }
}

fn scalar_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn scalar_to_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Build a displayable QR image: prefer an embedded PNG, else render the
/// `qrcode_index_url` as an SVG data URI.
fn qr_image(data: &Value) -> Option<String> {
    if let Some(raw) = data.get("base64_image").and_then(|v| v.as_str()) {
        let enc = raw.strip_prefix("data:image/png;base64,").unwrap_or(raw);
        if enc.len() <= 700_000 {
            return Some(format!("data:image/png;base64,{enc}"));
        }
    }
    let url = data.get("qrcode_index_url").and_then(|v| v.as_str())?;
    if !trusted_url(url) {
        return None;
    }
    let svg = super::super::workbuddy_auth::generate_qr_svg(url).ok()?;
    Some(format!("data:image/svg+xml;base64,{}", base64_encode(svg.as_bytes())))
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

async fn get_json(client: &reqwest::Client, url: &str) -> Result<Value> {
    get_json_with(client, url, None).await
}

/// GET a passport endpoint as JSON. `csrf` (when given) is sent as
/// `x-tt-passport-csrf-token`: the passport API rejects `check_qrconnect` (and
/// the confirm calls) with `error_code 2035 非法请求` unless that header matches
/// the `passport_csrf_token` cookie set by `get_qrcode`.
async fn get_json_with(client: &reqwest::Client, url: &str, csrf: Option<&str>) -> Result<Value> {
    let mut req = client
        .get(url)
        .header("referer", "https://www.doubao.com/");
    if let Some(csrf) = csrf.filter(|c| !c.is_empty()) {
        req = req.header("x-tt-passport-csrf-token", csrf);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| anyhow!("无法连接豆包登录服务: {e}"))?;
    let status = resp.status();
    if !status.is_success() && !status.is_redirection() {
        bail!("官方登录请求失败 ({})", status.as_u16());
    }
    resp.json::<Value>()
        .await
        .map_err(|e| anyhow!("官方登录响应格式已变化: {e}"))
}

/// Read the `passport_csrf_token` the login jar holds (set by `get_qrcode`).
fn csrf_from_jar(jar: &reqwest::cookie::Jar) -> String {
    use reqwest::cookie::CookieStore;
    let Ok(parsed) = reqwest::Url::parse("https://accounts.doubao.com/") else {
        return String::new();
    };
    let Some(header) = jar.cookies(&parsed) else {
        return String::new();
    };
    let Ok(s) = header.to_str() else { return String::new() };
    s.split(';')
        .find_map(|kv| kv.trim().strip_prefix("passport_csrf_token="))
        .map(|v| v.to_string())
        .unwrap_or_default()
}

/// Complete a confirmed login: follow redirects to set cookies, resolve the
/// uid, scrape web_id, and assemble the credential.
async fn finish_confirmed(
    client: &reqwest::Client,
    jar: &std::sync::Arc<reqwest::cookie::Jar>,
    data: &Value,
) -> Result<DoubaoCredential> {
    // Follow the redirect chain (each hop sets cookies in the jar).
    let mut redirect = data
        .get("redirect_url")
        .and_then(|v| v.as_str())
        .map(|r| r.to_string());
    for _ in 0..5 {
        let Some(url) = redirect.clone() else { break };
        if !trusted_url(&url) {
            bail!("登录跳转地址无效");
        }
        let resp = client
            .get(&url)
            .header("referer", "https://www.doubao.com/")
            .send()
            .await
            .map_err(|e| anyhow!("跟随登录跳转失败: {e}"))?;
        redirect = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(|l| reqwest::Url::parse(&url).ok().and_then(|b| b.join(l).ok()).map(|u| u.to_string()).unwrap_or_else(|| l.to_string()));
    }

    // uid -> device_id.
    let info_url = format!(
        "{}?{}",
        ACCOUNT_INFO,
        urlencoded_query(&[
            ("aid", "582478"),
            ("real_aid", "582478"),
            ("account_sdk_source", "web"),
            ("sdk_version", "2.2.5"),
        ])
    );
    let info = get_json_with(client, &info_url, Some(&csrf_from_jar(jar))).await?;
    let user = info.get("data").cloned().unwrap_or(Value::Null);
    let uid = user
        .get("user_id_str")
        .or_else(|| user.get("user_id"))
        .map(scalar_to_string)
        .unwrap_or_default();
    tracing::info!(target: "doubao_qr", "account/info uid={uid:?} raw={user}");
    if uid.is_empty() || !uid.chars().all(|c| c.is_ascii_digit()) {
        bail!("未取得已登录账号身份，请重新扫码");
    }
    let nickname = user
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("扫码账号")
        .to_string();

    // web_id from the chat home page.
    let home = client
        .get(CHAT_HOME)
        .header("referer", "https://www.doubao.com/")
        .send()
        .await
        .map_err(|e| anyhow!("读取豆包主页失败: {e}"))?
        .text()
        .await
        .map_err(|e| anyhow!("读取豆包主页失败: {e}"))?;
    let (web_id, _aid, _pc) =
        web_context(&home).ok_or_else(|| anyhow!("官网未返回设备上下文，请重试"))?;

    // Cookies for doubao.com, read straight from the session jar.
    let cookies = cookies_from_jar(jar);
    tracing::info!(
        target: "doubao_qr",
        "web_id={web_id} cookies={:?}",
        cookies.iter().map(|c| c.name.clone()).collect::<Vec<_>>()
    );
    if !cookies.iter().any(|c| c.name == "sessionid" || c.name == "sessionid_ss") {
        bail!("扫码已确认，但登录凭证尚未就绪，请重试");
    }

    Ok(DoubaoCredential {
        id: DoubaoCredential::id_for(&uid),
        label: nickname.clone(),
        ms_token: cookies
            .iter()
            .find(|c| c.name == "msToken")
            .map(|c| c.value.clone())
            .unwrap_or_default(),
        cookies,
        uid,
        web_id,
        nickname,
        sec_user_id: String::new(),
        enabled: true,
        cooldown_until_ms: None,
        last_error: String::new(),
        created_at_ms: now_ms(),
        quota_remaining: None,
        quota_total: None,
        last_checkin_date: String::new(),
    })
}

/// Enumerate the login cookies the session jar holds for `www.doubao.com`.
///
/// `reqwest::cookie::Jar` exposes only the `Cookie` header for a URL, not the
/// cookies individually, so we parse that header. Cookie *domain* is not
/// recoverable from it; we record `.doubao.com`, which is where they came from.
fn cookies_from_jar(jar: &reqwest::cookie::Jar) -> Vec<super::DoubaoCookie> {
    // EnsureCookieStore trait is required to call `.cookies()`.
    use reqwest::cookie::CookieStore;
    let Ok(parsed) = reqwest::Url::parse("https://www.doubao.com/") else {
        return Vec::new();
    };
    let Some(header) = jar.cookies(&parsed) else {
        return Vec::new();
    };
    let Ok(s) = header.to_str() else { return Vec::new() };
    s.split(';')
        .filter_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (!k.is_empty()).then(|| super::DoubaoCookie {
                name: k.to_string(),
                value: v.to_string(),
                domain: ".doubao.com".to_string(),
            })
        })
        .collect()
}

fn random_hex() -> String {
    let b: [u8; 16] = rand::random();
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_upstream_status_words() {
        assert_eq!(qr_status("0"), "waiting");
        assert_eq!(qr_status("scanning"), "scanned");
        assert_eq!(qr_status("confirmed"), "confirmed");
        assert_eq!(qr_status("EXPIRED"), "expired");
        assert_eq!(qr_status("8"), "canceled");
        assert_eq!(qr_status("weird"), "waiting");
    }

    /// 2156 (服务繁忙) is transient: keep the session and retry. It must never
    /// be treated as a hard failure, which would force a re-scan and worsen the
    /// rate-limit.
    #[test]
    fn busy_errors_are_retryable() {
        assert!(is_transient_error(2156));
        assert!(!is_transient_error(2035));
        let busy = anyhow::anyhow!("服务繁忙，请重启客户端或重装后重试 (error_code=2156)");
        assert!(is_busy_error(&busy));
        let hard = anyhow::anyhow!("未取得已登录账号身份，请重新扫码");
        assert!(!is_busy_error(&hard));
    }

    #[test]
    fn trust_only_doubao_https() {        assert!(trusted_url("https://www.doubao.com/x"));
        assert!(trusted_url("https://doubao.com"));
        assert!(!trusted_url("http://www.doubao.com"));
        assert!(!trusted_url("https://evil.doubao.com.evil.com"));
        assert!(!trusted_url("https://example.com"));
    }

    #[test]
    fn scrapes_web_id_from_router_data() {
        let html = r#"<html><script>window._ROUTER_DATA = {"loaderData":{"chat_layout":{"chat_layout":{"aid":"1044603","pc_version":"2.39.7","launchCore":{"web_id":"7714247264935970304"}}}}};</script>"#;
        let (web, aid, pc) = web_context(html).unwrap();
        assert_eq!(web, "7714247264935970304");
        assert_eq!(aid, "1044603");
        assert_eq!(pc, "2.39.7");
    }

    /// `check_qrconnect` rejects requests (2035 非法请求) unless the
    /// `x-tt-passport-csrf-token` header carries the cookie's csrf value.
    /// `csrf_from_jar` is the source of that header.
    #[test]
    fn reads_csrf_token_from_jar() {
        let jar = reqwest::cookie::Jar::default();
        let url = reqwest::Url::parse("https://accounts.doubao.com/passport/web/get_qrcode/").unwrap();
        jar.add_cookie_str("passport_csrf_token=abc123; Domain=doubao.com; Path=/", &url);
        assert_eq!(csrf_from_jar(&jar), "abc123");
        // Empty jar -> empty token (never a bogus header value).
        assert_eq!(csrf_from_jar(&reqwest::cookie::Jar::default()), "");
    }

    #[test]
    fn missing_router_data_is_none() {
        assert!(web_context("<html>nothing</html>").is_none());
    }
}
