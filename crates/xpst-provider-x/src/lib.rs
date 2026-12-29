//! X destination (P2): chunked media upload, post creation, cost preflight and
//! the cross-account duplicate rule.
//!
//! This is the first slice of the Rust rebuild that spends money, so the design
//! is shaped by that:
//!
//! * **A transport seam, not an HTTP client in the logic.** Every request is
//!   data ([`transport::Request`]) sent through [`Transport`]. Tests drive the
//!   whole publishing path with a fake and never dial out, and the live client
//!   lives behind that seam in [`http`] — it maps the request onto the wire and
//!   does nothing else.
//! * **Cost is computed before the send, and cumulatively.** [`XPublisher::preflight`]
//!   prices each planned post, flags the ones carrying a URL (the $0.200 tier
//!   against $0.015), and refuses on cost only when the caller set a
//!   [`CostCap`]. The cap is compared against what the publisher has *already*
//!   spent plus this post, so a batch cannot spend an unbounded multiple of its
//!   ceiling. It never strips a link to fit a budget.
//! * **Duplicates are refused at the boundary.** The same asset going to a
//!   second X account is refused with `X_DUPLICATE_ACROSS_ACCOUNTS` under the
//!   documented policy, before any bytes move.
//! * **Errors carry the number.** Over-length text is refused with its measured
//!   weighted count, a 429 with the epoch second the limit lifts, a 401 as
//!   [`XError::needs_reauth`], code `187` as a duplicate, code `135` as clock
//!   skew — never as success.
//!
//! # The protocol is X API v2
//!
//! The v1.1 `upload.twitter.com/1.1/media/upload.json` endpoint was sunset, so
//! every media call targets `https://api.x.com/2`:
//! `POST /2/media/upload/initialize` (JSON, with `media_category`),
//! `POST /2/media/upload/{id}/append` (multipart, 5 MiB segments),
//! `POST /2/media/upload/{id}/finalize`, `GET /2/media/upload?command=STATUS`,
//! then `POST /2/tweets` with `media.media_ids`. Signing stays canonical OAuth
//! 1.0a User Context ([`xpst_provider::oauth1::OAuth1Signer`]).
//!
//! The text limit (280) is read from `xpst_core::content::TEXT_LIMITS`, the same
//! table the Python preflight reads, rather than duplicated here — but the
//! *measurement* is X's weighted one ([`text::weighted_length`]), not a
//! character count.
//!
//! Not in this slice: live posting, OAuth UI, the CLI, and durable ledger
//! storage (that lands with `xpst-store`; [`PublicationLedger::from_entries`] is
//! the seam).

pub mod client;
pub mod cost;
pub mod delete;
pub mod duplicate;
pub mod error;
#[cfg(feature = "live-http")]
pub mod http;
pub mod media;
pub mod preflight;
pub mod readback;
pub mod request;
pub mod shapes;
pub mod text;
pub mod transport;

pub use client::{
    Clock, Endpoints, Published, SystemClock, SystemWait, Wait, XPublisher, MAX_POLL_WAIT_SECS,
    MAX_PROCESSING_POLLS, MAX_SEGMENT_RETRIES, MIN_POLL_WAIT_SECS,
};
pub use cost::{Cost, CostCap, MICROS_PER_POST, MICROS_PER_POST_WITH_URL};
pub use delete::{classify_delete, classify_delete_response, DeleteOutcome};
pub use duplicate::{
    DuplicateConflict, DuplicatePolicy, PublicationLedger, PublishedEntry, CROSS_ACCOUNT_CODE,
};
pub use error::{rate_limit_retry_after_ms, XError};
#[cfg(feature = "live-http")]
pub use http::HttpTransport;
pub use media::{
    Media, MediaCategory, MediaReader, MediaSource, MAX_GIF_BYTES, MAX_IMAGES_PER_TWEET,
    MAX_IMAGE_BYTES, MAX_VIDEO_BYTES, MAX_VIDEO_DURATION_SECONDS, MEDIA_CHUNK_BYTES,
};
pub use readback::{classify_readback, classify_readback_response, is_valid_tweet_id, Readback};
// The OAuth 1.0a signer is `xpst-provider`'s (M0.6): one RFC 5849
// implementation shared with the read-only identity probe.
pub use preflight::{x_text_limit, PlanDecision, PostPlan, PreflightReport, Refusal};
pub use request::PublishRequest;
pub use text::{weighted_length, URL_WEIGHT};
pub use transport::{Body, Method, Multipart, Request, Response, Transport, TransportError};
pub use xpst_provider::oauth1::{Credentials, OAuth1Signer};
