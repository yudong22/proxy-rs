//! The video handlers: submit a task, poll a task.

use super::request::{
    VideoGenerationRequest, DEFAULT_IMAGE_TO_VIDEO_MODEL, DEFAULT_TEXT_TO_VIDEO_MODEL,
};
use super::upstream;
use crate::error::ProxyResult;
use crate::images::{ImageIdentity, ImageRouteState};
use axum::{
    body::Bytes,
    extract::Path,
    http::HeaderMap,
    response::{IntoResponse, Response},
    Extension, Json,
};
use std::sync::Arc;

/// `POST /v1/videos/generations` — submit a text-to-video task.
pub async fn video_generations_handler(
    Extension(state): Extension<ImageRouteState>,
    headers: HeaderMap,
    body: Bytes,
) -> ProxyResult<Response> {
    submit_handler(state, headers, body, false).await
}

/// `POST /v1/videos/image-to-video` — submit an image-driven task.
///
/// A separate path rather than a flag on the body: the distinction is the
/// caller's intent, and a dedicated URL is what lets a client (or a skill) pick
/// the capability without constructing a valid image field first. Both routes
/// share one implementation, so they cannot diverge.
pub async fn video_image_to_video_handler(
    Extension(state): Extension<ImageRouteState>,
    headers: HeaderMap,
    body: Bytes,
) -> ProxyResult<Response> {
    submit_handler(state, headers, body, true).await
}

/// `GET /v1/videos/generations/:id` — poll a submitted task once.
pub async fn video_task_handler(
    Extension(state): Extension<ImageRouteState>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> ProxyResult<Response> {
    let config = state.config.clone();
    let client = state.client.clone();
    let gui_logs = state.logs.clone();
    let pool = state.pool.clone();
    let stats = state.stats.clone();

    if !state.service.is_running() {
        return Ok(crate::service::service_unavailable_response());
    }

    let identity = crate::images::resolve_image_identity(&config, &pool).await;
    if matches!(identity, ImageIdentity::None) {
        return Ok(unauthorized());
    }
    let apply_auth = crate::images::build_apply_auth(&config, &identity);

    let started = std::time::Instant::now();
    let result = upstream::poll(&client, &config, &task_id, apply_auth).await;
    let duration_ms = started.elapsed().as_millis() as i64;

    // Poll rows are recorded, but only the interesting transitions are: a
    // caller polling every 5 s for ~110 s issues ~20 requests, and one success
    // row per poll would push every other request off the dashboard's first
    // page while saying nothing new. Terminal states (`completed`, `failed`) and
    // failures are what an operator actually looks for; an intermediate poll
    // that merely moved `queued` → `in_progress` is not news.
    let worth_recording = match &result {
        Ok(task) => task.status == "completed" || task.status == "failed",
        Err(_) => true,
    };
    if worth_recording {
        crate::images::record_media_row(
            &stats,
            &headers,
            crate::images::MediaRow {
                route: "/v1/videos/generations/:id",
                model: "",
                client_model: None,
                duration_ms,
                status: match &result {
                    Ok(_) => 200,
                    Err(error) => crate::images::error_status_code(error),
                },
                error: match &result {
                    Ok(_) => None,
                    Err(error) => Some(error.to_string()),
                },
            },
        )
        .await;
    }

    match result {
        Ok(task) => {
            if task.status == "completed" {
                gui_logs
                    .push(
                        "INFO",
                        format!(
                            "GET /v1/videos/generations/{} completed videos={} credits={}",
                            task_id,
                            task.data.len(),
                            task.credits
                                .map(|c| format!("{:.0}", c))
                                .unwrap_or_else(|| "n/a".to_string())
                        ),
                    )
                    .await;
            }
            Ok(Json(task).into_response())
        }
        Err(error) => {
            gui_logs
                .push(
                    "ERROR",
                    format!("GET /v1/videos/generations/{} failed: {}", task_id, error),
                )
                .await;
            Err(error)
        }
    }
}

/// Shared submit path for both video entry points.
async fn submit_handler(
    state: ImageRouteState,
    headers: HeaderMap,
    body: Bytes,
    image_driven_route: bool,
) -> ProxyResult<Response> {
    let route = if image_driven_route {
        "/v1/videos/image-to-video"
    } else {
        "/v1/videos/generations"
    };

    let config = state.config.clone();
    let client = state.client.clone();
    let gui_logs = state.logs.clone();
    let pool = state.pool.clone();
    let stats = state.stats.clone();

    if !state.service.is_running() {
        return Ok(crate::service::service_unavailable_response());
    }

    let request: VideoGenerationRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return reject(&stats, &headers, route, 400, &format!("invalid JSON body: {}", error))
                .await
        }
    };

    // A video must be driven by *something*. Text-to-video needs a prompt;
    // image-to-video needs visual material, and may omit the prompt entirely.
    if image_driven_route && !request.is_image_driven() {
        return reject(
            &stats,
            &headers,
            route,
            400,
            "image-to-video requires `image`, `last_image`, or reference material",
        )
        .await;
    }
    if !image_driven_route && request.prompt.as_deref().unwrap_or("").trim().is_empty() {
        return reject(&stats, &headers, route, 400, "`prompt` must not be empty").await;
    }

    let identity = crate::images::resolve_image_identity(&config, &pool).await;
    if matches!(identity, ImageIdentity::None) {
        return Ok(unauthorized());
    }
    let apply_auth = crate::images::build_apply_auth(&config, &identity);

    let requested_model = request.model.clone();
    let explicit = requested_model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|name| {
            config
                .model_map
                .get(name)
                .cloned()
                .unwrap_or_else(|| name.to_string())
        });

    let mut catalog = None;
    let model = match explicit {
        Some(name) => name,
        None => {
            // No model pinned: ask the vendor what *it* considers the current
            // default rather than trusting a constant compiled into this binary.
            //
            // That constant is how this proxy would silently rot the moment the
            // vendor promotes a newer model (Kling 4.0 shipped 2026-10-15 while
            // this catalog still lists only v3): a hardcoded default keeps
            // pointing at whatever was current when we released, so an operator
            // would have to upgrade the proxy to follow the vendor's own choice.
            // Reading `defaultVideoModel` makes the vendor the authority, and the
            // compiled constants stay only as the fallback for an unreadable
            // catalog.
            let fetched = upstream::fetch_catalog(&client, &config, "", &apply_auth).await;
            let model = fetched
                .default_model
                .clone()
                .unwrap_or_else(|| default_video_model(image_driven_route || request.is_image_driven()));
            catalog = Some((fetched, model.clone()));
            model
        }
    };

    // Validation reads the *resolved* model's capability block. When the model
    // was pinned by the caller the catalog has not been read yet, so read it now.
    // Exactly one extra catalog read, and only when the model was pinned: the
    // model-less path already read the catalog to discover the vendor default,
    // but that read was keyed on an empty id, so it cannot carry this model's
    // capability block.
    let capability = match catalog {
        Some((fetched, _)) => fetched.capability,
        None => {
            upstream::fetch_catalog(&client, &config, &model, &apply_auth)
                .await
                .capability
        }
    };
    if let Err(reason) = request.validate(capability.as_ref()) {
        return reject(&stats, &headers, route, 400, &reason).await;
    }

    let started = std::time::Instant::now();
    gui_logs
        .push(
            "INFO",
            format!(
                "POST {} model={} mode={} seconds={} identity={}",
                route,
                model,
                if request.is_image_driven() {
                    "image-to-video"
                } else {
                    "text-to-video"
                },
                request
                    .seconds
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "default".to_string()),
                identity.label()
            ),
        )
        .await;

    let result = upstream::submit(&client, &config, &request, &model, apply_auth).await;
    let duration_ms = started.elapsed().as_millis() as i64;

    crate::images::record_media_row(
        &stats,
        &headers,
        crate::images::MediaRow {
            route,
            model: &model,
            client_model: requested_model.as_deref(),
            duration_ms,
            status: match &result {
                Ok(_) => 200,
                Err(error) => crate::images::error_status_code(error),
            },
            error: match &result {
                Ok(_) => None,
                Err(error) => Some(error.to_string()),
            },
        },
    )
    .await;

    match result {
        Ok(task) => {
            gui_logs
                .push(
                    "INFO",
                    format!(
                        "POST {} queued task={} in {:.1}s",
                        route,
                        task.id,
                        started.elapsed().as_secs_f64()
                    ),
                )
                .await;
            Ok(Json(task).into_response())
        }
        Err(error) => {
            if let ImageIdentity::Credential(credential) = &identity {
                if crate::images::is_rate_limited_public(&error) {
                    pool.mark_limited(&credential.id, 60_000).await;
                }
            }
            gui_logs
                .push("ERROR", format!("POST {} failed: {}", route, error))
                .await;
            Err(error)
        }
    }
}

/// Record a rejected submit and return its error.
async fn reject(
    stats: &Arc<crate::stats::StatsDb>,
    headers: &HeaderMap,
    route: &str,
    status: u16,
    message: &str,
) -> ProxyResult<Response> {
    crate::images::record_media_row(
        stats,
        headers,
        crate::images::MediaRow {
            route,
            model: "",
            client_model: None,
            duration_ms: 0,
            status,
            error: Some(message.to_string()),
        },
    )
    .await;
    Ok((
        axum::http::StatusCode::from_u16(status)
            .unwrap_or(axum::http::StatusCode::BAD_REQUEST),
        Json(serde_json::json!({
            "error": {
                "type": if status == 401 { "authentication_error" } else { "invalid_request_error" },
                "message": message,
            }
        })),
    )
        .into_response())
}

fn unauthorized() -> Response {
    (
        axum::http::StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({
            "error": {
                "type": "authentication_error",
                "message": crate::images::NO_CREDENTIAL_MESSAGE,
            }
        })),
    )
        .into_response()
}

/// Validate a request against a capability block without any I/O.
///
/// Exposed for the test module so the rules are pinned without a network.
#[cfg(test)]
pub(crate) fn validate_request(
    request: &VideoGenerationRequest,
    capability: Option<&super::request::VideoCapability>,
) -> Result<(), String> {
    request.validate(capability)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::videos::request::VideoCapability;

    fn minimax() -> VideoCapability {
        VideoCapability {
            resolutions: vec!["768P".into(), "2K".into()],
            default_resolution: Some("768P".into()),
            min_seconds: Some(4),
            max_seconds: Some(15),
            default_seconds: Some(5),
            aspect_ratios: vec!["16:9".into(), "9:16".into(), "adaptive".into()],
            default_aspect_ratio: Some("adaptive".into()),
            max_prompt_length: Some(2000),
            max_reference_images: Some(9),
            max_reference_videos: Some(3),
            max_reference_audios: Some(3),
            audio_mode: Some("always-on".into()),
            supports_first_frame: Some(true),
            supports_first_last_frame: Some(true),
            last_frame_requires_first_frame: Some(true),
        }
    }

    fn base() -> VideoGenerationRequest {
        serde_json::from_str(r#"{"prompt":"a cat"}"#).expect("minimal body parses")
    }

    #[test]
    fn seconds_outside_the_declared_range_is_rejected() {
        let mut req = base();
        req.seconds = Some(3);
        assert!(validate_request(&req, Some(&minimax())).is_err());
        req.seconds = Some(20);
        assert!(validate_request(&req, Some(&minimax())).is_err());
        req.seconds = Some(5);
        assert!(validate_request(&req, Some(&minimax())).is_ok());
    }

    #[test]
    fn unsupported_resolution_names_the_supported_set() {
        let mut req = base();
        req.resolution = Some("1080P".into());
        let error = validate_request(&req, Some(&minimax())).unwrap_err();
        assert!(error.contains("768P"), "{}", error);
    }

    #[test]
    fn always_on_audio_cannot_be_disabled() {
        let mut req = base();
        req.enable_audio = Some(false);
        assert!(validate_request(&req, Some(&minimax())).is_err());
    }

    #[test]
    fn last_frame_without_first_frame_is_rejected() {
        let mut req = base();
        req.last_image = Some("https://example.com/last.png".into());
        let error = validate_request(&req, Some(&minimax())).unwrap_err();
        assert!(error.contains("first frame"), "{}", error);
    }

    #[test]
    fn unknown_capability_does_not_reject() {
        // A model whose capability block could not be read must stay permissive.
        assert!(validate_request(&base(), None).is_ok());
    }

    #[test]
    fn reference_counts_are_enforced() {
        let mut req = base();
        req.reference_images = Some(vec!["x".into(); 10]);
        assert!(validate_request(&req, Some(&minimax())).is_err());
        req.reference_images = Some(vec!["x".into(); 2]);
        assert!(validate_request(&req, Some(&minimax())).is_ok());
    }
}

/// The compiled fallback for a model-less request.
///
/// Only reached when the vendor catalog could not be read: the vendor's own
/// `defaultVideoModel` is the authority otherwise (see the submit handler).
fn default_video_model(image_driven: bool) -> String {
    if image_driven {
        DEFAULT_IMAGE_TO_VIDEO_MODEL.to_string()
    } else {
        DEFAULT_TEXT_TO_VIDEO_MODEL.to_string()
    }
}
