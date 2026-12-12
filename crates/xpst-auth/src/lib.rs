//! The auth / readiness TRUTH TABLE for the Rust engine (P1).
//!
//! xPST's most expensive historical bug class is a status surface that tells a
//! different story from the engine: an expired Instagram session reported as
//! `authenticated: true`, a healthy YouTube token demanding re-auth because it
//! had simply never been checked, a TikTok download source advertised as a
//! posting destination. Every one of those was a surface inventing a state
//! instead of reading it.
//!
//! This crate makes the states and the transitions between them typed data:
//!
//! * [`ProviderState`] — the canonical per-role verdict;
//! * [`TokenState`] / [`Badge`] — the credential truth and what a human sees;
//! * [`BanRisk`] / [`Severity`] — the advisory for an unofficial auth path;
//! * [`PlatformInput`] — the config-shaped facts (credential PRESENCE flags and
//!   a probe verdict) the table is allowed to depend on;
//! * [`evaluate`] — the pure function that maps one provider's facts onto all
//!   of the above.
//!
//! [`canonical`] renders the payload every surface serves
//! (`provider_truth.build_canonical_status`), [`badges`] derives the badge
//! fields (`token_state.derive_token_state`), [`probe`] supplies the live
//! verdicts (fakeable, offline by default) and [`auth_path_risk`] is the
//! ban-risk registry. Together they are `xpst doctor --json`'s auth half.
//!
//! Scope is deliberately read-only. Nothing here refreshes a token, performs
//! HTTP, mutates a credential, or reads a clock — a caller supplies `now`. The
//! Python engine remains the executable specification until the phase that
//! owns the probes lands. The row-by-row replay of the captured truth table
//! (`tests/fixture_parity.rs`, over `tests/fixtures/auth_truth_table.json` from
//! `scripts/capture_auth_truth_table.py`) was removed with the parity harness
//! (M0.2), so the canonical/badge/probe behaviour is now covered by this crate's
//! own unit tests rather than by a capture of the Python rows.

pub mod auth_path_risk;
pub mod badges;
pub mod canonical;
pub mod credential_health;
pub mod credentials;
mod facts;
pub mod probe;
pub mod refresh;
mod state;
mod table;

pub use auth_path_risk::{
    acknowledgement_for, auth_path_risk, read_acknowledgements, unofficial_path, AuthPathRisk,
    UnofficialAuthPath, ACK_FILE_NAME, ACK_FILE_VERSION, UNOFFICIAL_AUTH_PATHS,
};
pub use badges::{
    attach_badge_truth, badge_label, derive_token_state, humanize_seconds, iso_timestamp,
    token_metadata, BadgeTruth, RefreshRecord, TokenMetadata, BADGE_FIELD_NAMES,
    EXPIRING_WINDOW_SECONDS, MAX_CHECK_AGE_SECONDS, PLATFORM_ORDER, REAUTH_WINDOW_SECONDS,
    REFRESH_FAILURE_TTL_SECONDS,
};
pub use canonical::{
    build_canonical_status, posting_truth, with_posting_truth, PostingTruth, ProviderFacts,
    ProviderProbe,
};
pub use credential_health::{
    build_credential_health, build_credential_health_with, ATTENTION_HORIZON_DAYS,
};
#[doc(hidden)]
pub use credentials::seal_deterministic;
pub use credentials::{CredentialStore, ReadError, SALT_FILE, SECRET_FILE};
pub use facts::{CredentialFacts, PlatformInput, ProbeClass, ProbeDetails, ProbeResult};
pub use probe::{OfflineProbe, ProbeSource, UNVERIFIED_ERROR};
pub use state::{Badge, BanRisk, Platform, ProviderState, Role, Severity, TokenState};
pub use table::{evaluate, BanRiskAdvisory, Verdict};
