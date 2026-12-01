//! Text-to-image (`POST /v1/images/generations`).
//!
//! The gateway's chat protocols carry tokens; an image does not fit that shape
//! at all, so it is the one capability served by a *dedicated* upstream route
//! rather than by translation. WorkBuddy's own desktop client generates images
//! by POSTing `{model, prompt, size, n}` to `{origin}/v2/images/generations`, and
//! the reply is a vendor envelope (`{code, msg, data:{data:[{url|b64_json}],
//! usage}}`) — not an OpenAI body. This module exposes that behind the
//! OpenAI-compatible `/v1/images/generations` the rest of the ecosystem speaks.
//!
//! Three things are deliberately *not* reimplemented here:
//!
//! * **Identity.** The endpoint authenticates exactly like the chat routes, so
//!   it reuses [`crate::proxy::apply_upstream_auth`]: a login-state credential
//!   travels as `Authorization: Bearer <accessToken>` + the session fingerprint
//!   header group, a static key as the `Bearer` + `X-API-Key` pair. Getting this
//!   wrong is a 401 `{"message":"not_found"}`, not a cosmetic difference.
//! * **Account pool semantics.** Image calls burn the *same* wallet as chat, so
//!   they go through [`crate::session_pool::CredentialPool::pick`] and mark
//!   rate-limited credentials the same way. An image that 429s must not keep
//!   hammering an exhausted account. Rotation across accounts on a limit is
//!   [`rotate`]'s job — see that module for why the vendor forces a fan-out for
//!   `n > 1` and which failures are worth another account.
//! * **Origin failover.** `www.codebuddy.cn`, `copilot.tencent.com` and
//!   `www.workbuddy.cn` all serve this route; only `5xx`/network failures move
//!   to the next origin, because a 4xx is the request's own fault.
//!
//! ## Why a model allow-list
//!
//! The vendor catalog advertises `hunyuan-image-v3.0` as a text-to-image model,
//! but no route config is registered upstream for it and the generation call
//! answers `14401 Image model [hunyuan-image-v3.0] route config not found`.
//! `hunyuan-image-alpha` — what the desktop client actually sends — works.
//! [`default_model`] therefore resolves against the *live* catalog (picking the
//! first `text-to-image` model that is not a known-route-less id) and only falls
//! back to constants when the catalog cannot be read, so a vendor adding or
//! retiring an image model does not require a proxy release.
//!
//! ## File layout
//!
//! | file | owns |
//! |---|---|
//! | [`model`] | which upstream model serves a request, and the catalog cache |
//! | [`request`] | the OpenAI-shaped inbound body and its translation |
//! | [`input`] | normalising a caller's source image into the `data:` URL the vendor takes |
//! | [`upstream`] | the outbound call, vendor-envelope decoding, origin failover |
//! | [`rotate`] | fanning `n` out into concurrent calls, and rotating accounts on a limit |
//! | [`handler`] | the axum handler, identity resolution and logging |

mod handler;
mod input;
mod model;
mod request;
mod rotate;
mod upstream;

pub use handler::*;
pub use model::*;
pub use request::*;
// `rotate` is deliberately not re-exported: everything in it is `pub(crate)`
// (fan-out and rotation are internal policy), and callers inside this module use
// `super::rotate::…` so the policy has exactly one name at each call site.


