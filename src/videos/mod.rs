//! Video generation (`POST /v1/videos/generations` and `/v1/videos/image-to-video`).
//!
//! A video is not a request/response call the way an image is: the vendor takes a
//! job (`POST {origin}/v2/videos/generations` → `{data:{id, status}}`), makes you
//! poll it (`POST {origin}/v2/videos/tasks` with `{task_id}`), and only then
//! hands back an MP4 URL. A proxy that hid that would need to hold an HTTP
//! connection open for ~100 s per call, which is wrong for a gateway that also
//! serves other traffic — so this module exposes the *task* shape honestly:
//!
//! * `POST /v1/videos/generations` submits and returns the task id immediately.
//! * `GET  /v1/videos/generations/:id` polls once and returns the current state.
//!
//! Two entry points, one mechanism — the caller decides how long to wait. A
//! caller that wants blocking behaviour polls in its own loop (the bundled skill
//! documents exactly that), which keeps the gateway's latency bound by one
//! upstream round trip no matter how long a video takes.
//!
//! ## Measured facts (2026-11-30, live gateway)
//!
//! | | value |
//! |---|---|
//! | submit | immediate, returns `status: "queued"` |
//! | completion | a 4-second 768P clip took ~96 s |
//! | cost | 68 credits for that clip |
//! | watermark | **the vendor burns `AI生成 WORKBUDDY` into the pixels** |
//!
//! The watermark is not added here and cannot be removed here: the MP4 on COS
//! already contains it, and the vendor request carries `watermark: true` as its
//! own default. Stated in the docs because a caller who expects a clean video
//! will otherwise report it as a proxy bug.
//!
//! ## Task state is vendor state
//!
//! The handler keeps no table of tasks: the vendor's `POST /v2/videos/tasks` is
//! authoritative, and caching it here would invent a second source of truth that
//! goes stale the moment a task completes. Polling is therefore a pure
//! pass-through of the vendor's status.

mod handler;
mod request;
mod upstream;

pub use handler::*;
pub use request::*;
