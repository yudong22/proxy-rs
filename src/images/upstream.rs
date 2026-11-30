//! The outbound generation call: origin failover and vendor-envelope decoding.

use super::request::{GeneratedImage, ImageGenerationRequest};
use super::ImageGenerationResponse;
use crate::config::{Config, ModelsFlavor};
use crate::error::{ProxyError, ProxyResult};
use std::time::Duration;

/// Origins that serve `/v2/images/generations`.
///
/// Ordered by the client's own preference. `www.codebuddy.cn` is primary, the
/// other two answered identically when probed, and having them here is what
/// keeps an image request alive through one origin's outage. WorkBuddy is not
/// the only flavor this module could serve, but it is the only one whose image
/// route has been verified; other flavors must set
/// [`crate::config::Config::image_endpoint`].
const WORKBUDDY_IMAGE_ORIGINS: &[&str] =
    &["https://www.codebuddy.cn", "https://copilot.tencent.com"];

/// Path appended to the resolved origin for text-to-image.
const IMAGE_PATH: &str = "/v2/images/generations";

/// Path appended to the resolved origin for image editing.
const IMAGE_EDIT_PATH: &str = "/v2/images/edits";

/// Generous but finite: one 1024x1024 image measured 9.6s, and the vendor
/// queues under load. A caller that wants out sooner aborts the request.
const IMAGE_TIMEOUT: Duration = Duration::from_secs(180);

/// Where this request should be sent, in order.
///
/// An explicit [`Config::image_endpoint`] always wins (and is used alone — an
/// operator who configured an endpoint does not want the vendor's origins
/// silently appended). Otherwise the WorkBuddy flavor gets its origins; any
/// other flavor has nowhere to go, which is reported as a configuration error
/// instead of a confusing 502.
pub(crate) fn image_origins(config: &Config) -> ProxyResult<Vec<String>> {
    let explicit = config
        .image_endpoint
        .as_ref()
        .map(|e| e.trim().trim_end_matches('/').to_string())
        .filter(|e| !e.is_empty());
    if let Some(endpoint) = explicit {
        return Ok(vec![endpoint]);
    }
    if config.models_flavor == ModelsFlavor::WorkBuddyConfig {
        return Ok(WORKBUDDY_IMAGE_ORIGINS.iter().map(|s| s.to_string()).collect());
    }
    Err(ProxyError::Config(
        "no image endpoint configured (set IMAGE_API_ENDPOINT, or use the WorkBuddy flavor)".to_string(),
    ))
}

/// Decode the vendor envelope into the OpenAI-shaped response.
///
/// The wire shape is `{code, msg, data:{created, data:[{url|b64_json}], usage:{credit}}}`.
/// A non-zero `code` is a *successful HTTP* call that failed at the service
/// level, which is why this returns `Err` on it rather than only checking the
/// status code.
///
/// `request_id` is included in the error because the vendor's support flow keys
/// entirely off it, and it is the only handle a caller otherwise has.
pub(crate) fn decode_vendor_response(
    value: &serde_json::Value,
    model: &str,
) -> ProxyResult<ImageGenerationResponse> {
    let code = value.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
    if code != 0 {
        let msg = value
            .get("msg")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error");
        let request_id = value
            .get("requestId")
            .and_then(|r| r.as_str())
            .unwrap_or("");
        return Err(ProxyError::Upstream(format!(
            "image upstream error: code={} msg={} (requestId: {})",
            code,
            msg,
            if request_id.is_empty() {
                "none"
            } else {
                request_id
            }
        )));
    }

    let data = value.get("data").ok_or_else(|| {
        ProxyError::Upstream("image upstream returned no `data` object".to_string())
    })?;

    let items = data
        .get("data")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return Err(ProxyError::Upstream(
            "image upstream returned an empty image list".to_string(),
        ));
    }

    let mut images = Vec::with_capacity(items.len());
    for item in &items {
        let url = item
            .get("url")
            .and_then(|u| u.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
        let b64_json = item
            .get("b64_json")
            .or_else(|| item.get("b64Json"))
            .and_then(|b| b.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());
        let revised_prompt = item
            .get("revised_prompt")
            .and_then(|p| p.as_str())
            .map(|s| s.to_string());
        // An entry with neither transport is not an image; skipping it is
        // honest, whereas emitting an empty object makes a client render a
        // broken image with no explanation.
        if url.is_none() && b64_json.is_none() {
            continue;
        }
        images.push(GeneratedImage {
            url,
            b64_json,
            revised_prompt,
        });
    }
    if images.is_empty() {
        return Err(ProxyError::Upstream(
            "image upstream returned no usable image (no url and no b64_json)".to_string(),
        ));
    }

    let credits = data
        .get("usage")
        .and_then(|u| u.get("credit"))
        .and_then(|c| c.as_f64())
        .filter(|c| c.is_finite() && *c >= 0.0);
    let created = data
        .get("created")
        .and_then(|c| c.as_i64())
        .unwrap_or_else(chrono_free_now_secs);

    Ok(ImageGenerationResponse {
        created,
        data: images,
        model: Some(model.to_string()),
        credits,
    })
}

/// Epoch seconds without pulling in a clock abstraction for one call site.
fn chrono_free_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Outcome of one attempt against one origin.
enum Attempt {
    /// A decoded image response — the call succeeded.
    Done(ImageGenerationResponse),
    /// The origin is down or broken; try the next one.
    Retriable(String),
    /// The request itself was refused; trying another origin cannot help.
    Fatal(ProxyError),
}

/// Run the generation, failing over across origins on transport/5xx failures.
///
/// The caller has already applied authentication headers, so this function owns
/// only the body, the timeout and the failover decision.
pub(crate) async fn generate(
    client: &reqwest::Client,
    config: &Config,
    request: &ImageGenerationRequest,
    model: &str,
    apply_auth: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> ProxyResult<ImageGenerationResponse> {
    let origins = image_origins(config)?;
    let body = request.for_model(model);
    let mut last_error = String::from("all image origins failed");

    for origin in origins {
        let url = format!("{}{}", origin, IMAGE_PATH);
        tracing::debug!("POST {} (image)", url);

        let req = client
            .post(&url)
            .timeout(IMAGE_TIMEOUT)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(&body);
        let req = apply_auth(req);

        match attempt(req, model).await {
            Attempt::Done(response) => return Ok(response),
            Attempt::Fatal(error) => return Err(error),
            Attempt::Retriable(error) => {
                tracing::warn!("image origin {} failed: {}", url, error);
                last_error = format!("{}: {}", url, error);
            }
        }
    }

    Err(ProxyError::Upstream(last_error))
}

/// One origin's request, classified.
async fn attempt(
    req: reqwest::RequestBuilder,
    model: &str,
) -> Attempt {
    let response = match req.send().await {
        Ok(response) => response,
        Err(error) => {
            // Connection-level failure: the origin is unreachable.
            return Attempt::Retriable(format!("request failed: {}", error));
        }
    };

    let status = response.status();
    let body = response.text().await.unwrap_or_default();

    if status.is_server_error() {
        // 5xx is the gateway's problem; another origin may serve it.
        return Attempt::Retriable(format!(
            "upstream returned {}: {}",
            status,
            crate::util::truncate(&body, 400)
        ));
    }
    if !status.is_success() {
        // 4xx is this request's own fault: relay the status and body untouched
        // so the caller can act on it (bad model, bad size, refused content).
        return Attempt::Fatal(ProxyError::UpstreamRejected {
            status: status.as_u16(),
            body: body.clone(),
            message: format!(
                "image upstream rejected the request ({}) {}",
                status,
                crate::util::truncate(&body, 400)
            ),
        });
    }

    let value: serde_json::Value = match serde_json::from_str(&body) {
        Ok(value) => value,
        Err(error) => {
            return Attempt::Retriable(format!(
                "response was not JSON ({}): {}",
                error,
                crate::util::truncate(&body, 200)
            ))
        }
    };

    match decode_vendor_response(&value, model) {
        Ok(response) => Attempt::Done(response),
        // A service-level error inside a 200 is a refusal of *this* request
        // (bad prompt, missing route config), so it is not retried elsewhere.
        Err(error) => Attempt::Fatal(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope() -> serde_json::Value {
        serde_json::json!({
            "code": 0,
            "msg": "OK",
            "requestId": "abc",
            "data": {
                "created": 1764295319,
                "data": [{ "url": "https://example.com/a.png" }],
                "usage": { "credit": 6.8 }
            }
        })
    }

    #[test]
    fn decodes_url_envelope() {
        let response = decode_vendor_response(&envelope(), "hunyuan-image-alpha").unwrap();
        assert_eq!(response.data.len(), 1);
        assert_eq!(
            response.data[0].url.as_deref(),
            Some("https://example.com/a.png")
        );
        assert_eq!(response.data[0].b64_json, None);
        assert_eq!(response.credits, Some(6.8));
        assert_eq!(response.created, 1764295319);
        assert_eq!(response.model.as_deref(), Some("hunyuan-image-alpha"));
    }

    #[test]
    fn non_zero_code_is_an_error_naming_the_request_id() {
        let payload = serde_json::json!({
            "code": 14401,
            "msg": "route config not found",
            "requestId": "rid-1"
        });
        let error = decode_vendor_response(&payload, "m").unwrap_err();
        let text = error.to_string();
        assert!(text.contains("14401"), "{}", text);
        assert!(text.contains("rid-1"), "{}", text);
    }

    #[test]
    fn empty_image_list_is_an_error() {
        let payload = serde_json::json!({
            "code": 0,
            "data": { "data": [] }
        });
        assert!(decode_vendor_response(&payload, "m").is_err());
    }

    #[test]
    fn entries_without_a_transport_are_skipped() {
        let payload = serde_json::json!({
            "code": 0,
            "data": { "data": [{}, { "url": "https://example.com/b.png" }] }
        });
        let response = decode_vendor_response(&payload, "m").unwrap();
        assert_eq!(response.data.len(), 1);
        assert_eq!(
            response.data[0].url.as_deref(),
            Some("https://example.com/b.png")
        );
    }

    #[test]
    fn no_usable_image_is_an_error() {
        let payload = serde_json::json!({ "code": 0, "data": { "data": [{}] } });
        assert!(decode_vendor_response(&payload, "m").is_err());
    }

    #[test]
    fn explicit_endpoint_is_used_alone() {
        let mut config = Config::default();
        config.image_endpoint = Some("https://images.example.com/".to_string());
        assert_eq!(
            image_origins(&config).unwrap(),
            vec!["https://images.example.com".to_string()]
        );
    }

    #[test]
    fn non_workbuddy_flavor_without_endpoint_errors() {
        let config = Config::default();
        assert!(image_origins(&config).is_err());
    }
}

/// Run an image edit, failing over across origins on transport/5xx failures.
///
/// Shares [`attempt`] with generation, so the two routes cannot disagree on what
/// counts as retriable, how a vendor envelope is decoded, or which status is
/// relayed. Only the path and the request body differ.
pub(crate) async fn edit(
    client: &reqwest::Client,
    config: &Config,
    request: &super::request::ImageEditRequest,
    model: &str,
    apply_auth: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> ProxyResult<ImageGenerationResponse> {
    let origins = image_origins(config)?;
    let body = request.for_model(model);
    let mut last_error = String::from("all image origins failed");

    for origin in origins {
        let url = format!("{}{}", origin, IMAGE_EDIT_PATH);
        tracing::debug!("POST {} (image edit)", url);

        let req = client
            .post(&url)
            .timeout(IMAGE_TIMEOUT)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(&body);
        let req = apply_auth(req);

        match attempt(req, model).await {
            Attempt::Done(response) => return Ok(response),
            Attempt::Fatal(error) => return Err(error),
            Attempt::Retriable(error) => {
                tracing::warn!("image edit origin {} failed: {}", url, error);
                last_error = format!("{}: {}", url, error);
            }
        }
    }

    Err(ProxyError::Upstream(last_error))
}
