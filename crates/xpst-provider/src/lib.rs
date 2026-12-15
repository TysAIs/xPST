//! Provider trait, registry and the capability truth table as data (P1).
//!
//! P0 scope: this crate exists so the workspace shape from
//! `docs/PROPOSAL-RUST-REBUILD.md` §2 compiles and is reviewable.
//!
//! Declared so far:
//!
//! * [`contract`] — the canonical [`contract::DestinationPublisher`] trait and
//!   its vocabulary. This is the boundary every destination adapter implements
//!   from M1 onward; `xpst-pipeline::provider::DestinationPublisher` stays in
//!   place until the engine merge retires it, so both compile side by side.
//! * [`unconfirmed`] — the shared vocabulary for a publish outcome that is
//!   neither success nor failure. It lives here rather than in one provider
//!   because every provider has the same ambiguity — a request written and an
//!   answer lost — and each provider inventing its own spelling for it is how
//!   the duplicate-post defect this type exists to prevent happened twice.
//! * [`oauth1`] — the one OAuth 1.0a signer in the workspace.
//! * [`http`] — the shared HTTP policy: timeouts, redirects, redaction,
//!   `Retry-After`.
//! * [`response_shape`] — documented response shapes, so a fake transport cannot
//!   invent success.

pub mod contract;
pub mod http;
pub mod oauth1;
pub mod response_shape;
pub mod unconfirmed;
pub mod url;

pub use contract::{
    AccessClass, ContentKind, DeleteOutcome, DeleteReport, DestinationPublisher, FailureClass,
    MediaAttachment, MediaProbe, MediaSourceRef, MediaTransportRule, ModalityCapability,
    PlatformId, ProviderCapabilities, ProviderOutcome, PublishIntent, ReconcileOutcome, Refusal,
    RefusalCode, VideoMode, Visibility,
};
pub use http::{
    form_encode, query_encode, redact_text, redact_url, retry_after, truncate_on_char_boundary,
    user_agent, BlockingHttpAdapter, ClientConfig, HttpAdapter, HttpFailure, HttpFailureKind,
    HttpMethod, PreparedRequest, PreparedResponse, Proxy, Redirects, Retries, RetryAfter, Tls,
    DEFAULT_READ_TIMEOUT, MAX_RESPONSE_BYTES,
};
pub use oauth1::{Credentials, OAuth1Credentials, OAuth1Signer};
pub use response_shape::{is_empty_body, shape_for, BodyShape, EndpointShape, ShapeViolation};
pub use unconfirmed::{Candidate, CandidateKind, Operation, Platform, Reconciliation, Unconfirmed};
pub use url::{validate_public_media_url, PUBLIC_URL_INVALID_CODE};

/// Test doubles for the contract, behind `test-support` (or `cfg(test)`).
///
/// A provider crate's tests need a `DestinationPublisher` that answers from a
/// script, and every crate inventing its own is how two fakes come to disagree
/// about what the trait means. [`testing::FakePublisher`] is the one.
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
