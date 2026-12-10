//! Antigravity upstream path.
//!
//! Called from the top of [`super::forward::forward_request`] when the request
//! targets the Antigravity provider (`ModelsFlavor::Antigravity` or an
//! `antigravity/` model prefix). This is kept distinct from the WorkBuddy
//! send/retry loop on purpose: Antigravity's failure semantics are HTTP status +
//! Gemini `error.status` (see [`crate::channels::antigravity::AgError`]), not
//! WorkBuddy's business-code substrings, and its requests carry a Bearer OAuth
//! token plus a project id resolved per account.
//!
//! It owns: account selection from the Antigravity pool, proactive/passive token
//! refresh, project discovery, 401→renew→retry, 429/quota→cooldown+switch, and
//! handing the translated result to the shared flavor pipeline (so stats, TTFT,
//! logging and override attribution come for free).

use super::*;
use crate::antigravity::{self, AntigravityCredential};
use crate::channels::antigravity as api;
use crate::channels::antigravity::AgError;

/// Number of distinct account attempts before giving up.
const MAX_ACCOUNT_ATTEMPTS: usize = 3;

/// How long to wait before retrying the *same* account after a transient
/// upstream rate-limit response, when no other account can take the request.
const TRANSIENT_RETRY_BACKOFF_MS: i64 = 1_500;

/// Cap on those in-place retries, so a genuinely exhausted account still fails
/// promptly instead of hanging the caller.
const MAX_TRANSIENT_RETRIES: usize = 2;

/// Forward an Antigravity request, translating to/from the Gemini wire format.
///
/// `openai_req.model` already has any `antigravity/` prefix stripped by the
/// caller.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn forward_antigravity_request(
    config: Arc<Config>,
    client: Client,
    openai_req: openai::OpenAIRequest,
    gui_logs: Arc<crate::settings::LogBuffer>,
    client_model: String,
    stats: Arc<StatsDb>,
    flavor: ApiFlavor,
    streaming: bool,
    route: &'static str,
    start: Instant,
    session: SessionInfo,
    tag: String,
    overrides: std::sync::Arc<std::sync::Mutex<OverrideTrace>>,
    pool: crate::antigravity::SharedAntigravityPool,
) -> ProxyResult<Response> {
    // Re-sync from the credential file before choosing an account.
    //
    // The pool is installed at startup, but accounts are added or re-enabled
    // from the console afterwards, and the desktop's "restart proxy" path only
    // rebinds the listener — it never re-installs the pool. Without this, a
    // running gateway served a snapshot taken at launch: a freshly added account
    // was invisible, and one disabled in the UI kept being used.
    //
    // Cheap in the common case: the reload compares the parsed store with the
    // in-memory entries and keeps the existing ones (so in-memory cooldowns are
    // preserved) unless the file actually changed.
    pool.reload_from_store().await;

    let enabled = pool.is_enabled().await;
    let mut last_err: Option<ProxyError> = None;

    for attempt in 0..MAX_ACCOUNT_ATTEMPTS {
        let Some(cred) = pick_credential(&pool, &session, attempt).await else {
            // No usable account left. If a previous attempt already failed,
            // surface *that* error (e.g. 429 quota) — reporting "no account"
            // would hide the real cause. Only a genuinely empty/disabled pool
            // gets the "add an account" hint.
            if let Some(err) = last_err.take() {
                return Err(err);
            }
            return Err(ProxyError::Upstream(
                "Antigravity：当前没有可用账号（可能全部处于冷却/限流中，或未添加）。请稍后重试，或在「Antigravity 账号」里确认至少一个账号为启用且非冷却状态".to_string(),
            ));
        };

        // Proactive refresh: renew before spending the request if the token is
        // near expiry. On failure the passive 401 path below still gets a shot.
        let cred = match ensure_fresh(&client, &pool, &gui_logs, cred, &tag).await {
            Ok(c) => c,
            Err(e) => {
                last_err = Some(ProxyError::Upstream(e));
                continue;
            }
        };

        // Resolve the project id (cached on the credential).
        let mut cred = cred;
        if cred.project_id.trim().is_empty() {
            match antigravity::resolve_project(&client, &mut cred).await {
                Ok(_) => {
                    pool.update_credential(cred.clone()).await;
                }
                Err(e) => {
                    last_err = Some(ProxyError::Upstream(format!(
                        "Antigravity 账号 {} 获取项目失败: {e}",
                        cred.label
                    )));
                    // Not a token problem: skip this account, try the next.
                    pool.mark_limited(&cred.id, 60_000).await;
                    continue;
                }
            }
        }

        let mut refreshed_once = false;
        // In-place retries after a transient upstream rate-limit, bounded by
        // MAX_TRANSIENT_RETRIES and reset per request.
        let mut transient_retries = 0usize;
        loop {
            if streaming {
                match dispatch_stream(&client, &cred, &openai_req, &config, &gui_logs, &tag, &session).await {
                    Ok((frames, upstream_start)) => {
                        return Ok(stream_response(
                            frames,
                            flavor,
                            &openai_req.model,
                            client_model,
                            route,
                            start,
                            upstream_start,
                            gui_logs,
                            stats,
                            session,
                            tag,
                            overrides,
                        ));
                    }
                    Err((err, before_body)) => {
                        // Before any byte was sent we can still renew/switch.
                        if before_body {
                            if let Some(action) = classify(&err, &mut refreshed_once, &mut transient_retries, &cred, &pool, &client, &gui_logs, &tag).await {
                                match action {
                                    Action::RetrySame(c) => {
                                        cred = *c;
                                        continue;
                                    }
                                    Action::NextAccount => {
                                        last_err = Some(proxy_error(err));
                                        break;
                                    }
                                    Action::Fail(e) => return Err(e),
                                }
                            }
                        }
                        return Err(proxy_error(err));
                    }
                }
            } else {
                match api::generate(&client, &cred, &openai_req).await {
                    Ok(resp) => {
                        return crate::proxy::response::non_streaming_response(
                            resp,
                            flavor,
                            &openai_req.model,
                            client_model,
                            route,
                            start,
                            UpstreamTiming::default(),
                            &config,
                            stats,
                            &session,
                            &tag,
                            &overrides,
                        )
                        .await;
                    }
                    Err(err) => {
                        if let Some(action) = classify(&err, &mut refreshed_once, &mut transient_retries, &cred, &pool, &client, &gui_logs, &tag).await {
                            match action {
                                Action::RetrySame(c) => {
                                    cred = *c;
                                    continue;
                                }
                                Action::NextAccount => {
                                    last_err = Some(proxy_error(err));
                                    break;
                                }
                                Action::Fail(e) => return Err(e),
                            }
                        }
                        return Err(proxy_error(err));
                    }
                }
            }
        }
        let _ = enabled;
    }

    Err(last_err.unwrap_or_else(|| ProxyError::Upstream("Antigravity：所有账号均失败".to_string())))
}

/// Pick the account for this attempt.
///
/// The pool is default-first: a healthy pick always returns the default. After a
/// failure, `classify` calls `mark_limited` on the failed account, which both
/// cools it and drops its sticky bindings; the next `pick` therefore skips it
/// and either serves the default or re-homes the session onto a replacement.
async fn pick_credential(
    pool: &crate::antigravity::SharedAntigravityPool,
    session: &SessionInfo,
    _attempt: usize,
) -> Option<AntigravityCredential> {
    let snap = pool.snapshot().await;
    let picked = pool.pick(&session.session_id).await;
    if std::env::var_os("PROXY_ANTIGRAVITY_DEBUG").is_some() {
        let now = crate::util::unix_millis();
        let rows: Vec<String> = snap
            .iter()
            .map(|c| format!("{}(enabled={},usable={},exp={:?})", c.id, c.enabled, c.is_usable(now), c.expires_at_ms))
            .collect();
        eprintln!("[ag] pool_size={} rows=[{}] picked={:?}", snap.len(), rows.join(","), picked.as_ref().map(|c| &c.id));
    }
    picked
}

/// Proactively refresh if due; otherwise return the credential unchanged.
async fn ensure_fresh(
    client: &reqwest::Client,
    pool: &crate::antigravity::SharedAntigravityPool,
    gui_logs: &Arc<crate::settings::LogBuffer>,
    cred: AntigravityCredential,
    tag: &str,
) -> Result<AntigravityCredential, String> {
    let now = crate::util::unix_millis();
    if !cred.needs_refresh(now) {
        return Ok(cred);
    }
    let mut fresh = cred.clone();
    match antigravity::refresh_access_token(client, &mut fresh).await {
        Ok(()) => {
            pool.update_credential(fresh.clone()).await;
            gui_logs
                .push("INFO", format!("已刷新 Antigravity 令牌 id={} {}", fresh.id, tag))
                .await;
            Ok(fresh)
        }
        Err(e) => {
            let msg = e.to_string();
            pool.mark_refresh_failed(&cred.id, 60_000, &msg).await;
            antigravity::mark_refresh_failure(&cred, &msg, antigravity::refresh_failure_needs_relogin(&cred, &msg));
            gui_logs
                .push("WARN", format!("刷新 Antigravity 令牌失败 id={} {} | {msg}", cred.id, tag))
                .await;
            Err(msg)
        }
    }
}

enum Action {
    RetrySame(Box<AntigravityCredential>),
    NextAccount,
    Fail(ProxyError),
}

/// Decide what to do after an error.
async fn classify(
    err: &AgError,
    refreshed_once: &mut bool,
    transient_retries: &mut usize,
    cred: &AntigravityCredential,
    pool: &crate::antigravity::SharedAntigravityPool,
    client: &reqwest::Client,
    gui_logs: &Arc<crate::settings::LogBuffer>,
    tag: &str,
) -> Option<Action> {
    // Auth: renew once, retry the same account.
    if err.is_auth() && !*refreshed_once {
        *refreshed_once = true;
        let mut fresh = cred.clone();
        if antigravity::refresh_access_token(client, &mut fresh).await.is_ok() {
            pool.update_credential(fresh.clone()).await;
            gui_logs
                .push("INFO", format!("Antigravity 401/403，已刷新并重试 id={} {}", cred.id, tag))
                .await;
            return Some(Action::RetrySame(Box::new(fresh)));
        }
    }

    if err.is_bad_request() {
        // Bad request: never switch accounts — the request itself is wrong.
        return Some(Action::Fail(proxy_error(err.clone())));
    }

    // A transport failure (TLS reset, connect error, read abort) says nothing
    // about the account. Retrying briefly is right; benching the credential is
    // not — and doing so was how one network blip turned into a minute of
    // "no usable account" for every subsequent request.
    if err.transport {
        if *transient_retries < MAX_TRANSIENT_RETRIES {
            *transient_retries += 1;
            gui_logs
                .push(
                    "WARN",
                    format!(
                        "Antigravity 网络抖动，重试 id={} ({}) {}",
                        cred.id, err, tag
                    ),
                )
                .await;
            tokio::time::sleep(std::time::Duration::from_millis(
                TRANSIENT_RETRY_BACKOFF_MS as u64,
            ))
            .await;
            return Some(Action::RetrySame(Box::new(cred.clone())));
        }
        // Retries exhausted: report the transport error as-is, and leave the
        // account alone so the next request can still use it.
        return Some(Action::Fail(proxy_error(err.clone())));
    }

    // Account verification is terminal: the same token is refused until the
    // human clicks Google's link, so retrying only burns the caller's budget.
    if err.needs_account_verification() {
        return Some(Action::Fail(proxy_error(err.clone())));
    }

    if err.is_retryable() || err.is_auth() {
        // A 429 from this gateway is a **burst** rate-limit, not an exhausted
        // wallet: `retrieveUserQuota` keeps reporting ~full, and the very same
        // account succeeds seconds later (observed: `ok 2296ms` at 10:30:34,
        // then 429 at 10:30:37). Benching the account for a minute on each blip
        // was therefore backwards — it turned a 2-second hiccup into a minute of
        // failures, and because the pool held one account, into "no usable
        // account" for every request that followed.
        //
        // So: retry the same account with backoff first. Only when the retries
        // are spent — or when another account is available to take over — do we
        // park this one.
        let others_usable = pool
            .snapshot()
            .await
            .iter()
            .any(|c| c.id != cred.id && c.is_usable(crate::util::unix_millis()));
        if !others_usable && *transient_retries < MAX_TRANSIENT_RETRIES {
            *transient_retries += 1;
            let wait = err
                .retry_after_ms
                .filter(|ms| *ms > 0)
                .unwrap_or(TRANSIENT_RETRY_BACKOFF_MS);
            gui_logs
                .push(
                    "WARN",
                    format!(
                        "Antigravity 上游限流，{}ms 后重试同一账号 id={} ({}) {}",
                        wait, cred.id, err, tag
                    ),
                )
                .await;
            tokio::time::sleep(std::time::Duration::from_millis(wait as u64)).await;
            return Some(Action::RetrySame(Box::new(cred.clone())));
        }
        // Give up for this request. Park the account only when that cannot make
        // things worse — i.e. when something else can serve. A single-account
        // pool stays usable, so the client's own retry can succeed.
        if others_usable {
            let cooldown = err
                .retry_after_ms
                .filter(|ms| *ms > 0)
                .unwrap_or(60_000);
            pool.mark_limited(&cred.id, cooldown).await;
            gui_logs
                .push("WARN", format!("Antigravity 换号：{} ({}) {}", cred.id, err, tag))
                .await;
            return Some(Action::NextAccount);
        }
        return Some(Action::Fail(proxy_error(err.clone())));
    }

    None
}

fn proxy_error(err: AgError) -> ProxyError {
    // `VALIDATION_REQUIRED`: the account needs a browser check. Retrying or
    // renewing the token cannot clear it, so say what to do instead of echoing
    // a bare "Verify your account to continue." the operator cannot act on.
    if err.needs_account_verification() {
        let url = err.validation_url.as_deref().unwrap_or("");
        let message = format!(
            "Antigravity 账号需要人工验证：请在浏览器打开 {url} 完成验证后重试（这不是 API Key 失效，也无需重新登录本网关）"
        );
        let body = serde_json::json!({
            "error": {
                "message": message,
                "status": "ACCOUNT_VERIFICATION_REQUIRED",
                "validation_url": url,
            }
        })
        .to_string();
        return ProxyError::UpstreamRejected {
            status: 403,
            message,
            body,
        };
    }

    // Antigravity quota/rate (429) and permission (403) are states the client
    // can act on; relay the status verbatim instead of the generic 502 the
    // shared path would give. Everything else stays `from_upstream`.
    if err.status == 429 || err.status == 403 {
        let body = serde_json::json!({
            "error": {
                "message": err.message,
                "status": err.status_str,
                "retry_after_ms": err.retry_after_ms,
            }
        })
        .to_string();
        return ProxyError::UpstreamRejected {
            status: err.status,
            message: format!("Antigravity 上游 {}: {}", err.status, err.message),
            body,
        };
    }
    ProxyError::from_upstream(err.status, err.message)
}

/// Dispatch a streaming call and classify a failure by whether any body was
/// consumed (we approximate with the HTTP status class: a non-2xx status is
/// "before body" and safe to renew/switch; a mid-stream error is not).
async fn dispatch_stream(
    client: &reqwest::Client,
    cred: &AntigravityCredential,
    req: &openai::OpenAIRequest,
    _config: &Config,
    _gui_logs: &Arc<crate::settings::LogBuffer>,
    _tag: &str,
    _session: &SessionInfo,
) -> Result<(std::pin::Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>, Instant), (AgError, bool)>
{
    // `api::stream` surfaces HTTP errors as the first item. To decide
    // renew/switch we peek at that first item here; a status-class error is
    // "before body" (safe), any later error is "after body".
    let mut stream = Box::pin(api::stream(client, cred, req));
    let upstream_start = Instant::now();
    use futures::StreamExt;
    match stream.next().await {
        Some(Err(e)) => Err((e, true)),
        Some(Ok(first)) => {
            let rest = stream.map(|item| item.map_err(|e| std::io::Error::other(e.to_string())));
            let chained = futures::stream::once(async move { Ok(first) }).chain(rest);
            Ok((Box::pin(chained) as std::pin::Pin<Box<dyn Stream<Item = _> + Send>>, upstream_start))
        }
        None => {
            // Empty stream: treat as a successful (empty) reply; the flavor
            // pipeline will emit a bare [DONE].
            let empty = futures::stream::empty();
            Ok((Box::pin(empty), upstream_start))
        }
    }
}

/// Wrap an already-OpenAI-framed stream in the shared flavor SSE pipeline and
/// build the HTTP response with the standard headers.
#[allow(clippy::too_many_arguments)]
fn stream_response(
    upstream: impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    flavor: ApiFlavor,
    upstream_model: &str,
    client_model: String,
    route: &'static str,
    start: Instant,
    upstream_start: Instant,
    gui_logs: Arc<crate::settings::LogBuffer>,
    stats: Arc<StatsDb>,
    session: SessionInfo,
    tag: String,
    overrides: std::sync::Arc<std::sync::Mutex<OverrideTrace>>,
) -> Response {
    let sse = create_flavor_sse_stream(
        upstream,
        flavor,
        upstream_model.to_string(),
        client_model,
        route,
        start,
        upstream_start,
        gui_logs,
        stats,
        session,
        tag,
        overrides,
    );
    let mut headers = HeaderMap::new();
    headers.insert("Content-Type", HeaderValue::from_static("text/event-stream"));
    headers.insert("Cache-Control", HeaderValue::from_static("no-cache"));
    headers.insert("Connection", HeaderValue::from_static("keep-alive"));
    if flavor.sse_allows_cors() {
        headers.insert("Access-Control-Allow-Origin", HeaderValue::from_static("*"));
    }
    (headers, Body::from_stream(sse)).into_response()
}
