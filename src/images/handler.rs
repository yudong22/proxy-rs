//! The `POST /v1/images/generations` handler.

use super::request::{ImageGenerationRequest, ImageGenerationResponse};
use super::upstream::generate;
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
enum ImageIdentity {
    Credential(crate::workbuddy_auth::WorkBuddyCredential),
    StaticKey(String),
    None,
}

impl ImageIdentity {
    fn label(&self) -> String {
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
            return reject_early(&stats, &headers, 400, &message).await;
        }
    };

    if request.prompt.trim().is_empty() {
        gui_logs
            .push(
                "WARN",
                "POST /v1/images/generations rejected: empty prompt".to_string(),
            )
            .await;
        return reject_early(&stats, &headers, 400, "`prompt` must not be empty").await;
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
        return reject_early(&stats, &headers, 400, &message).await;
    }

    // Resolve identity: pool first (image calls burn the same wallet as chat),
    // then the static key. The pool is keyed by session; an image has no
    // session, so it uses the default credential — `pick("")` is exactly what
    // `/v1/credits` does for the same reason.
    let identity = if config.credential_pool_enabled && pool.is_enabled().await {
        match pool.pick("").await {
            Some(credential) => ImageIdentity::Credential(credential),
            None => match config.api_key.clone() {
                Some(key) => ImageIdentity::StaticKey(key),
                None => ImageIdentity::None,
            },
        }
    } else {
        match config.api_key.clone() {
            Some(key) => ImageIdentity::StaticKey(key),
            None => ImageIdentity::None,
        }
    };

    if matches!(identity, ImageIdentity::None) {
        return reject_early(
            &stats,
            &headers,
            401,
            "no upstream credential available: import a WorkBuddy login state or set UPSTREAM_API_KEY",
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

    // Auth headers are built with the same function the chat routes use, so an
    // image request cannot drift away from the chat identity rules.
    let (api_key, credential): (Option<String>, Option<_>) = match &identity {
        ImageIdentity::Credential(credential) => {
            (Some(credential.bearer().to_string()), Some(credential.clone()))
        }
        ImageIdentity::StaticKey(key) => (Some(key.clone()), None),
        ImageIdentity::None => (None, None),
    };
    let config_for_auth = config.clone();
    let apply_auth = move |req: reqwest::RequestBuilder| {
        crate::proxy::apply_upstream_auth(
            req,
            &config_for_auth,
            &api_key,
            credential.as_ref(),
        )
    };

    let result = generate(&client, &config, &request, &model, apply_auth).await;
    let elapsed = started.elapsed();
    let duration_ms = elapsed.as_millis() as i64;

    // Log the row for both outcomes *before* returning: a failed image call
    // still consumed an upstream round trip and may have burned credits, and a
    // row that only appears on success would hide exactly the failures an
    // operator needs to see. `record_stats_row` warns once if the writer died,
    // rather than silently freezing the panel (same contract as the chat path).
    record_image_row(
        &stats,
        &headers,
        &model,
        requested_model.as_deref(),
        duration_ms,
        match &result {
            Ok(_) => 200,
            Err(error) => error_status_code(error),
        },
        match &result {
            Ok(_) => None,
            Err(error) => Some(error.to_string()),
        },
    )
    .await;

    match result {
        Ok(response) => {
            log_success(&gui_logs, &response, elapsed).await;
            Ok(Json(response).into_response())
        }
        Err(error) => {
            // An image call that failed on a rate limit must cool the credential
            // down, otherwise the next chat request keeps retrying it. Only the
            // pool-managed credential has a cooldown to mark.
            if let ImageIdentity::Credential(credential) = &identity {
                if is_rate_limited(&error) {
                    pool.mark_limited(&credential.id, cooldown_ms()).await;
                }
            }
            gui_logs
                .push("ERROR", format!("POST /v1/images/generations failed: {}", error))
                .await;
            Err(error)
        }
    }
}

/// Whether a failure should cool the credential down.
///
/// Only rate-limit / quota shapes qualify: a 400 (bad prompt) says nothing about
/// the account, and cooling it down would strand a healthy identity.
fn is_rate_limited(error: &crate::error::ProxyError) -> bool {
    let text = error.to_string();
    text.contains("429")
        || text.contains("402")
        || text.contains("quota")
        || text.contains("14401")
        || text.contains("rate limit")
}

/// Cooldown applied after a rate limit, matching the chat path's default.
fn cooldown_ms() -> i64 {
    Duration::from_secs(60).as_millis() as i64
}

async fn log_success(
    logs: &Arc<LogBuffer>,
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
            "POST /v1/images/generations ok images={} credits={} in {:.1}s",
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
    use super::*;

    #[test]
    fn rate_limit_detection_ignores_plain_400() {
        let bad_request = crate::error::ProxyError::UpstreamRejected {
            status: 400,
            body: "{}".to_string(),
            message: "bad prompt".to_string(),
        };
        assert!(!is_rate_limited(&bad_request));
    }

    #[test]
    fn rate_limit_detection_catches_429_and_quota() {
        for text in ["upstream returned 429", "quota exhausted", "rate limit hit"] {
            let error = crate::error::ProxyError::Upstream(text.to_string());
            assert!(is_rate_limited(&error), "{}", text);
        }
    }
}

/// Map a failure to the HTTP status the client will actually receive.
///
/// The stats table stores what the client saw, so this must agree with
/// [`crate::error::ProxyError`]'s rendering — a row claiming 200 while the
/// caller got a 502 is the kind of drift that makes the log untrustworthy.
fn error_status_code(error: &crate::error::ProxyError) -> u16 {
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
async fn record_image_row(
    stats: &Arc<crate::stats::StatsDb>,
    headers: &HeaderMap,
    model: &str,
    client_model: Option<&str>,
    duration_ms: i64,
    status: u16,
    error: Option<String>,
) {
    use crate::stats::{RequestOutcome, TokenRecord, UpstreamTiming};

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
            route: "/v1/images/generations",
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
    status: u16,
    message: &str,
) -> ProxyResult<Response> {
    record_image_row(stats, headers, "", None, 0, status, Some(message.to_string())).await;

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
