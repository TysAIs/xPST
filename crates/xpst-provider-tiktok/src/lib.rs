//! TikTok Content Posting API v2 publishing (M4): inbox drafts and audited
//! Direct Post.
//!
//! This crate implements the TikTok Content Posting API v2 protocol the Python
//! reference (`src/xpst/platforms/tiktok.py`) uses, against a [`Transport`]
//! seam, so the logic is testable without a network and reviewable as request
//! shapes rather than as a client library. There is no permissively-licensed
//! Rust crate that publishes to TikTok, so this is written from TikTok's
//! documentation and the Python reference and owns its own correctness.
//!
//! The decisions worth stating up front:
//!
//! * **Transport is a seam, and it is async.** [`Transport`] is implemented by
//!   the engine ([`http::HttpTransport`], a thin mapping over `reqwest` that
//!   sends exactly one request per call) and by the tests, which use a recording
//!   adapter so nothing here opens a socket. It is async because the status
//!   poll is a bounded wait and a video upload is a multi-megabyte body: a
//!   blocking sleep cannot be cancelled by `SIGINT`, a graceful shutdown or a
//!   `tokio::time::timeout`.
//! * **Privacy is validated before init, never downgraded.** The Direct Post
//!   route consults `POST /v2/post/publish/creator_info/query/` first. A
//!   requested visibility that the route cannot express (`unlisted`) or that
//!   the client is not offered (`private` on an unaudited client) is a
//!   [`Refusal`] with `TIKTOK_VISIBILITY_REFUSED` and **zero publish
//!   attempts**. A post that requested nothing uses `PUBLIC_TO_EVERYONE` when
//!   offered, else `SELF_ONLY` when offered, else the first sorted offered
//!   level — the Python reference's `_default_privacy_level`. The visibility
//!   table is the `tiktok` half of `src/xpst/visibility.py`, ported verbatim in
//!   [`visibility`].
//! * **Inbox drafts are honestly pending.** `POST /v2/post/publish/video/upload/`
//!   (`video.upload` scope) delivers a draft to the creator's TikTok inbox and
//!   publishes nothing; [`Publisher::upload_draft`] returns a [`DraftReceipt`]
//!   with the `publish_id` and the sentence "Draft delivered to TikTok — finish
//!   in the app", never a post id. A requested visibility is refused on the
//!   draft route, because a draft cannot honour it.
//! * **Delete is refused, not invented.** The Content Posting API has no delete
//!   endpoint (verified August 2026 in the Python reference's docstring). The
//!   Python uploader deletes through the `www.tiktok.com` web session (a cookie
//!   jar) or the browser publisher; this crate has no browser automation and no
//!   cookie transport, so [`Publisher::delete`] returns
//!   `DeleteOutcome::Unsupported` with `TIKTOK_DELETE_UNSUPPORTED` and sends
//!   nothing. `supports_delete` is `false` for the same reason.
//! * **Every answer is classified.** TikTok reports most failures inside a
//!   **200** response as `{"error": {"code": "…", "message": "…"}}`. A 401 or
//!   `access_token_invalid` is `TIKTOK_AUTH_EXPIRED`; a 429 or
//!   `rate_limit_exceeded` is `TIKTOK_RATE_LIMITED` carrying the declared
//!   `Retry-After` (header first, then the JSON envelope hint; numeric only);
//!   the unaudited-client markers are `TIKTOK_UNAUDITED_CLIENT`; a `spam_risk_*`
//!   code is `TIKTOK_POLICY_BLOCKED`. See [`classify`].
//! * **A lost answer after init is `Unconfirmed`.** `video/init` creates the
//!   publish container and returns its `publish_id`; from then on a lost
//!   upload or status answer may leave a post behind. That is
//!   [`PublishError::Unconfirmed`], carrying the `publish_id` and the
//!   `status/fetch` read-back, and [`Publisher::reconcile`] settles it before
//!   anything is retried. A status `FAIL` is terminal with TikTok's own
//!   `fail_reason`.
//! * **Limits come from the shared tables.** Caption 2,200 characters
//!   (`xpst_core::content::TEXT_LIMITS`), title 150 (`caption[:150]`), 6
//!   requests/minute, video ≤ 600 s and ≤ 1 GiB (`xpst_core::envelope`), and
//!   the `FILE_UPLOAD` chunk rules (5–64 MiB chunks, final chunk ≤ 128 MiB,
//!   1–1,000 chunks) from TikTok's Media Transfer Guide. Each constant carries
//!   its source next to it.
//! * **No browser automation.** The Python engine's `publish_mode: browser`
//!   route (Playwright against TikTok Studio) and its Zernio aggregator route
//!   are not part of this crate; the visibility registry still carries their
//!   rows so a caller can ask about them.
//!
//! Out of scope for this crate: OAuth (the token refresh flow), the CLI, and
//! anything that publishes for real. It produces requests and interprets
//! answers; it does not run a session. Wiring the adapter into `xpst-publish`
//! is the successor card.

pub mod capability;
pub mod classify;
pub mod error;
#[cfg(feature = "live-http")]
pub mod http;
pub mod limits;
pub mod media;
pub mod publish;
pub mod transport;
pub mod visibility;

pub use capability::{declaration, provider_capabilities, CapabilityDeclaration, MediaRequirement};
pub use classify::{classify as classify_response, ResponseOutcome};
pub use error::{PublishError, Refusal, Stage};
#[cfg(feature = "live-http")]
pub use http::HttpTransport;
pub use limits::ChunkPlan;
pub use media::{MediaMeasurements, MediaSource};
pub use publish::{
    public_url_refusal, read_publish_status, Clock, Credentials, DraftReceipt, Endpoints, Identity,
    Policy, PollPolicy, PublishReceipt, PublishRequest, PublishStatus, Publisher, SystemClock,
    DRAFT_PENDING_MESSAGE, FAILED_STATUSES, FOLLOWER_FIELDS, IDENTITY_FIELDS, JSON_CONTENT_TYPE,
    PROCESSING_STATUSES, PUBLISHED_STATUSES, TIKTOK_API_BASE,
};
pub use transport::{
    HttpRequest, HttpResponse, Method, Transport, TransportError, TransportErrorKind,
};
pub use visibility::{
    plan_entry, receipt_entry, refusal as visibility_refusal, support as visibility_support, Route,
    VisibilityPlan, VisibilityReceipt, TIKTOK_VISIBILITY_REFUSED,
};

// The shared vocabulary for the ambiguous outcome, re-exported so a caller does
// not have to name a second crate to describe what it got back.
pub use xpst_provider::{
    Candidate, CandidateKind, Operation, Platform, Reconciliation, Unconfirmed,
};
