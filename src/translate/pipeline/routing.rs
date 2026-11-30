//! Upstream model selection: which model a request is sent to, and the free-tier fallbacks.

use super::*;

/// Resolve the upstream model for a client-facing model name.
///
/// The one place the precedence lives, shared by every route so a request
/// cannot reach a different upstream model depending on which endpoint it
/// arrived at:
///
/// 1. the policy's configured model for this kind of request (if any),
/// 2. otherwise the model the client asked for,
/// 3. then `model_map`, applied to whichever of those won,
/// 4. then the `[1M]`-style suffix stripped, when configured.
///
/// The configured model deliberately outranks the client's: it exists precisely
/// to override what the client sends. Note `model_map` is consulted *after*
/// that override, so a mapping keyed on the client's model name does not apply
/// once a configured model has taken its place.
pub(crate) fn resolve_upstream_model(
    client_model: &str,
    configured_model: Option<&String>,
    policy: &TranslationPolicy,
) -> String {
    let model = configured_model
        .cloned()
        .unwrap_or_else(|| client_model.to_string());

    let resolved = policy
        .model_map
        .get(&model)
        .cloned()
        .unwrap_or_else(|| model.clone());

    if policy.strip_model_suffix {
        strip_model_suffix(&resolved)
    } else {
        resolved
    }
}

pub(crate) fn select_model(
    req: &anthropic::AnthropicRequest,
    policy: &TranslationPolicy,
) -> String {
    let has_thinking = req
        .extra
        .get("thinking")
        .and_then(|v| v.as_object())
        .map(|o| o.get("type").and_then(|t| t.as_str()) == Some("enabled"))
        .unwrap_or(false);

    let configured = if has_thinking {
        policy.reasoning_model.as_ref()
    } else {
        policy.completion_model.as_ref()
    };

    resolve_upstream_model(&req.model, configured, policy)
}
