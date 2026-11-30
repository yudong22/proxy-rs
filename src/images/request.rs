//! The inbound OpenAI-shaped image request and its translation.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default size, mirroring the desktop client's own default.
pub const DEFAULT_SIZE: &str = "1024x1024";

/// `POST /v1/images/generations` request body.
///
/// OpenAI-compatible on the wire so existing SDKs work unmodified. Fields the
/// vendor route does not understand (`quality`, `style`, `background`,
/// `response_format`) are accepted and then handled per model family in
/// [`VendorImageRequest::for_model`] rather than rejected — an unknown field
/// should not turn a working request into a 422.
#[derive(Debug, Clone, Deserialize)]
pub struct ImageGenerationRequest {
    /// Text description of the image.
    pub prompt: String,
    /// Upstream model id. Omitted by most clients; resolves via
    /// [`super::default_model`].
    #[serde(default)]
    pub model: Option<String>,
    /// Number of images. Clamped to the vendor's accepted range.
    #[serde(default)]
    pub n: Option<u32>,
    /// `WIDTHxHEIGHT`, e.g. `1024x1024`.
    #[serde(default)]
    pub size: Option<String>,
    /// Accepted for compatibility; only forwarded for non-Hunyuan models.
    #[serde(default)]
    pub quality: Option<String>,
    /// Accepted for compatibility; only forwarded for non-Hunyuan models.
    #[serde(default)]
    pub style: Option<String>,
    /// Accepted for compatibility; only forwarded for non-Hunyuan models.
    #[serde(default)]
    pub background: Option<String>,
    /// `b64_json` or `url`. The vendor Hunyuan route returns `url` regardless;
    /// see [`crate::images::upstream`] for how that is honoured.
    #[serde(default)]
    pub response_format: Option<String>,
    /// Hunyuan-specific: let the model rewrite/expand the prompt. The desktop
    /// client always sends `false`, i.e. it takes the prompt literally; the same
    /// default here keeps a prompt's intent stable between clients.
    #[serde(default)]
    pub revise: Option<bool>,
    /// Hunyuan-specific: extra guidance appended by the service.
    #[serde(default)]
    pub footnote: Option<String>,
}

impl ImageGenerationRequest {
    /// Translate to the vendor request body.
    ///
    /// The vendor has two shapes, selected by model family, and the difference
    /// matters on the wire:
    ///
    /// * `hunyuan-*` takes `{model, prompt, size, n, revise, footnote}` —
    ///   sending it `response_format: "b64_json"` is meaningless, and `n` must be
    ///   present or the route defaults oddly.
    /// * everything else (OpenAI-shaped vendors) additionally takes
    ///   `response_format`, `n`, `quality`, `style`, `background`.
    ///
    /// `gemini-*` is the one family that accepts neither the OpenAI fields nor
    /// the Hunyuan ones, which is why it is handled explicitly rather than by
    /// falling through to the last branch.
    pub fn for_model(&self, model: &str) -> Value {
        let hunyuan = model.starts_with("hunyuan-");
        let gemini = model.starts_with("gemini-");
        let openai_shaped = !hunyuan && !gemini;

        let mut body = serde_json::json!({
            "model": model,
            "prompt": self.prompt,
            "size": self.size.clone().unwrap_or_else(|| DEFAULT_SIZE.to_string()),
        });

        if openai_shaped {
            body["response_format"] = serde_json::json!(
                self.response_format
                    .clone()
                    .unwrap_or_else(|| "b64_json".to_string())
            );
            if let Some(n) = self.n {
                body["n"] = serde_json::json!(n);
            }
            for (key, value) in [
                ("quality", self.quality.clone()),
                ("style", self.style.clone()),
                ("background", self.background.clone()),
            ] {
                if let Some(value) = value {
                    body[key] = serde_json::json!(value);
                }
            }
        }

        if hunyuan {
            // The vendor route defaults `n` to 1 when absent but requires the
            // field to be a number when present; 1 is its own default.
            body["n"] = serde_json::json!(self.n.unwrap_or(1).max(1));
            if let Some(footnote) = self.footnote.clone() {
                body["footnote"] = serde_json::json!(footnote);
            }
            // Absent means "let the vendor default stand"; only an explicit
            // value is forwarded so the client's intent is never overwritten.
            if let Some(revise) = self.revise {
                body["revise"] = serde_json::json!({ "value": revise });
            }
        }

        body
    }
}

/// One generated image as returned to the caller.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratedImage {
    /// Remote URL, when the vendor returned one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Base64 payload, when requested and available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b64_json: Option<String>,
    /// Prompt the image was generated from, echoed for traceability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revised_prompt: Option<String>,
}

/// `POST /v1/images/generations` response body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageGenerationResponse {
    /// Epoch seconds when the image was produced.
    pub created: i64,
    /// The generated images, in vendor order.
    pub data: Vec<GeneratedImage>,
    /// Which upstream model served the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Credits the gateway charged for this call.
    ///
    /// Exposed because an image is *not* a token-priced call: the vendor reports
    /// a single `usage.credit` figure (6.8 for one 1024x1024 image at the time of
    /// writing) and a wallet-balance-driven operator needs it to correlate spend
    /// with `GET /v1/credits`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(prompt: &str) -> ImageGenerationRequest {
        ImageGenerationRequest {
            prompt: prompt.to_string(),
            model: None,
            n: None,
            size: None,
            quality: None,
            style: None,
            background: None,
            response_format: None,
            revise: None,
            footnote: None,
        }
    }

    #[test]
    fn hunyuan_body_carries_n_and_omits_openai_fields() {
        let body = request("a red circle").for_model("hunyuan-image-alpha");
        assert_eq!(body["model"], "hunyuan-image-alpha");
        assert_eq!(body["prompt"], "a red circle");
        assert_eq!(body["size"], DEFAULT_SIZE);
        assert_eq!(body["n"], 1);
        // Hunyuan never takes these.
        assert!(body.get("response_format").is_none());
        assert!(body.get("quality").is_none());
    }

    #[test]
    fn explicit_revise_is_forwarded_as_nested_object() {
        let mut req = request("x");
        req.revise = Some(false);
        let body = req.for_model("hunyuan-image-alpha");
        assert_eq!(body["revise"]["value"], false);
    }

    #[test]
    fn absent_revise_is_not_invented() {
        let body = request("x").for_model("hunyuan-image-alpha");
        assert!(body.get("revise").is_none());
    }

    #[test]
    fn openai_shaped_body_keeps_openai_fields() {
        let mut req = request("x");
        req.n = Some(2);
        let body = req.for_model("dall-e-3");
        assert_eq!(body["response_format"], "b64_json");
        assert_eq!(body["n"], 2);
    }

    #[test]
    fn openai_shaped_body_does_not_invent_n() {
        // An absent `n` must stay absent: unlike Hunyuan (whose client always
        // sends one), an OpenAI-shaped vendor applies its own default.
        let body = request("x").for_model("dall-e-3");
        assert!(body.get("n").is_none());
    }

    #[test]
    fn gemini_body_is_neither_family() {
        let body = request("x").for_model("gemini-image");
        assert!(body.get("response_format").is_none());
        assert!(body.get("n").is_none());
        // The three fields every family accepts are still there.
        assert_eq!(body["model"], "gemini-image");
        assert_eq!(body["size"], DEFAULT_SIZE);
    }

    #[test]
    fn default_request_parses_with_only_a_prompt() {
        let req: ImageGenerationRequest =
            serde_json::from_str(r#"{"prompt":"a cat"}"#).expect("minimal body must parse");
        assert_eq!(req.prompt, "a cat");
        assert!(req.n.is_none());
    }
}

/// `POST /v1/images/edits` request body.
///
/// OpenAI-compatible shape: a prompt plus one or more source images. The vendor
/// route is `{origin}/v2/images/edits` and takes the images as data URLs or
/// public HTTP(S) URLs — exactly the forms the desktop client sends — so no
/// multipart handling is needed here.
#[derive(Debug, Clone, Deserialize)]
pub struct ImageEditRequest {
    /// What to change about the source image(s).
    pub prompt: String,
    /// Source image(s): a data URL, a public HTTP(S) URL, or raw base64.
    ///
    /// All three are accepted *by this gateway*, but they are not equivalent on
    /// the wire: the vendor fetches nothing, so [`super::input`] converts a URL
    /// (or bare base64) into a `data:` URL before the request is built. Passing
    /// a URL straight through is what produced `invoke model error` — see that
    /// module for the measurement.
    ///
    /// A single string is accepted as well as a list, because clients differ:
    /// OpenAI's own API takes one `image` per call, while the vendor route takes
    /// up to three references.
    #[serde(default)]
    pub image: Option<ImageInput>,
    /// Upstream model id. Omitted clients get the image-to-image default.
    #[serde(default)]
    pub model: Option<String>,
    /// Output size, `WIDTHxHEIGHT`.
    #[serde(default)]
    pub size: Option<String>,
    /// Number of results.
    #[serde(default)]
    pub n: Option<u32>,
    /// How closely to match the source image's style (vendor-specific). Higher
    /// values stay closer to the original; only meaningful for editing.
    #[serde(default)]
    pub input_fidelity: Option<String>,
    /// Accepted for compatibility; ignored by the vendor edit route.
    #[serde(default)]
    pub response_format: Option<String>,
}

/// One or many source images, in either spelling.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ImageInput {
    /// A single image reference.
    One(String),
    /// Several image references (the vendor route accepts up to three).
    Many(Vec<String>),
}

impl ImageInput {
    /// Flatten to a list, dropping empty entries.
    pub fn into_vec(self) -> Vec<String> {
        match self {
            ImageInput::One(one) => vec![one],
            ImageInput::Many(many) => many,
        }
    }
}

impl ImageEditRequest {
    /// Translate to the vendor edit request body.
    ///
    /// The vendor edit route takes `{model, prompt, size, n, image:[...]}` and an
    /// optional `input_fidelity`. It shares the Hunyuan branch rules with
    /// generation: `n` must be present for `hunyuan-*`, and the OpenAI-only
    /// fields are not sent to it.
    pub fn for_model(&self, model: &str) -> Value {
        let hunyuan = model.starts_with("hunyuan-");
        let mut body = serde_json::json!({
            "model": model,
            "prompt": self.prompt,
            "size": self.size.clone().unwrap_or_else(|| DEFAULT_SIZE.to_string()),
        });

        // The images are the whole point of this route; an empty list would be a
        // confusing upstream 400, so the handler rejects it before we get here.
        if let Some(input) = self.image.clone() {
            body["image"] = serde_json::json!(input.into_vec());
        }

        if hunyuan {
            body["n"] = serde_json::json!(self.n.unwrap_or(1).max(1));
            if let Some(fidelity) = self.input_fidelity.clone() {
                body["input_fidelity"] = serde_json::json!(fidelity);
            }
        } else {
            if let Some(n) = self.n {
                body["n"] = serde_json::json!(n);
            }
            if let Some(fidelity) = self.input_fidelity.clone() {
                body["input_fidelity"] = serde_json::json!(fidelity);
            }
        }

        body
    }
}
