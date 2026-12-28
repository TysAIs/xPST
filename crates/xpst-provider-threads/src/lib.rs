//! Threads Graph publishing (M3).
//!
//! Publishing is the Meta Threads Graph API v1.0 container model: create a
//! media container, wait for Meta to fetch and process it (video only), then
//! publish it with `threads_publish`. This crate implements that sequence
//! against a [`Transport`] seam, so the logic is testable without a network and
//! reviewable as request shapes rather than as a client library.
//!
//! There is no permissively-licensed Rust crate that publishes to Threads, so
//! this is written from Meta's documentation and the Python reference
//! (`src/xpst/platforms/threads.py`) and owns its own correctness. The
//! decisions worth stating up front:
//!
//! * **Transport is a seam, and it is async.** [`Transport`] is implemented by
//!   the engine ([`http::HttpTransport`], a thin mapping over `reqwest` that
//!   sends exactly one request per call) and by the tests, which use a recording
//!   adapter so nothing here opens a socket. It is async because the container
//!   poll is a five-minute wait: a blocking sleep cannot be cancelled by
//!   `SIGINT`, a graceful shutdown or a `tokio::time::timeout`, and it pins a
//!   blocking-pool thread for the duration.
//! * **There is no upload endpoint.** The Threads API retrieves `video_url`
//!   from a public server; a local file can never be published. That is refused
//!   at preflight with the shared `THREADS_NEEDS_URL` code and sentence
//!   ([`capability`], [`limits::local_file_refusal`]) — before any request is
//!   made, never after a container exists.
//! * **Every answer is classified.** A login wall is an HTML 200, a throttle is
//!   sometimes only a numeric code (Meta's Business-Use-Case family), and
//!   "challenge required" needs a human — collapsing those into "failed" is how
//!   a user re-authenticates to fix a rate limit. See [`classify`].
//! * **Limits come from the shared tables.** Text 500 characters
//!   (`xpst_core::content::TEXT_LIMITS`), video ≤ 300 s and ≤ 1 GiB
//!   (`xpst_core::envelope`), 250 posts / 24 h
//!   (`docs/PLATFORM-CAPABILITY-MATRIX.md` §5). Each constant carries its
//!   source next to it.
//! * **The container poll is bounded and its timeout is `Unconfirmed`.** Meta's
//!   guidance is "no more than ~5 minutes"; the ladder is the Python
//!   reference's (first delay 2 s, doubling, capped at 60 s, 300 s total). A
//!   poll that runs out of budget leaves a valid container that has not been
//!   published, so the outcome is [`PublishError::Unconfirmed`] carrying the
//!   container id — not a failure that invites a second container.
//!
//! Out of scope for this crate: OAuth, the CLI, and anything that publishes for
//! real. It produces requests and interprets answers; it does not run a session.
//! Carousels and image posts are not exposed — the capability table does not
//! declare them for Threads, and a caller cannot ask for something the
//! declaration refuses.
//!
//! One outcome needs saying out loud, because it is neither success nor failure:
//! `threads_publish` creates the post and Meta gives it no idempotency key, so a
//! request that was written and whose answer was lost may have published. That
//! is [`PublishError::Unconfirmed`], carrying the container id, and
//! [`Publisher::resume_publish`] finishes the job by reading the container back
//! *before* publishing again.

pub mod capability;
pub mod classify;
pub mod error;
#[cfg(feature = "live-http")]
pub mod http;
pub mod limits;
pub mod media;
pub mod publish;
pub mod transport;

pub use capability::{
    declaration, local_video_refusal, provider_capabilities, CapabilityDeclaration,
    MediaRequirement,
};
pub use classify::{classify as classify_response, ResponseOutcome};
pub use error::{PublishError, Refusal, Stage};
#[cfg(feature = "live-http")]
pub use http::HttpTransport;
pub use media::{MediaMeasurements, MediaSource};
pub use publish::{
    fallback_permalink, safe_handle, Clock, ContainerState, Credentials, Endpoints, Identity,
    MediaReadback, Policy, PollPolicy, PublishReceipt, PublishRequest, Publisher, SystemClock,
    ThreadsPost, GRAPH_API_BASE, GRAPH_API_VERSION,
};
pub use transport::{
    HttpRequest, HttpResponse, Method, Transport, TransportError, TransportErrorKind,
};

// The shared vocabulary for the ambiguous outcome, re-exported so a caller does
// not have to name a second crate to describe what it got back.
pub use xpst_provider::{
    Candidate, CandidateKind, Operation, Platform, Reconciliation, Unconfirmed,
};
