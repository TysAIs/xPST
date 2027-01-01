//! The Rumble destination: partner API POST when keyed, honest manual handoff
//! otherwise.
//!
//! Rumble is a long-form video platform, and its upload API is **partner-gated**:
//! keys are issued to partners and there is no self-serve developer console
//! comparable to Meta's or Google's. Advertising Rumble as "ready" because a
//! config file mentions it is exactly the kind of claim this project refuses to
//! make, so this crate has two honest paths and states which one it used:
//!
//! * **`api`** — an `api_key` is configured. The rendition is POSTed to the
//!   partner endpoint (`api_url` — configurable because Rumble issues a
//!   per-partner URL) as `multipart/form-data`: the text fields `title`,
//!   `description` and `visibility`, and the file part `video` (`video/mp4`),
//!   with `Authorization: Bearer <api_key>`. The response's `id` / `video_id` /
//!   `slug` becomes the post id; `url` / `video_url` becomes the post URL, else
//!   `https://rumble.com/v{post_id}.html`. A response with no usable id is
//!   `RUMBLE_UPLOAD_UNVERIFIED` (not retryable, never a fake success). A
//!   transport error is `RUMBLE_UPLOAD_ERROR` (retryable).
//! * **`manual_handoff`** — no API key. The rendition is copied into
//!   `manual_handoff_dir` (default `~/.xpst/rumble-handoff`), a `<stem>.md`
//!   caption sidecar and a `<stem>.handoff.json` record are written, and the
//!   result reports a **handoff**: `success = false`, `RUMBLE_MANUAL_HANDOFF`,
//!   not retryable, with the exported paths and the Rumble upload page in
//!   `metadata["manual_handoff"]`. A handoff is not a publication, and the
//!   caller is told so in the error text. An export failure is
//!   `RUMBLE_MANUAL_HANDOFF` with the directory and the OS error, retryable.
//!
//! # Advertising rules
//!
//! * `integration` is `integration_uncertain` and `verified_live` is `false`
//!   until a maintainer records one successful live upload
//!   ([`LIVE_VERIFIED`] flipped to `true` after that upload is confirmed on the
//!   Rumble side). The capability document carries the same status from
//!   `xpst_core::content`, so CLI/MCP/HTTP cannot disagree.
//! * No duration or size ceiling is enforced: Rumble's limits are per-plan and
//!   the registry stores `None` rather than an invented number.
//! * Health makes no network call. It reports which path this destination would
//!   use; a manual handoff is a usable operating mode, not a fault, so
//!   `authenticated` and `session_valid` are both `true`.
//! * Delete is `PENDING`, never pretended: Rumble's partner API exposes no
//!   delete in the contract xPST relies on, so removing a video is a manual
//!   action in Rumble Studio.
//! * Visibility is the advisory row of `src/xpst/visibility.py`: a requested
//!   `private`/`unlisted` is not refused, it is advised (`VISIBILITY_UNSUPPORTED`)
//!   and the post goes out at the route's default `public`; an unknown level is
//!   refused by name (`VISIBILITY_UNAVAILABLE`).
//!
//! # Transport is a seam, and it is async
//!
//! [`Transport`] is implemented by the engine ([`http::HttpTransport`], a thin
//! mapping over `reqwest` that sends exactly one request per call) and by the
//! tests, which use a recording adapter so nothing here opens a socket. It is
//! async because a long-form rendition is a multi-megabyte multipart body: a
//! blocking send cannot be cancelled by `SIGINT`, a graceful shutdown or a
//! `tokio::time::timeout`.
//!
//! Out of scope for this crate: OAuth (there is none — the key is a bearer
//! token), the CLI, and anything that publishes for real. It produces requests
//! and interprets answers; it does not run a session. Wiring the adapter into
//! `xpst-publish` is the successor card.

pub mod capability;
pub mod error;
#[cfg(feature = "live-http")]
pub mod http;
pub mod limits;
pub mod media;
pub mod publish;
pub mod pyrepr;
pub mod transport;
pub mod visibility;

pub use capability::{
    declaration, manifest, provider_capabilities, CapabilityDeclaration, Manifest, MediaRequirement,
};
pub use error::{
    PublishOutcome, Refusal, INTEGRATION_UNCERTAIN, MODE_API, MODE_MANUAL_HANDOFF,
    RUMBLE_HANDOFF_CODE, RUMBLE_UPLOAD_CODE, RUMBLE_UPLOAD_UNVERIFIED_CODE,
};
#[cfg(feature = "live-http")]
pub use http::HttpTransport;
pub use limits::{split_caption, DEFAULT_TITLE, TITLE_MAX_CHARS};
pub use media::{MediaMeasurements, MediaSource};
pub use publish::{
    HandoffRecord, Health, HealthDetails, Mode, PublishRequest, Publisher, RumbleConfig,
    DEFAULT_API_URL, DEFAULT_HANDOFF_DIR, DEFAULT_UPLOAD_PAGE_URL, LIVE_VERIFIED,
    MANUAL_HANDOFF_METADATA_KEY,
};
pub use transport::{
    HttpRequest, HttpResponse, Method, MultipartFile, Transport, TransportError, TransportErrorKind,
};
pub use visibility::{
    advisory as visibility_advisory, plan_entry as visibility_plan_entry,
    receipt_entry as visibility_receipt_entry, refusal as visibility_refusal,
    support as visibility_support, VisibilityReceipt, REFUSED_VISIBILITY_STATE,
    VISIBILITY_UNAVAILABLE_CODE, VISIBILITY_UNSUPPORTED_CODE,
};
