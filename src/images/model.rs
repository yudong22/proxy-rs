//! Which upstream model serves an image request.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Model the WorkBuddy desktop client sends for text-to-image.
///
/// Verified against the live gateway: `hunyuan-image-alpha` is the only
/// text-to-image id in `/v3/config` whose route is registered, and it is the
/// client's own default for a catalog without the pinned settings, so this is
/// the safest static fallback when the catalog is unreachable.
pub const FALLBACK_TEXT_TO_IMAGE_MODEL: &str = "hunyuan-image-alpha";

/// Model the desktop client sends for image-to-image (`/v2/images/edits`).
pub const FALLBACK_IMAGE_TO_IMAGE_MODEL: &str = "hunyuan-image-alpha-edit";

/// Ids the vendor catalog advertises under a `text-to-image` tag but which the
/// generation route cannot serve.
///
/// `hunyuan-image-v3.0` is the reason this list exists: it appears in
/// `/v3/config` with `tags: ["text-to-image"]`, but `POST /v2/images/generations`
/// answers `14401 route config not found`. Preferring a catalog entry that is
/// known to be routable over merely-present is the difference between a working
/// endpoint and one that fails on every call.
pub const ROUTE_LESS_MODELS: &[&str] = &["hunyuan-image-v3.0", "hunyuan-image-v3"];

/// How long a fetched catalog is trusted.
///
/// The set of image models changes on the vendor's release cadence, not per
/// request, so a five minute window keeps the generation path off the catalog
/// endpoint while still noticing a change within a session.
const CATALOG_TTL: Duration = Duration::from_secs(300);

/// Cached result of the last successful catalog read: `(fetched_at, ids)`.
/// A fetched catalog and when it was read.
type CatalogSnapshot = Option<(Instant, Vec<String>)>;

static CATALOG_CACHE: OnceLock<std::sync::Mutex<CatalogSnapshot>> = OnceLock::new();

fn cache() -> &'static std::sync::Mutex<CatalogSnapshot> {
    CATALOG_CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

/// Record the live catalog for [`default_model`] to prefer.
///
/// Called by the handler after it has fetched `/v3/config`; keeping the write
/// here (rather than re-fetching) means one request performs one catalog read.
pub fn remember_catalog(ids: Vec<String>) {
    if let Ok(mut slot) = cache().lock() {
        *slot = Some((Instant::now(), ids));
    }
}

/// Drop the cache (used by tests and after a provider/identity switch).
pub fn forget_catalog() {
    if let Ok(mut slot) = cache().lock() {
        *slot = None;
    }
}

/// The model to send upstream when the client did not pin one.
///
/// Resolution order, first hit wins:
///
/// 1. `CODEBUDDY_TEXT_TO_IMAGE_MODEL` — same variable the official CLI honours,
///    so an existing deployment's pin keeps working unchanged.
/// 2. The freshest cached catalog, minus [`ROUTE_LESS_MODELS`].
/// 3. [`FALLBACK_TEXT_TO_IMAGE_MODEL`].
pub fn default_model() -> String {
    if let Ok(pinned) = std::env::var("CODEBUDDY_TEXT_TO_IMAGE_MODEL") {
        let pinned = pinned.trim().to_string();
        if !pinned.is_empty() {
            return pinned;
        }
    }
    if let Ok(slot) = cache().lock() {
        if let Some((at, ids)) = slot.as_ref() {
            if at.elapsed() < CATALOG_TTL {
                if let Some(id) = ids
                    .iter()
                    .find(|id| !ROUTE_LESS_MODELS.contains(&id.as_str()))
                {
                    return id.clone();
                }
            }
        }
    }
    FALLBACK_TEXT_TO_IMAGE_MODEL.to_string()
}

/// Whether an upstream id is one the vendor advertises but cannot route.
///
/// Exposed for [`crate::config::advertised_image_models`], which must apply the
/// same rule.
pub fn is_route_less_model(id: &str) -> bool {
    ROUTE_LESS_MODELS.contains(&id)
}

/// Filter a catalog down to ids usable for text-to-image generation.
///
/// Pure, so the routing rule is pinned by a unit test rather than by the
/// vendor's current data.
pub fn routable_image_models(ids: Vec<String>) -> Vec<String> {
    ids.into_iter()
        .filter(|id| !ROUTE_LESS_MODELS.contains(&id.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_less_models_are_filtered_out() {
        let ids = vec![
            "hunyuan-image-v3.0".to_string(),
            "hunyuan-image-alpha".to_string(),
        ];
        assert_eq!(
            routable_image_models(ids),
            vec!["hunyuan-image-alpha".to_string()]
        );
    }

    #[test]
    fn fallback_is_the_verified_model() {
        // Pinned because the whole endpoint silently 14401s if this regresses.
        assert_eq!(default_model(), FALLBACK_TEXT_TO_IMAGE_MODEL);
    }
}

// ── Shared routing ────────────────────────────────────────────────────────
//
// Images are models, not a separate namespace. This is the decision that makes
// the capability usable: a client that already knows the model name (from
// `GET /v1/models`, or from its own config) posts to the image endpoint with
// that name, and the *same* `model_map` the chat routes consult decides which
// upstream id it becomes. Without this, `model_map` would apply to chat and not
// to images, and an operator's mapping would silently half-work.

use std::collections::BTreeMap;

/// Resolve the upstream image model for a client-facing name.
///
/// Precedence, matching [`crate::translate::pipeline::resolve_upstream_model`]:
///
/// 1. `model_map` applied to the requested name,
/// 2. the live-catalog default when the client named nothing,
/// 3. the requested name itself.
///
/// `model_map` is consulted *first* (rather than after a configured default)
/// because the image route has no separate "configured completion model" to
/// outrank it — the client's name is the only input, so the map is the operator's
/// one lever.
pub fn resolve_model(requested: Option<&str>, model_map: &BTreeMap<String, String>) -> String {
    let requested = requested.map(|m| m.trim()).filter(|m| !m.is_empty());
    match requested {
        Some(name) => model_map
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.to_string()),
        None => default_model(),
    }
}

/// Whether a model name should be treated as an image model by this gateway.
///
/// True when the operator declared it, when it is the built-in default, or when
/// it carries an `-image` / `image-` / `dall-e` / `stable-diffusion` marker. The
/// shape test exists so a client that hard-codes a well-known image model name
/// still reaches the image route instead of the chat route, where it would be
/// translated into a chat request and fail confusingly.
pub fn is_image_model(name: &str, configured: &[String]) -> bool {
    let name = name.trim();
    if name.is_empty() {
        return false;
    }
    if configured.iter().any(|m| m == name) || name == FALLBACK_TEXT_TO_IMAGE_MODEL {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower.contains("image") || lower.contains("dall-e") || lower.contains("stable-diffusion")
}

#[cfg(test)]
mod routing_tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn model_map_wins_for_images_too() {
        let m = map(&[("pic", "hunyuan-image-alpha")]);
        assert_eq!(resolve_model(Some("pic"), &m), "hunyuan-image-alpha");
    }

    #[test]
    fn unmapped_name_passes_through() {
        let m = map(&[]);
        assert_eq!(resolve_model(Some("hunyuan-image-alpha"), &m), "hunyuan-image-alpha");
    }

    #[test]
    fn no_requested_model_uses_the_default() {
        assert_eq!(resolve_model(None, &map(&[])), FALLBACK_TEXT_TO_IMAGE_MODEL);
        assert_eq!(resolve_model(Some("   "), &map(&[])), FALLBACK_TEXT_TO_IMAGE_MODEL);
    }

    #[test]
    fn advertised_set_includes_the_verified_default() {
        let models = crate::config::advertised_image_models(&[], &map(&[]));
        assert_eq!(models, vec![FALLBACK_TEXT_TO_IMAGE_MODEL.to_string()]);
    }

    #[test]
    fn advertised_set_dedupes_and_drops_route_less_ids() {
        let models = crate::config::advertised_image_models(
            &[
                "hunyuan-image-alpha".to_string(),
                "hunyuan-image-v3.0".to_string(),
                "hunyuan-image-alpha".to_string(),
            ],
            &map(&[]),
        );
        assert_eq!(models, vec![FALLBACK_TEXT_TO_IMAGE_MODEL.to_string()]);
    }

    #[test]
    fn advertised_set_hides_an_alias_mapped_to_a_route_less_id() {
        // The alias is advertised only if its target can actually be generated.
        let m = map(&[("broken-alias", "hunyuan-image-v3.0")]);
        let models = crate::config::advertised_image_models(&["broken-alias".to_string()], &m);
        assert!(!models.contains(&"broken-alias".to_string()), "{:?}", models);
    }

    #[test]
    fn image_model_detection_accepts_configured_and_conventional_names() {
        assert!(is_image_model("hunyuan-image-alpha", &[]));
        assert!(is_image_model("my-poster", &["my-poster".to_string()]));
        assert!(is_image_model("dall-e-3", &[]));
        assert!(is_image_model("gemini-2.5-flash-image", &[]));
        assert!(!is_image_model("deepseek-v4.1-flash", &[]));
        assert!(!is_image_model("", &[]));
    }
}
