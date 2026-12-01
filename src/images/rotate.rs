//! Fan-out of `n` and credential rotation for the image-family routes.
//!
//! Two measured facts about the vendor image routes drive this module. Both were
//! probed live on 2026-12-01 against `www.codebuddy.cn`:
//!
//! | probe | result |
//! |---|---|
//! | `n: 2` on `/v2/images/generations` | **1 image returned**, 6.86 credits |
//! | `n: 2` on `/v2/images/edits` | **1 image returned**, 6.86 credits |
//! | 6 concurrent single-image requests | all 6 succeeded in 13.6 s wall (vs 11–13 s each when serialised) |
//!
//! The vendor **silently ignores `n`**. Forwarding it untouched — which is what
//! this gateway used to do — made an OpenAI-compatible `n: 4` request answer
//! with one image and no explanation, so a caller that trusted the field got a
//! quarter of what it asked for and could not tell why. [`MAX_IMAGES_PER_REQUEST`]
//! images are therefore requested as that many **concurrent single-image calls**
//! and merged, which is exactly what the third row proves is safe: the vendor
//! accepts parallel calls, so the wall-clock cost is roughly one image's latency
//! rather than N.
//!
//! The second job is failure handling. The image handlers used to pick one
//! credential, call, and on a limit simply cool that credential down and return
//! the error — so an exhausted account failed the image even when the pool held
//! three healthy ones, while the *chat* path would have failed over. [`serve`]
//! closes that gap: a limit-class failure cools the account and retries the same
//! body on the next untried one, mirroring the chat path's
//! `is_switchable_error` → `pool.switch` → retry loop.
//!
//! ## What is deliberately not rotated
//!
//! Only limit-class failures rotate. A 400 (bad prompt, unsupported size), a
//! content-policy refusal, and `14401 route config not found` say nothing about
//! the account, so retrying them elsewhere would spend another round trip to
//! reach the same answer — and, worse, cool a *healthy* account down for 60 s.
//! `14401` used to be classified as rate-limiting here; that was wrong: it means
//! the model id has no upstream route registered, which no account can fix.

use super::handler::{build_apply_auth, ImageIdentity, NO_CREDENTIAL_MESSAGE};
use super::request::{ImageEditRequest, ImageGenerationRequest, ImageGenerationResponse};
use crate::config::Config;
use crate::error::{ProxyError, ProxyResult};
use crate::session_pool::SharedCredentialPool;
use crate::settings::LogBuffer;
use futures::stream::StreamExt;
use std::sync::Arc;

/// Most images one request may generate.
///
/// Four, not "as many as asked": each image is billed separately (~6.86 credits)
/// and costs the vendor a real generation, so a client typo (`n: 40`) that was
/// silently multiplied would be an expensive surprise. The limit is enforced
/// *before* any upstream call, and the message says how to get more (parallel
/// requests) rather than only that the number is too big.
pub(crate) const MAX_IMAGES_PER_REQUEST: u32 = 4;

/// Most credentials one image call may try.
///
/// Mirrors the chat path's bound: enough to walk past a couple of exhausted
/// accounts, few enough that a pool where *every* account is limited answers
/// promptly instead of retrying forever.
const MAX_CREDENTIAL_ATTEMPTS: usize = 4;

/// Cooldown applied to a credential after a plain rate limit, in ms.
///
/// Same 60 s as the chat path: a frequency limit clears in that window, while a
/// daily quota does not — see [`cooldown_ms_for`].
const CREDENTIAL_COOLDOWN_MS: i64 = 60_000;

const GENERATION_ROUTE: &str = "/v1/images/generations";
const EDIT_ROUTE: &str = "/v1/images/edits";

/// Extract the vendor's own `code` from a rendered error.
///
/// The envelope is rendered as `image upstream error: code=14402 msg=…`, so the
/// only reliable handle is the number itself. It must be parsed rather than
/// substring-matched: `14402` ("unsupported image size") **contains** `402`, and
/// a naive `text.contains("402")` classified an unsupported size as "out of
/// credit" — cooling a perfectly healthy account for a request whose fault was
/// the caller's. A real instance of that was caught by
/// `rate_limit_detection_separates_limits_from_bad_requests` below.
fn vendor_code(error: &ProxyError) -> Option<i64> {
    let text = error.to_string();
    for marker in ["code=", "\"code\":", "code:"] {
        let Some(rest) = text.split(marker).nth(1) else {
            continue;
        };
        let digits: String = rest
            .trim_start()
            .trim_start_matches('"')
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(code) = digits.parse::<i64>() {
            return Some(code);
        }
    }
    None
}

/// WorkBuddy business codes that mean "this account is spent for now".
///
/// `11105` quota exhausted, `11106` frequency limited, `14018` 额度已用尽.
/// Matched exactly (see [`vendor_code`] for why substring matching is wrong).
const LIMIT_CODES: &[i64] = &[11105, 11106, 14018];

/// Whether the account's daily quota is what ran out.
///
/// A daily quota resets at local midnight, not in a minute, so it needs a
/// different cooldown from a frequency limit — see [`cooldown_ms_for`].
fn is_daily_quota(error: &ProxyError) -> bool {
    matches!(vendor_code(error), Some(14018 | 11105))
}

/// Whether a failure is worth retrying on another account.
///
/// * **402 / 403 / 429 status** — out of credit, banned/refused, rate limited.
///   Account-specific, and read from the status so the vendor's body text cannot
///   mislead.
/// * **`LIMIT_CODES`** — these arrive inside an HTTP 200 envelope, where there is
///   no status to key off.
/// * wording fallbacks, for a vendor message that names the reason without a code
///   this gateway decodes: `rate limit`, `quota`, `too many requests`, `额度已用尽`.
///
/// **`14401` is deliberately absent** — it means the model id has no upstream
/// route registered, which no account can fix; retrying it elsewhere would only
/// pay another round trip and cool a healthy account.
pub(crate) fn is_rate_limited(error: &ProxyError) -> bool {
    if let ProxyError::UpstreamRejected { status, .. } = error {
        if matches!(*status, 402 | 403 | 429) {
            return true;
        }
    }
    if LIMIT_CODES.contains(&vendor_code(error).unwrap_or_default()) {
        return true;
    }
    let text = error.to_string().to_lowercase();
    ["rate limit", "too many requests", "quota", "额度已用尽"]
        .iter()
        .any(|needle| text.contains(needle))
}

/// How long to cool an account down after `error`.
///
/// A daily-quota exhaustion does **not** reset in 60 s — it resets at local
/// midnight. Parking it for a minute would re-pick the same dead account every
/// minute for the rest of the day, so that class is parked until midnight exactly
/// as the chat path does. Every other limit keeps the ordinary minute.
pub(crate) fn cooldown_ms_for(error: &ProxyError) -> i64 {
    if is_daily_quota(error) {
        crate::util::ms_until_local_midnight(CREDENTIAL_COOLDOWN_MS)
    } else {
        CREDENTIAL_COOLDOWN_MS
    }
}

/// What one call actually did, for the log line and the request-detail story.
#[derive(Debug, Default, Clone)]
pub(crate) struct RotationTrace {
    /// Upstream attempts made (1 when nothing had to be retried).
    pub attempts: u32,
    /// Credentials that were cooled and stepped over before the success.
    pub switched: Vec<String>,
    /// Whether every available credential was tried without success.
    pub exhausted: bool,
}

/// Which body a [`serve`] call sends.
///
/// An enum rather than a generic closure so the rotation loop exists **once**:
/// generation and editing differ only in which `upstream::*` function is called,
/// and duplicating the loop is how the two would drift on cooldowns or on what
/// counts as retriable.
enum Body<'a> {
    Generate(&'a ImageGenerationRequest),
    Edit(&'a ImageEditRequest),
}

/// Serve one image on one credential, rotating through the pool on a limit.
///
/// A failure is returned *after* the pool has been cooled, so no caller repeats
/// that (double-cooling would silently extend the cooldown each time).
async fn serve(
    client: &reqwest::Client,
    config: &Config,
    pool: &SharedCredentialPool,
    logs: &Arc<LogBuffer>,
    body: Body<'_>,
    model: &str,
    route: &str,
) -> (ProxyResult<ImageGenerationResponse>, RotationTrace) {
    let mut trace = RotationTrace::default();
    let mut tried: Vec<String> = Vec::new();
    let mut last_error: Option<ProxyError> = None;

    for _ in 0..max_credential_attempts(config, pool).await {
        trace.attempts += 1;
        let identity = pick_untried(config, pool, &tried).await;
        if matches!(identity, ImageIdentity::None) {
            break;
        }
        // Only a pool credential can be rotated; a static key has exactly one
        // value, so retrying it would just repeat the same call.
        let credential_id = match &identity {
            ImageIdentity::Credential(credential) => Some(credential.id.clone()),
            _ => None,
        };
        let apply_auth = build_apply_auth(config, &identity);

        let outcome = match &body {
            Body::Generate(request) => {
                super::upstream::generate(client, config, request, model, apply_auth).await
            }
            Body::Edit(request) => {
                super::upstream::edit(client, config, request, model, apply_auth).await
            }
        };

        match outcome {
            Ok(response) => return (Ok(response), trace),
            Err(error) => {
                let limited = is_rate_limited(&error);
                let mut rotate = false;
                if let Some(id) = credential_id {
                    tried.push(id.clone());
                    // Cool on any limit, even when rotation is switched off: the
                    // next request must not immediately re-pick a dead account.
                    if limited {
                        pool.mark_limited(&id, cooldown_ms_for(&error)).await;
                    }
                    rotate = limited && config.session_switch_enabled;
                    if rotate {
                        trace.switched.push(id);
                    }
                }
                last_error = Some(error);

                // Only a limit on a rotatable credential can be fixed elsewhere,
                // and only if some account is actually left untried. Claiming a
                // rotation with nowhere to go would log "rotating to another
                // account" on the last exhausted one and then fail anyway.
                if !rotate {
                    break;
                }
                if !has_untried(config, pool, &tried).await {
                    trace.exhausted = true;
                    break;
                }
                logs.push(
                    "WARN",
                    format!(
                        "POST {} account {} rate limited; trying another account",
                        route,
                        trace.switched.last().map(String::as_str).unwrap_or("")
                    ),
                )
                .await;
            }
        }
    }

    let error = last_error.unwrap_or_else(|| ProxyError::Rejected {
        status: 401,
        message: NO_CREDENTIAL_MESSAGE.to_string(),
    });
    (Err(error), trace)
}

/// Whether any credential this call has not tried is still usable.
///
/// Split out from [`pick_untried`] so the loop can decide "is there anywhere to
/// rotate to" *before* logging that it is rotating.
async fn has_untried(config: &Config, pool: &SharedCredentialPool, tried: &[String]) -> bool {
    if !config.credential_pool_enabled {
        return false;
    }
    let now = crate::util::unix_millis();
    pool.snapshot()
        .await
        .iter()
        .any(|candidate| candidate.is_usable(now) && !tried.contains(&candidate.id))
}

/// How many credentials may be tried for this request.
///
/// `PROXY_SESSION_SWITCH=false` is the operator's "do not fail over" switch and
/// applies to images exactly as it does to chat.
async fn max_credential_attempts(config: &Config, pool: &SharedCredentialPool) -> usize {
    if !config.session_switch_enabled || !config.credential_pool_enabled || !pool.is_enabled().await
    {
        return 1;
    }
    let now = crate::util::unix_millis();
    let usable = pool
        .snapshot()
        .await
        .iter()
        .filter(|credential| credential.is_usable(now))
        .count();
    let static_key = usize::from(config.api_key.is_some());
    (usable + static_key).clamp(1, MAX_CREDENTIAL_ATTEMPTS)
}

/// Pick the first usable credential this call has not already tried.
///
/// `pick("")` alone would return the same (now cooled) default on every
/// iteration until its cooldown elapsed, so the tried set is what makes the
/// rotation actually walk the pool. Falls back to the static key — the same
/// order as [`super::resolve_image_identity`] — once no pool entry is left.
async fn pick_untried(
    config: &Config,
    pool: &SharedCredentialPool,
    tried: &[String],
) -> ImageIdentity {
    if config.credential_pool_enabled && pool.is_enabled().await {
        let now = crate::util::unix_millis();
        if let Some(credential) = pool
            .snapshot()
            .await
            .into_iter()
            .find(|candidate| candidate.is_usable(now) && !tried.contains(&candidate.id))
        {
            return ImageIdentity::Credential(credential);
        }
    }
    match config.api_key.clone() {
        Some(key) => ImageIdentity::StaticKey(key),
        None => ImageIdentity::None,
    }
}

/// Generate `request.n` images by fanning out concurrent single-image calls.
pub(crate) async fn generate_many(
    client: &reqwest::Client,
    config: &Config,
    pool: &SharedCredentialPool,
    logs: &Arc<LogBuffer>,
    request: &ImageGenerationRequest,
    model: &str,
) -> (ProxyResult<ImageGenerationResponse>, RotationTrace) {
    let count = image_count(request.n);
    // `n` is forced to 1 per call: the vendor ignores it anyway, and sending 1
    // keeps the billing and the response shape unambiguous.
    let mut single = request.clone();
    single.n = Some(1);

    let results = futures::stream::iter(0..count)
        .map(|_| {
            serve(
                client,
                config,
                pool,
                logs,
                Body::Generate(&single),
                model,
                GENERATION_ROUTE,
            )
        })
        .buffer_unordered(count as usize)
        .collect::<Vec<_>>()
        .await;

    merge(results, model)
}

/// Same fan-out for the edit route.
pub(crate) async fn edit_many(
    client: &reqwest::Client,
    config: &Config,
    pool: &SharedCredentialPool,
    logs: &Arc<LogBuffer>,
    request: &ImageEditRequest,
    model: &str,
) -> (ProxyResult<ImageGenerationResponse>, RotationTrace) {
    let count = image_count(request.n);
    let mut single = request.clone();
    single.n = Some(1);

    let results = futures::stream::iter(0..count)
        .map(|_| {
            serve(
                client,
                config,
                pool,
                logs,
                Body::Edit(&single),
                model,
                EDIT_ROUTE,
            )
        })
        .buffer_unordered(count as usize)
        .collect::<Vec<_>>()
        .await;

    merge(results, model)
}

/// Clamp a requested `n` to the range this gateway will actually serve.
fn image_count(n: Option<u32>) -> u32 {
    n.unwrap_or(1).clamp(1, MAX_IMAGES_PER_REQUEST)
}

/// Merge per-call results into one response.
///
/// Merging rule: **every** success is returned — a partial result is more useful
/// than discarding paid-for images because a sibling call failed. The request
/// only fails when no image was produced at all, in which case the first error
/// is reported so the caller sees the actionable reason rather than "all
/// failed".
///
/// `credits` is summed, because the caller's `GET /v1/credits` balance is
/// charged once per upstream call: reporting a single image's figure for a
/// four-image request would understate the spend by 4×.
fn merge(
    results: Vec<(ProxyResult<ImageGenerationResponse>, RotationTrace)>,
    model: &str,
) -> (ProxyResult<ImageGenerationResponse>, RotationTrace) {
    let mut data = Vec::new();
    let mut credits: Option<f64> = None;
    let mut created = 0i64;
    let mut first_error: Option<ProxyError> = None;
    let mut trace = RotationTrace::default();

    for (result, attempt) in results {
        trace.attempts += attempt.attempts;
        trace.switched.extend(attempt.switched);
        trace.exhausted |= attempt.exhausted;
        match result {
            Ok(response) => {
                created = created.max(response.created);
                if let Some(part) = response.credits {
                    credits = Some(credits.unwrap_or(0.0) + part);
                }
                data.extend(response.data);
            }
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }

    if data.is_empty() {
        return (
            Err(first_error.unwrap_or_else(|| {
                ProxyError::Upstream("image fan-out produced no image".to_string())
            })),
            trace,
        );
    }

    (
        Ok(ImageGenerationResponse {
            created,
            data,
            model: Some(model.to_string()),
            credits,
        }),
        trace,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected(status: u16, body: &str) -> ProxyError {
        ProxyError::UpstreamRejected {
            status,
            body: body.to_string(),
            message: format!("image upstream rejected the request ({}) {}", status, body),
        }
    }

    fn response(urls: &[&str], credits: Option<f64>) -> ImageGenerationResponse {
        ImageGenerationResponse {
            created: 1_700_000_000,
            data: urls
                .iter()
                .map(|url| super::super::request::GeneratedImage {
                    url: Some(url.to_string()),
                    b64_json: None,
                    revised_prompt: None,
                })
                .collect(),
            model: Some("hunyuan-image-alpha".to_string()),
            credits,
        }
    }

    /// A limit is retriable; a bad request is not, and must never cool an
    /// account — cooling a healthy identity is the failure this distinguishes.
    #[test]
    fn rate_limit_detection_separates_limits_from_bad_requests() {
        assert!(is_rate_limited(&rejected(429, "{}")), "429 is a limit");
        assert!(
            is_rate_limited(&rejected(402, "{}")),
            "402 is out of credit"
        );
        assert!(
            is_rate_limited(&rejected(403, "{}")),
            "403 is banned/refused"
        );
        assert!(
            !is_rate_limited(&rejected(
                400,
                r#"{"code":14402,"msg":"The requested output image size is not supported."}"#
            )),
            "an unsupported size is the request's fault, not the account's"
        );
        assert!(
            !is_rate_limited(&rejected(400, r#"{"code":10000,"msg":"content refused"}"#)),
            "a content refusal cannot be fixed by another account"
        );
    }

    /// `14402` contains the substring `402`. Matching on text alone therefore
    /// sidelined a healthy account whenever a caller asked for an unsupported
    /// image size — a real defect this test pins.
    #[test]
    fn unsupported_size_is_not_mistaken_for_out_of_credit() {
        let error = rejected(
            400,
            r#"{"code":14402,"msg":"The requested output image size is not supported."}"#,
        );
        assert_eq!(vendor_code(&error), Some(14402));
        assert!(!is_rate_limited(&error), "14402 must not read as 402");
        assert_eq!(cooldown_ms_for(&error), CREDENTIAL_COOLDOWN_MS);
    }

    /// `14401` means "no route config for this model", which no account can fix.
    ///
    /// It used to be treated as a rate limit, so requesting the catalog's
    /// route-less `hunyuan-image-v3.0` cooled a healthy account for 60 s on every
    /// attempt — rotation is meant to make the pool better, not to sideline it.
    #[test]
    fn route_config_error_is_not_a_rate_limit() {
        let error = ProxyError::Upstream(
            "image upstream error: code=14401 msg=route config not found (requestId: r-1)"
                .to_string(),
        );
        assert!(!is_rate_limited(&error));
    }

    /// Quota business codes arrive inside an HTTP 200, where there is no status.
    #[test]
    fn quota_business_codes_are_limits_even_without_a_status() {
        for code in ["11105", "11106", "14018"] {
            let error = ProxyError::Upstream(format!(
                "image upstream error: code={} msg=额度已用尽 (requestId: r)",
                code
            ));
            assert!(is_rate_limited(&error), "{code} must count as a limit");
        }
    }

    /// A daily quota must be parked until midnight, not for a minute.
    #[test]
    fn quota_cooldown_outlives_the_plain_rate_limit() {
        let quota = ProxyError::Upstream("image upstream error: code=14018 msg=额度已用尽".into());
        assert!(
            cooldown_ms_for(&quota) > CREDENTIAL_COOLDOWN_MS,
            "a daily quota does not reset in a minute"
        );
        assert_eq!(
            cooldown_ms_for(&rejected(429, "{}")),
            CREDENTIAL_COOLDOWN_MS
        );
    }

    /// `n` is clamped: a typo must not silently bill 40 images.
    #[test]
    fn image_count_is_clamped_to_the_billing_cap() {
        assert_eq!(image_count(None), 1);
        assert_eq!(image_count(Some(0)), 1);
        assert_eq!(image_count(Some(3)), 3);
        assert_eq!(image_count(Some(4)), 4);
        assert_eq!(image_count(Some(40)), MAX_IMAGES_PER_REQUEST);
    }

    /// Every successful image survives the merge, and credits add up.
    #[test]
    fn merge_keeps_every_image_and_sums_credits() {
        let results = vec![
            (
                Ok(response(&["https://a/1.png"], Some(6.86))),
                RotationTrace::default(),
            ),
            (
                Ok(response(&["https://a/2.png"], Some(6.86))),
                RotationTrace::default(),
            ),
        ];
        let (result, _) = merge(results, "hunyuan-image-alpha");
        let merged = result.expect("partial success is a success");
        assert_eq!(merged.data.len(), 2);
        assert!((merged.credits.unwrap() - 13.72).abs() < 1e-9);
        assert_eq!(merged.model.as_deref(), Some("hunyuan-image-alpha"));
    }

    /// A partial failure still returns the images that were paid for.
    ///
    /// Discarding them would bill the user and hand back nothing.
    #[test]
    fn merge_returns_successes_even_when_one_call_fails() {
        let results = vec![
            (
                Ok(response(&["https://a/1.png"], Some(6.86))),
                RotationTrace::default(),
            ),
            (Err(rejected(400, "nope")), RotationTrace::default()),
        ];
        let (result, _) = merge(results, "m");
        let merged = result.expect("one image is still a result");
        assert_eq!(merged.data.len(), 1);
    }

    /// With nothing to return, the caller must see the actionable reason.
    #[test]
    fn merge_surfaces_the_first_error_when_every_call_fails() {
        let results = vec![
            (Err(rejected(400, "bad size")), RotationTrace::default()),
            (Err(rejected(429, "slow down")), RotationTrace::default()),
        ];
        let (result, _) = merge(results, "m");
        let error = result.expect_err("nothing produced an image");
        assert!(error.to_string().contains("bad size"), "{}", error);
    }
}
