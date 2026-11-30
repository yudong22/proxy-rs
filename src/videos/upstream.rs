//! Outbound video calls: submit a task, poll a task, decode the vendor envelope.

use super::request::{VideoCapability, VideoGenerationRequest, VideoOutput, VideoTask};
use crate::config::{Config, ModelsFlavor};
use crate::error::{ProxyError, ProxyResult};
use std::time::Duration;

/// Origins serving the video routes.
const WORKBUDDY_VIDEO_ORIGINS: &[&str] =
    &["https://www.codebuddy.cn", "https://copilot.tencent.com"];

/// Path appended to the origin to submit a task.
const VIDEO_SUBMIT_PATH: &str = "/v2/videos/generations";

/// Path appended to the origin to poll a task.
const VIDEO_TASK_PATH: &str = "/v2/videos/tasks";

/// Submit is fast (the vendor only queues); polling is a single query.
///
/// Kept short on purpose: the *generation* takes ~96 s, but neither the submit
/// nor a poll should ever take long. A long timeout here would just delay the
/// moment a caller learns the gateway is unreachable.
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_TIMEOUT: Duration = Duration::from_secs(60);

/// Where video requests should be sent, in order.
///
/// Reuses [`Config::image_endpoint`] when set — the vendor serves image and video
/// from the same origin, and an operator who pointed the image route at a
/// specific host means that host for both.
pub(crate) fn video_origins(config: &Config) -> ProxyResult<Vec<String>> {
    if let Some(endpoint) = config
        .image_endpoint
        .as_ref()
        .map(|e| e.trim().trim_end_matches('/').to_string())
        .filter(|e| !e.is_empty())
    {
        return Ok(vec![endpoint]);
    }
    if config.models_flavor == ModelsFlavor::WorkBuddyConfig {
        return Ok(WORKBUDDY_VIDEO_ORIGINS
            .iter()
            .map(|s| s.to_string())
            .collect());
    }
    Err(ProxyError::Config(
        "no video endpoint configured (set IMAGE_API_ENDPOINT, or use the WorkBuddy flavor)"
            .to_string(),
    ))
}

/// The vendor envelope every video route answers with.
fn envelope_error(value: &serde_json::Value) -> Option<ProxyError> {
    let code = value.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
    if code == 0 {
        return None;
    }
    let msg = value
        .get("msg")
        .and_then(|m| m.as_str())
        .unwrap_or("unknown error");
    let request_id = value
        .get("requestId")
        .and_then(|r| r.as_str())
        .unwrap_or("none");
    Some(ProxyError::Upstream(format!(
        "video upstream error: code={} msg={} (requestId: {})",
        code, msg, request_id
    )))
}

/// Submit one video task.
///
/// Returns as soon as the vendor has queued it, which is the whole point: the
/// caller gets a task id in a second rather than holding a connection for a
/// minute and a half.
pub(crate) async fn submit(
    client: &reqwest::Client,
    config: &Config,
    request: &VideoGenerationRequest,
    model: &str,
    apply_auth: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> ProxyResult<VideoTask> {
    let origins = video_origins(config)?;
    let body = request.to_vendor_body(model);
    let mut last_error = String::from("all video origins failed");

    for origin in origins {
        let url = format!("{}{}", origin, VIDEO_SUBMIT_PATH);
        tracing::debug!("POST {} (video submit)", url);

        let req = client
            .post(&url)
            .timeout(SUBMIT_TIMEOUT)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(&body);
        let req = apply_auth(req);

        match send(req).await {
            Ok(value) => {
                if let Some(error) = envelope_error(&value) {
                    return Err(error);
                }
                let data = value.get("data").ok_or_else(|| {
                    ProxyError::Upstream("video submit returned no `data` object".to_string())
                })?;
                let id = data
                    .get("id")
                    .and_then(|i| i.as_str())
                    .ok_or_else(|| {
                        ProxyError::Upstream(
                            "video submit returned no task id — cannot poll it".to_string(),
                        )
                    })?
                    .to_string();
                return Ok(VideoTask {
                    id,
                    status: data
                        .get("status")
                        .and_then(|s| s.as_str())
                        .unwrap_or("queued")
                        .to_string(),
                    data: Vec::new(),
                    created_at: data.get("created_at").and_then(|c| c.as_i64()),
                    completed_at: None,
                    credits: None,
                    size: None,
                    model: Some(model.to_string()),
                });
            }
            Err(Attempt::Retriable(error)) => {
                tracing::warn!("video origin {} failed: {}", url, error);
                last_error = format!("{}: {}", url, error);
            }
            Err(Attempt::Fatal(error)) => return Err(error),
        }
    }

    Err(ProxyError::Upstream(last_error))
}

/// Poll one video task once.
///
/// Deliberately one round trip, not a wait loop: the gateway must not hold a
/// request open for the ~96 s a clip takes. The caller polls (the skill
/// documents a 5 s interval, matching the vendor's own client).
pub(crate) async fn poll(
    client: &reqwest::Client,
    config: &Config,
    task_id: &str,
    apply_auth: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> ProxyResult<VideoTask> {
    let origins = video_origins(config)?;
    let body = serde_json::json!({ "task_id": task_id });
    let mut last_error = String::from("all video origins failed");

    for origin in origins {
        let url = format!("{}{}", origin, VIDEO_TASK_PATH);
        tracing::debug!("POST {} (video poll {})", url, task_id);

        let req = client
            .post(&url)
            .timeout(POLL_TIMEOUT)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .json(&body);
        let req = apply_auth(req);

        match send(req).await {
            Ok(value) => {
                if let Some(error) = envelope_error(&value) {
                    return Err(error);
                }
                let data = value.get("data").ok_or_else(|| {
                    ProxyError::Upstream("video poll returned no `data` object".to_string())
                })?;
                return Ok(decode_task(data));
            }
            Err(Attempt::Retriable(error)) => {
                tracing::warn!("video poll origin {} failed: {}", url, error);
                last_error = format!("{}: {}", url, error);
            }
            Err(Attempt::Fatal(error)) => return Err(error),
        }
    }

    Err(ProxyError::Upstream(last_error))
}

/// Decode the vendor's task object.
///
/// Pure, so the field names are pinned by a test rather than by the vendor's
/// live response.
pub(crate) fn decode_task(data: &serde_json::Value) -> VideoTask {
    let outputs = data
        .get("data")
        .and_then(|d| d.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.get("url")
                        .and_then(|u| u.as_str())
                        .map(|url| VideoOutput {
                            url: url.to_string(),
                        })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    VideoTask {
        id: data
            .get("id")
            .and_then(|i| i.as_str())
            .unwrap_or_default()
            .to_string(),
        status: data
            .get("status")
            .and_then(|s| s.as_str())
            .unwrap_or("unknown")
            .to_string(),
        data: outputs,
        created_at: data.get("created_at").and_then(|c| c.as_i64()),
        completed_at: data.get("completed_at").and_then(|c| c.as_i64()),
        credits: data
            .get("usage")
            .and_then(|u| u.get("credit"))
            .and_then(|c| c.as_f64())
            .filter(|c| c.is_finite() && *c >= 0.0),
        size: data
            .get("size")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        model: None,
    }
}

/// Fetch a model's `videoGeneration` capability block from the vendor catalog.
///
/// Returns `None` when the catalog is unreachable or the model declares nothing,
/// which makes validation permissive rather than wrongly strict: an unknown
/// capability must not reject a request the vendor would have accepted.
pub(crate) async fn fetch_capability(
    client: &reqwest::Client,
    config: &Config,
    model: &str,
    apply_auth: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> Option<VideoCapability> {
    let url = config.models_config_url.clone()?;

    let req = client
        .get(&url)
        .timeout(Duration::from_secs(20))
        .header("Accept", "application/json");
    let req = apply_auth(req);
    let response = req.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let value: serde_json::Value = response.json().await.ok()?;
    let models = value
        .get("data")
        .and_then(|d| d.get("models"))
        .or_else(|| value.get("models"))?
        .as_array()?;

    let entry = models
        .iter()
        .find(|m| m.get("id").and_then(|i| i.as_str()) == Some(model))?;
    let capability = entry.get("videoGeneration")?;
    serde_json::from_value(capability.clone()).ok()
}

/// One origin's HTTP call, classified the same way the image path classifies it.
enum Attempt {
    Retriable(String),
    Fatal(ProxyError),
}

async fn send(req: reqwest::RequestBuilder) -> Result<serde_json::Value, Attempt> {
    let response = match req.send().await {
        Ok(response) => response,
        Err(error) => return Err(Attempt::Retriable(format!("request failed: {}", error))),
    };
    let status = response.status();
    let body = response.text().await.unwrap_or_default();

    if status.is_server_error() {
        return Err(Attempt::Retriable(format!(
            "upstream returned {}: {}",
            status,
            crate::util::truncate(&body, 400)
        )));
    }
    if !status.is_success() {
        return Err(Attempt::Fatal(ProxyError::UpstreamRejected {
            status: status.as_u16(),
            body: body.clone(),
            message: format!(
                "video upstream rejected the request ({}) {}",
                status,
                crate::util::truncate(&body, 400)
            ),
        }));
    }

    serde_json::from_str(&body).map_err(|error| {
        Attempt::Retriable(format!(
            "response was not JSON ({}): {}",
            error,
            crate::util::truncate(&body, 200)
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_a_completed_task() {
        let payload = serde_json::json!({
            "id": "task-1",
            "status": "completed",
            "created_at": 1796019968,
            "completed_at": 1796020069,
            "data": [{ "url": "https://example.com/a.mp4" }],
            "usage": { "credit": 68 },
            "size": "768P"
        });
        let task = decode_task(&payload);
        assert_eq!(task.id, "task-1");
        assert_eq!(task.status, "completed");
        assert_eq!(task.data.len(), 1);
        assert_eq!(task.data[0].url, "https://example.com/a.mp4");
        assert_eq!(task.credits, Some(68.0));
        assert_eq!(task.size.as_deref(), Some("768P"));
        assert_eq!(task.completed_at, Some(1796020069));
    }

    #[test]
    fn decodes_a_queued_task_without_outputs() {
        let payload = serde_json::json!({ "id": "t", "status": "queued" });
        let task = decode_task(&payload);
        assert_eq!(task.status, "queued");
        assert!(task.data.is_empty());
        assert_eq!(task.credits, None);
    }

    #[test]
    fn envelope_error_names_the_request_id() {
        let payload = serde_json::json!({
            "code": 14401, "msg": "no route", "requestId": "rid-9"
        });
        let error = envelope_error(&payload).expect("must be an error");
        let text = error.to_string();
        assert!(text.contains("14401"), "{}", text);
        assert!(text.contains("rid-9"), "{}", text);
    }

    #[test]
    fn successful_envelope_has_no_error() {
        let payload = serde_json::json!({ "code": 0, "data": { "id": "x" } });
        assert!(envelope_error(&payload).is_none());
    }
}
