//! The `POST /v1/images/generations` handler.

use super::request::{ImageGenerationRequest, ImageGenerationResponse};
use crate::config::Config;
use crate::error::ProxyResult;
use crate::settings::LogBuffer;
use axum::{
    body::Bytes,
    http::HeaderMap,
    response::{IntoResponse, Response},
    Extension, Json,
};
use std::sync::Arc;
use std::time::Duration;

/// Longest prompt the vendor accepts comfortably. Not a hard upstream limit —
/// it is a guard against a client sending a megabyte of text by mistake and
/// paying for a 502 at the end of it.
const MAX_PROMPT_CHARS: usize = 8_000;

/// Which identity serves this image request.
///
/// Mirrors the chat path exactly, because the endpoint authenticates the same
/// way: the pool's default credential when one is usable, otherwise the static
/// key. Sending a login token as `x-api-key` is a 401, which is why the two are
/// returned as a pair rather than flattened to a string.
pub enum ImageIdentity {
    Credential(crate::workbuddy_auth::WorkBuddyCredential),
    StaticKey(String),
    None,
}

impl ImageIdentity {
    pub(crate) fn label(&self) -> String {
        match self {
            ImageIdentity::Credential(c) => format!("credential {}", c.id),
            ImageIdentity::StaticKey(_) => "static key".to_string(),
            ImageIdentity::None => "anonymous".to_string(),
        }
    }
}

/// axum handler for `POST /v1/images/generations`.
///
/// The body is taken as raw [`Bytes`] and parsed here rather than through a
/// `Json` extractor so a malformed body reports *why* it was malformed, in the
/// same shape as the chat routes.
pub async fn images_generations_handler(
    Extension(state): Extension<ImageRouteState>,
    headers: HeaderMap,
    body: Bytes,
) -> ProxyResult<Response> {
    let config = state.config.clone();
    let client = state.client.clone();
    let gui_logs = state.logs.clone();
    let pool = state.pool.clone();
    let stats = state.stats.clone();

    if !state.service.is_running() {
        return Ok(crate::service::service_unavailable_response());
    }

    // Every rejection below is recorded, not just the forwarded ones: the chat
    // path logs rejected requests too, and an image call that 400s on validation
    // is still a request an operator needs to see when a client starts sending
    // garbage. `reject_early` owns the row so no branch can forget it.
    let request: ImageGenerationRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            let message = format!("invalid JSON body: {}", error);
            gui_logs
                .push("WARN", format!("POST /v1/images/generations {}", message))
                .await;
            return reject_early(&stats, &headers, "/v1/images/generations", 400, &message).await;
        }
    };

    if request.prompt.trim().is_empty() {
        gui_logs
            .push(
                "WARN",
                "POST /v1/images/generations rejected: empty prompt".to_string(),
            )
            .await;
        return reject_early(&stats, &headers, "/v1/images/generations", 400, "`prompt` must not be empty").await;
    }
    if request.prompt.chars().count() > MAX_PROMPT_CHARS {
        let message = format!(
            "`prompt` is {} characters; the limit is {}",
            request.prompt.chars().count(),
            MAX_PROMPT_CHARS
        );
        gui_logs
            .push("WARN", format!("POST /v1/images/generations rejected: {}", message))
            .await;
        return reject_early(&stats, &headers, "/v1/images/generations", 400, &message).await;
    }

    // `n` is checked here, before any upstream call, because the vendor silently
    // ignores it: forwarding `n: 9` would bill up to nine generations and return
    // whatever the vendor felt like. See `rotate` for the measurements.
    if let Some(n) = request.n {
        if n > super::rotate::MAX_IMAGES_PER_REQUEST {
            let message = format!(
                "`n` is {}; this gateway serves at most {} images per request \
                 (send several requests concurrently for more)",
                n,
                super::rotate::MAX_IMAGES_PER_REQUEST
            );
            gui_logs
                .push("WARN", format!("POST /v1/images/generations rejected: {}", message))
                .await;
            return reject_early(&stats, &headers, "/v1/images/generations", 400, &message).await;
        }
    }

    // Resolve identity: pool first (image calls burn the same wallet as chat),
    // then the static key. An image has no session, so this uses the default
    // credential — `pick("")` is exactly what `/v1/credits` does for the same
    // reason. The rotation loop re-resolves per attempt; doing it here as well is
    // what answers the actionable 401 before any upstream call.
    let identity = resolve_image_identity(&config, &pool).await;

    if matches!(identity, ImageIdentity::None) {
        return reject_early(
            &stats,
            &headers,
            "/v1/images/generations",
            401,
            NO_CREDENTIAL_MESSAGE,
        )
        .await;
    }

    // Model resolution is the *shared* one: the gateway's `model_map` applies
    // to images exactly as it does to chat, so an operator maps a name once.
    let requested_model = request.model.clone();
    let model = super::model::resolve_model(requested_model.as_deref(), &config.model_map);

    // Redacted, like every other handler: callers reach this route with their
    // own `authorization` attached and this line is mirrored to proxy.log.
    let incoming = crate::util::format_headers(&headers);

    let started = std::time::Instant::now();
    gui_logs
        .push(
            "INFO",
            format!(
                "POST /v1/images/generations headers: {} model={} n={} size={} identity={}",
                incoming,
                model,
                request.n.unwrap_or(1),
                request.size.as_deref().unwrap_or(super::request::DEFAULT_SIZE),
                identity.label()
            ),
        )
        .await;

    // Auth headers are no longer built here: `rotate::generate_many` picks an
    // identity per attempt (so a rate-limited account can be stepped over) and
    // reuses the same `build_apply_auth` helper for each. Resolving an identity
    // above is still what lets this handler answer the actionable 401 before any
    // upstream call, and name the account in the request log.

    let (result, trace) = super::rotate::generate_many(
        &client, &config, &pool, &gui_logs, &request, &model,
    )
    .await;
    let elapsed = started.elapsed();
    let duration_ms = elapsed.as_millis() as i64;

    // Log the row for both outcomes *before* returning: a failed image call
    // still consumed an upstream round trip and may have burned credits, and a
    // row that only appears on success would hide exactly the failures an
    // operator needs to see. `record_stats_row` warns once if the writer died,
    // rather than silently freezing the panel (same contract as the chat path).
    record_media_row(
        &stats,
        &headers,
        MediaRow {
            route: "/v1/images/generations",
            model: &model,
            client_model: requested_model.as_deref(),
            duration_ms,
            status: match &result {
                Ok(_) => 200,
                Err(error) => error_status_code(error),
            },
            error: match &result {
                Ok(_) => None,
                Err(error) => Some(error.to_string()),
            },
        },
    )
    .await;

    match result {
        Ok(response) => {
            log_success(&gui_logs, "/v1/images/generations", &response, elapsed).await;
            Ok(Json(response).into_response())
        }
        Err(error) => {
            // The credential cooldown already happened inside the rotation loop,
            // on the account that actually failed — repeating it here would cool
            // whatever identity this handler happened to resolve, which is not
            // necessarily the one that was rejected.
            log_rotation(&gui_logs, "/v1/images/generations", &trace).await;
            gui_logs
                .push("ERROR", format!("POST /v1/images/generations failed: {}", error))
                .await;
            Err(error)
        }
    }
}

/// Rate-limit test, exposed for the video module.
///
/// Same predicate as the chat/image paths: a quota signal cools the credential,
/// a plain 400 does not.
pub(crate) fn is_rate_limited_public(error: &crate::error::ProxyError) -> bool {
    super::rotate::is_rate_limited(error)
}

/// Log how many accounts an image call had to walk past.
///
/// Only emitted when rotation actually happened: a normal single-account call
/// says nothing here, so the line's presence is itself the signal that something
/// was rate limited.
async fn log_rotation(logs: &Arc<LogBuffer>, route: &str, trace: &super::rotate::RotationTrace) {
    if trace.switched.is_empty() {
        return;
    }
    logs.push(
        "WARN",
        format!(
            "POST {} tried {} account(s) after rate limits: {}{}",
            route,
            trace.attempts,
            trace.switched.join(" -> "),
            if trace.exhausted {
                " (pool exhausted)"
            } else {
                ""
            }
        ),
    )
    .await;
}

async fn log_success(
    logs: &Arc<LogBuffer>,
    route: &str,
    response: &ImageGenerationResponse,
    elapsed: Duration,
) {
    let credits = response
        .credits
        .map(|c| format!("{:.2}", c))
        .unwrap_or_else(|| "n/a".to_string());
    logs.push(
        "INFO",
        format!(
            "POST {} ok images={} credits={} in {:.1}s",
            route,
            response.data.len(),
            credits,
            elapsed.as_secs_f64()
        ),
    )
    .await;
}

/// Extensions the image route needs.
///
/// A dedicated state struct rather than `Extension`s one-by-one: this handler
/// is *not* part of the chat pipeline and must not grow a dependency on any of
/// that path's extractors.
#[derive(Clone)]
pub struct ImageRouteState {
    pub config: Arc<Config>,
    pub client: reqwest::Client,
    pub logs: Arc<LogBuffer>,
    pub pool: crate::session_pool::SharedCredentialPool,
    pub service: Arc<crate::service::ServiceController>,
    /// Request log / usage statistics writer.
    ///
    /// An image call burns real credits, so it must appear in the same
    /// 请求日志 and 用量统计 tables as every chat call — an endpoint that spends
    /// money without leaving a row makes the dashboard quietly wrong rather
    /// than merely incomplete.
    pub stats: Arc<crate::stats::StatsDb>,
}

#[cfg(test)]
mod tests {
    // The rate-limit / rotation predicates now live in [`super::rotate`] and are
    // tested there, next to the code that acts on them: a test that only proves
    // `is_rate_limited(429)` without checking that a *400 is not cooled* would
    // pass even if every account were sidelined on a bad prompt.
    use super::*;

    #[test]
    fn no_credential_message_names_both_ways_to_fix_it() {
        // The 401 body is the only thing a caller sees, so it must say what to
        // do rather than just that something is missing.
        assert!(NO_CREDENTIAL_MESSAGE.contains("login state"));
        assert!(NO_CREDENTIAL_MESSAGE.contains("UPSTREAM_API_KEY"));
    }
}

/// Map a failure to the HTTP status the client will actually receive.
///
/// The stats table stores what the client saw, so this must agree with
/// [`crate::error::ProxyError`]'s rendering — a row claiming 200 while the
/// caller got a 502 is the kind of drift that makes the log untrustworthy.
pub(crate) fn error_status_code(error: &crate::error::ProxyError) -> u16 {
    match error {
        crate::error::ProxyError::UpstreamRejected { status, .. } => *status,
        crate::error::ProxyError::Rejected { status, .. } => *status,
        crate::error::ProxyError::Upstream(_) => 502,
        crate::error::ProxyError::Config(_) => 500,
        _ => 500,
    }
}

/// Write one `request_logs` row for an image call.
///
/// An image is not a token-priced call, so the token columns stay zero rather
/// than being filled with the vendor's `input_tokens`/`output_tokens` — those
/// count image-generation credits internally and mixing them into chat token
/// totals would inflate every 用量统计 figure that sums those columns. The
/// credit cost itself is surfaced in the response body and the log line; the
/// stats table's job here is presence, timing and outcome.
/// One media call's stats row.
///
/// A struct rather than eight positional arguments: with that many, two adjacent
/// `&str`s (route/model) are trivially swappable at a call site and nothing would
/// catch it.
pub(crate) struct MediaRow<'a> {
    pub route: &'a str,
    pub model: &'a str,
    pub client_model: Option<&'a str>,
    pub duration_ms: i64,
    pub status: u16,
    pub error: Option<String>,
}

pub(crate) async fn record_media_row(
    stats: &Arc<crate::stats::StatsDb>,
    headers: &HeaderMap,
    row: MediaRow<'_>,
) {
    use crate::stats::{RequestOutcome, TokenRecord, UpstreamTiming};

    let MediaRow {
        route,
        model,
        client_model,
        duration_ms,
        status,
        error,
    } = row;
    let session = crate::proxy::resolve_session(headers, None);
    let tokens = TokenRecord {
        input: 0,
        cache_read: 0,
        cache_write: 0,
        output: 0,
    };
    let error_ref = error.as_deref();

    crate::proxy::record_stats_row(
        stats,
        RequestOutcome {
            model,
            client_model: client_model.unwrap_or(model),
            route,
            tokens: &tokens,
            duration_ms,
            timing: UpstreamTiming::default(),
            streamed: false,
            status,
            error: error_ref,
            session_id: &session.session_id,
            parent_session_id: &session.parent_session_id,
            client: session.client.tag(),
            override_key: "",
            override_model: "",
            override_reason: "",
        },
    );
}

/// Record a request rejected before any upstream call, then return its error.
///
/// Mirrors the chat path's "rejected requests are logged too" rule. A row with
/// zero tokens and a 4xx status is what lets an operator answer "why did image
/// generation stop working" — the answer is usually in the `error` column here,
/// not in a forwarding failure.
async fn reject_early(
    stats: &Arc<crate::stats::StatsDb>,
    headers: &HeaderMap,
    route: &str,
    status: u16,
    message: &str,
) -> ProxyResult<Response> {
    record_media_row(
        stats,
        headers,
        MediaRow {
            route,
            model: "",
            client_model: None,
            duration_ms: 0,
            status,
            error: Some(message.to_string()),
        },
    )
    .await;

    let error_type = match status {
        401 => "authentication_error",
        _ => "invalid_request_error",
    };
    Ok((
        axum::http::StatusCode::from_u16(status)
            .unwrap_or(axum::http::StatusCode::BAD_REQUEST),
        Json(serde_json::json!({
            "error": {
                "type": error_type,
                "message": message,
            }
        })),
    )
        .into_response())
}

/// axum handler for `POST /v1/images/edits`.
///
/// Deliberately a sibling of the generation handler rather than a flag on it:
/// the two differ in what a request *means* (source images are mandatory here),
/// and folding them together would make the validation read as a pile of
/// conditionals. Everything else — identity, pool cooldown, stats, origin
/// failover — is shared by calling the same helpers.
pub async fn images_edits_handler(
    Extension(state): Extension<ImageRouteState>,
    headers: HeaderMap,
    body: Bytes,
) -> ProxyResult<Response> {
    let config = state.config.clone();
    let client = state.client.clone();
    let gui_logs = state.logs.clone();
    let pool = state.pool.clone();
    let stats = state.stats.clone();

    if !state.service.is_running() {
        return Ok(crate::service::service_unavailable_response());
    }

    let request: super::request::ImageEditRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            let message = format!("invalid JSON body: {}", error);
            gui_logs
                .push("WARN", format!("POST /v1/images/edits {}", message))
                .await;
            return reject_early(&stats, &headers, "/v1/images/edits", 400, &message).await;
        }
    };

    if request.prompt.trim().is_empty() {
        return reject_early(&stats, &headers, "/v1/images/edits", 400, "`prompt` must not be empty").await;
    }
    if request.prompt.chars().count() > MAX_PROMPT_CHARS {
        let message = format!(
            "`prompt` is {} characters; the limit is {}",
            request.prompt.chars().count(),
            MAX_PROMPT_CHARS
        );
        return reject_early(&stats, &headers, "/v1/images/edits", 400, &message).await;
    }

    // An edit with no source image is not an edit. Rejecting here is the
    // difference between "your request is wrong" and an opaque upstream 400.
    let source_images = request
        .image
        .clone()
        .map(|input| input.into_vec())
        .unwrap_or_default()
        .into_iter()
        .filter(|item| !item.trim().is_empty())
        .collect::<Vec<_>>();
    if source_images.is_empty() {
        return reject_early(
            &stats,
            &headers,
            "/v1/images/edits",
            400,
            "`image` is required for an edit: pass a data URL, an HTTP(S) URL, or raw base64",
        )
        .await;
    }
    if source_images.len() > MAX_EDIT_IMAGE_COUNT {
        let message = format!(
            "{} source images supplied; the vendor accepts at most {}",
            source_images.len(),
            MAX_EDIT_IMAGE_COUNT
        );
        return reject_early(&stats, &headers, "/v1/images/edits", 400, &message).await;
    }

    // Same `n` guard as generation: the vendor ignores the field, so an
    // unchecked one would be billed and not delivered.
    if let Some(n) = request.n {
        if n > super::rotate::MAX_IMAGES_PER_REQUEST {
            let message = format!(
                "`n` is {}; this gateway serves at most {} images per request \
                 (send several requests concurrently for more)",
                n,
                super::rotate::MAX_IMAGES_PER_REQUEST
            );
            gui_logs
                .push("WARN", format!("POST /v1/images/edits rejected: {}", message))
                .await;
            return reject_early(&stats, &headers, "/v1/images/edits", 400, &message).await;
        }
    }

    // Normalise every source image into the one transport the vendor accepts.
    //
    // This is not cosmetic: the vendor does NOT fetch `http(s)` URLs. Measured
    // live on 2026-11-30 with the same image — `data:image/png;base64,…` returns
    // 200, the identical bytes behind a reachable public URL return
    // `400 {code:10000, msg:"Create image failed with error: invoke model error"}`.
    // Forwarding the URL untouched therefore turned a valid request into an
    // error whose message names neither the field nor the reason.
    //
    // Each entry is downloaded/decoded here, under the SSRF guards in
    // [`super::input`], and the request is rebuilt from data URLs only.
    let mut normalized = Vec::with_capacity(source_images.len());
    for entry in &source_images {
        match super::input::normalize_image_input(&client, entry).await {
            Ok(image) => {
                tracing::debug!(
                    "source image normalised (source={}) {} chars -> {} chars",
                    image.source.label(),
                    entry.chars().count(),
                    image.data_url.chars().count()
                );
                normalized.push(image.data_url);
            }
            Err(error) => {
                // A bad source image is this request's own fault: report it as
                // a 400 with the reason, not as an upstream failure.
                let message = format!("source image #{}: {}", normalized.len() + 1, error);
                gui_logs
                    .push("WARN", format!("POST /v1/images/edits {}", message))
                    .await;
                return reject_early(&stats, &headers, "/v1/images/edits", 400, &message).await;
            }
        }
    }
    let source_images = normalized;

    let identity = resolve_image_identity(&config, &pool).await;
    if matches!(identity, ImageIdentity::None) {
        return reject_early(&stats, &headers, "/v1/images/edits", 401, NO_CREDENTIAL_MESSAGE).await;
    }

    // Editing uses the image-to-image model family; the client may still pin one.
    let requested_model = request.model.clone();
    let model = match requested_model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        Some(name) => config
            .model_map
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.to_string()),
        None => super::model::FALLBACK_IMAGE_TO_IMAGE_MODEL.to_string(),
    };

    let started = std::time::Instant::now();
    gui_logs
        .push(
            "INFO",
            format!(
                "POST /v1/images/edits model={} images={} size={} identity={}",
                model,
                source_images.len(),
                request.size.as_deref().unwrap_or(super::request::DEFAULT_SIZE),
                identity.label()
            ),
        )
        .await;

    // Auth is applied per attempt inside the rotation loop, which reuses the same
    // `build_apply_auth` helper; resolving an identity here is what answers the
    // actionable 401 before any upstream call.

    // Restore the normalised image list so every accepted spelling reaches the
    // vendor in one shape.
    let mut request = request;
    if request.image.is_some() {
        request.image = Some(super::request::ImageInput::Many(source_images.clone()));
    }

    let (result, trace) = super::rotate::edit_many(
        &client, &config, &pool, &gui_logs, &request, &model,
    )
    .await;
    let elapsed = started.elapsed();
    let duration_ms = elapsed.as_millis() as i64;

    record_media_row(
        &stats,
        &headers,
        MediaRow {
            route: "/v1/images/edits",
            model: &model,
            client_model: requested_model.as_deref(),
            duration_ms,
            status: match &result {
                Ok(_) => 200,
                Err(error) => error_status_code(error),
            },
            error: match &result {
                Ok(_) => None,
                Err(error) => Some(error.to_string()),
            },
        },
    )
    .await;

    match result {
        Ok(response) => {
            log_success(&gui_logs, "/v1/images/edits", &response, elapsed).await;
            Ok(Json(response).into_response())
        }
        Err(error) => {
            // The cooldown already happened inside the rotation loop, on the
            // account that actually failed.
            log_rotation(&gui_logs, "/v1/images/edits", &trace).await;
            gui_logs
                .push("ERROR", format!("POST /v1/images/edits failed: {}", error))
                .await;
            Err(error)
        }
    }
}

/// Largest number of source images the vendor edit route documents.
const MAX_EDIT_IMAGE_COUNT: usize = 3;

/// Shared message for the "no credential anywhere" case.
pub(crate) const NO_CREDENTIAL_MESSAGE: &str =
    "no upstream credential available: import a WorkBuddy login state or set UPSTREAM_API_KEY";

/// Resolve the identity that serves an image-family request.
///
/// Pool first (image calls burn the same wallet as chat), then the static key.
/// The pool is keyed by session and an image has no session, so this uses the
/// default credential — `pick("")` is exactly what `/v1/credits` does for the
/// same reason.
pub(crate) async fn resolve_image_identity(
    config: &Config,
    pool: &crate::session_pool::SharedCredentialPool,
) -> ImageIdentity {
    if config.credential_pool_enabled && pool.is_enabled().await {
        if let Some(credential) = pool.pick("").await {
            return ImageIdentity::Credential(credential);
        }
    }
    match config.api_key.clone() {
        Some(key) => ImageIdentity::StaticKey(key),
        None => ImageIdentity::None,
    }
}

/// Build the auth-header closure both image handlers pass upstream.
///
/// One helper so generation and editing cannot drift on identity rules — the
/// failure mode there is a 401 that looks like a broken token.
pub(crate) fn build_apply_auth(
    config: &Config,
    identity: &ImageIdentity,
) -> impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder + use<> {
    let (api_key, credential): (Option<String>, Option<_>) = match identity {
        ImageIdentity::Credential(credential) => {
            (Some(credential.bearer().to_string()), Some(credential.clone()))
        }
        ImageIdentity::StaticKey(key) => (Some(key.clone()), None),
        ImageIdentity::None => (None, None),
    };
    let config = config.clone();
    move |req: reqwest::RequestBuilder| {
        crate::proxy::apply_upstream_auth(req, &config, &api_key, credential.as_ref())
    }
}
