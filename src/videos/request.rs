//! The inbound video request shapes and their translation.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default model for text-to-video.
///
/// `minimax-video-h3` is the vendor's own `defaultVideoModel` and the only
/// text-to-video model whose capability block declares the full reference set
/// (first/last frame, reference images/videos/audio). `kling-video-v3` also
/// works but allows no reference materials at all, so it is the fallback for
/// callers that pin it rather than the default.
pub const DEFAULT_TEXT_TO_VIDEO_MODEL: &str = "minimax-video-h3";

/// Default model for image-to-video (same model serves both tags).
pub const DEFAULT_IMAGE_TO_VIDEO_MODEL: &str = "minimax-video-h3";

/// `POST /v1/videos/generations` request body.
///
/// A superset of what the vendor accepts, so one shape serves both text-to-video
/// and image-to-video: supplying `image` (or any reference material) switches the
/// upstream route from text-driven to image-driven, exactly as the vendor's own
/// client decides it.
#[derive(Debug, Clone, Deserialize)]
pub struct VideoGenerationRequest {
    /// What the video should show. Required for text-to-video; optional when a
    /// first frame or reference material is supplied.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Upstream model id. Omitted callers get the resolvable default.
    #[serde(default)]
    pub model: Option<String>,
    /// First frame: data URL, HTTP(S) URL, or raw base64.
    #[serde(default)]
    pub image: Option<String>,
    /// Last frame. The vendor requires a first frame when this is set.
    #[serde(default)]
    pub last_image: Option<String>,
    /// Reference images (vendor allows up to 9 for MiniMax).
    #[serde(default)]
    pub reference_images: Option<Vec<String>>,
    /// Reference videos (up to 3).
    #[serde(default)]
    pub reference_videos: Option<Vec<String>>,
    /// Reference audio clips (up to 3).
    #[serde(default)]
    pub reference_audios: Option<Vec<String>>,
    /// Clip length in seconds. The vendor declares a per-model range.
    #[serde(default)]
    pub seconds: Option<u32>,
    /// `768P` / `2K` for MiniMax, `720P` / `1080P` / `4K` for Kling.
    #[serde(default)]
    pub resolution: Option<String>,
    /// Aspect ratio such as `16:9` or `9:16`; MiniMax also accepts `adaptive`.
    #[serde(default)]
    pub aspect_ratio: Option<String>,
    /// Whether to generate audio. MiniMax is `always-on` (cannot be disabled);
    /// Kling is `switchable`.
    #[serde(default)]
    pub enable_audio: Option<bool>,
    /// Ask the vendor to burn its watermark in. Vendor default is `true`; we send
    /// it explicitly so the behaviour is visible in the request rather than
    /// implied, and so a future opt-out has one place to change.
    #[serde(default)]
    pub watermark: Option<bool>,
}

/// Capability block the vendor publishes per video model.
///
/// Mirrors the fields the vendor uses to validate a request. Only the ones that
/// change what a caller may send are kept; the rest are ignored rather than
/// modelled, because an unknown capability must not turn a valid request into a
/// rejection.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct VideoCapability {
    #[serde(default)]
    pub resolutions: Vec<String>,
    #[serde(default, rename = "defaultResolution")]
    pub default_resolution: Option<String>,
    #[serde(default, rename = "minSeconds")]
    pub min_seconds: Option<u32>,
    #[serde(default, rename = "maxSeconds")]
    pub max_seconds: Option<u32>,
    #[serde(default, rename = "defaultSeconds")]
    pub default_seconds: Option<u32>,
    #[serde(default, rename = "aspectRatios")]
    pub aspect_ratios: Vec<String>,
    #[serde(default, rename = "defaultAspectRatio")]
    pub default_aspect_ratio: Option<String>,
    #[serde(default, rename = "maxPromptLength")]
    pub max_prompt_length: Option<usize>,
    #[serde(default, rename = "maxReferenceImages")]
    pub max_reference_images: Option<usize>,
    #[serde(default, rename = "maxReferenceVideos")]
    pub max_reference_videos: Option<usize>,
    #[serde(default, rename = "maxReferenceAudios")]
    pub max_reference_audios: Option<usize>,
    /// `switchable` / `always-on` / `unsupported`.
    #[serde(default, rename = "audioMode")]
    pub audio_mode: Option<String>,
    #[serde(default, rename = "supportsFirstFrame")]
    pub supports_first_frame: Option<bool>,
    #[serde(default, rename = "supportsFirstLastFrame")]
    pub supports_first_last_frame: Option<bool>,
    #[serde(default, rename = "lastFrameRequiresFirstFrame")]
    pub last_frame_requires_first_frame: Option<bool>,
}

impl VideoGenerationRequest {
    /// Whether this request is image-driven rather than text-driven.
    ///
    /// Same rule the vendor's own client uses: any visual material at all means
    /// the image-to-video path, which is why an image-driven request does not
    /// require a prompt.
    pub fn is_image_driven(&self) -> bool {
        self.image.is_some()
            || self.last_image.is_some()
            || self
                .reference_images
                .as_ref()
                .is_some_and(|items| !items.is_empty())
            || self
                .reference_videos
                .as_ref()
                .is_some_and(|items| !items.is_empty())
    }

    /// Validate against the model's declared capability block.
    ///
    /// Returns a human-readable reason on failure. Doing this locally is
    /// deliberate: the vendor answers a capability violation with its own
    /// error, but by then the caller has already waited through a round trip and
    /// cannot tell which parameter was wrong.
    pub fn validate(&self, capability: Option<&VideoCapability>) -> Result<(), String> {
        let Some(cap) = capability else {
            return Ok(());
        };

        if let Some(limit) = cap.max_prompt_length {
            let len = self.prompt.as_deref().unwrap_or("").chars().count();
            if len > limit {
                return Err(format!(
                    "prompt is {} characters; the model accepts at most {}",
                    len, limit
                ));
            }
        }

        if let Some(seconds) = self.seconds {
            if let Some(min) = cap.min_seconds {
                if seconds < min {
                    return Err(format!("seconds={} is below the model minimum {}", seconds, min));
                }
            }
            if let Some(max) = cap.max_seconds {
                if seconds > max {
                    return Err(format!(
                        "seconds={} exceeds the model maximum {}",
                        seconds, max
                    ));
                }
            }
        }

        if let Some(resolution) = self.resolution.as_deref() {
            if !cap.resolutions.is_empty() && !cap.resolutions.iter().any(|r| r == resolution) {
                return Err(format!(
                    "resolution {} is not supported; supported values: {}",
                    resolution,
                    cap.resolutions.join(", ")
                ));
            }
        }

        if let Some(ratio) = self.aspect_ratio.as_deref() {
            if !cap.aspect_ratios.is_empty() && !cap.aspect_ratios.iter().any(|r| r == ratio) {
                return Err(format!(
                    "aspect_ratio {} is not supported; supported values: {}",
                    ratio,
                    cap.aspect_ratios.join(", ")
                ));
            }
        }

        if let Some(mode) = cap.audio_mode.as_deref() {
            match (mode, self.enable_audio) {
                ("always-on", Some(false)) => {
                    return Err("this model always generates audio and cannot disable it".to_string())
                }
                ("unsupported", Some(true)) => {
                    return Err("this model does not support audio generation".to_string())
                }
                _ => {}
            }
        }

        if self.last_image.is_some()
            && cap.last_frame_requires_first_frame == Some(true)
            && self.image.is_none()
        {
            return Err("this model requires a first frame (`image`) when a last frame is given"
                .to_string());
        }
        if self.image.is_some() && cap.supports_first_frame == Some(false) {
            return Err("this model does not support a first frame".to_string());
        }
        if self.last_image.is_some() && cap.supports_first_last_frame == Some(false) {
            return Err("this model does not support a last frame".to_string());
        }

        for (label, items, limit) in [
            (
                "reference_images",
                self.reference_images.as_deref(),
                cap.max_reference_images,
            ),
            (
                "reference_videos",
                self.reference_videos.as_deref(),
                cap.max_reference_videos,
            ),
            (
                "reference_audios",
                self.reference_audios.as_deref(),
                cap.max_reference_audios,
            ),
        ] {
            if let (Some(items), Some(limit)) = (items, limit) {
                if items.len() > limit {
                    return Err(format!(
                        "{} has {} items; the model accepts at most {}",
                        label,
                        items.len(),
                        limit
                    ));
                }
            }
        }

        Ok(())
    }

    /// Translate to the vendor submit body.
    ///
    /// `watermark` is always present: the vendor applies one by default and
    /// silently ignoring a false opt-out would be worse than sending it.
    pub fn to_vendor_body(&self, model: &str) -> Value {
        let mut body = serde_json::json!({
            "model": model,
            "prompt": self.prompt.clone().unwrap_or_default(),
            "watermark": self.watermark.unwrap_or(true),
        });

        if let Some(seconds) = self.seconds {
            body["seconds"] = serde_json::json!(seconds);
        }
        if let Some(image) = self.image.clone() {
            body["image_url"] = serde_json::json!(image);
        }
        if let Some(last) = self.last_image.clone() {
            body["last_image_url"] = serde_json::json!(last);
        }
        if let Some(images) = self.reference_images.clone() {
            if !images.is_empty() {
                let mapped: Vec<Value> = images
                    .into_iter()
                    .map(|url| serde_json::json!({ "image_url": url }))
                    .collect();
                body["reference_images"] = serde_json::json!(mapped);
            }
        }
        if let Some(videos) = self.reference_videos.clone() {
            if !videos.is_empty() {
                let mapped: Vec<Value> = videos
                    .into_iter()
                    .map(|url| serde_json::json!({ "video_url": url }))
                    .collect();
                body["reference_videos"] = serde_json::json!(mapped);
            }
        }
        if let Some(audios) = self.reference_audios.clone() {
            if !audios.is_empty() {
                let mapped: Vec<Value> = audios
                    .into_iter()
                    .map(|url| serde_json::json!({ "audio_url": url }))
                    .collect();
                body["reference_audios"] = serde_json::json!(mapped);
            }
        }

        // Resolution / aspect ratio / audio travel inside `extra_parameters`,
        // which is where the vendor's own client puts them.
        let mut extra = serde_json::Map::new();
        if let Some(resolution) = self.resolution.clone() {
            extra.insert("resolution".to_string(), serde_json::json!(resolution));
        }
        if let Some(ratio) = self.aspect_ratio.clone() {
            extra.insert("aspect_ratio".to_string(), serde_json::json!(ratio));
        }
        if let Some(enable_audio) = self.enable_audio {
            extra.insert("enable_audio".to_string(), serde_json::json!(enable_audio));
        }
        if !extra.is_empty() {
            body["extra_parameters"] = Value::Object(extra);
        }

        body
    }
}

/// A submitted video task, as returned to the caller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoTask {
    /// Vendor task id — the handle for every later poll.
    pub id: String,
    /// `queued` / `in_progress` / `completed` / `failed`.
    pub status: String,
    /// Output URLs, present once `status == "completed"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data: Vec<VideoOutput>,
    /// Epoch seconds when the task was submitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    /// Epoch seconds when the task finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
    /// Credits charged, once the vendor reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<f64>,
    /// Output resolution the vendor produced (e.g. `768P`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    /// Which upstream model served the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// One rendered video.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoOutput {
    /// MP4 URL on the vendor's object storage. Temporary — download to keep.
    pub url: String,
}
