//! The auth crate: the truth table, the credential store, the acquisition flows
//! and the read-only live probes.
//!
//! xPST's most expensive historical bug class is a status surface that tells a
//! different story from the engine: an expired Instagram session reported as
//! `authenticated: true`, a healthy YouTube token demanding re-auth because it
//! had simply never been checked, a TikTok download source advertised as a
//! posting destination. Every one of those was a surface inventing a state
//! instead of reading it.
//!
//! ## The truth table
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
//! ## One auth crate (M0.6)
//!
//! Three crates used to share this ground, and two of them are gone:
//!
//! * `xpst-authflow` — the credential-acquisition flows (PKCE, loopback,
//!   headless paste, app password), the ban-risk registry and an Argon2id
//!   credential store. The flows and the registry are now [`flow`]; the
//!   Argon2id store is deleted (it wrote `credentials/` in an envelope the
//!   shipped Python engine cannot read, and no production profile ever used it)
//!   and the X OAuth 2.0 PKCE flow is deleted (X's canonical credential is the
//!   OAuth 1.0a quartet, plan §4.1).
//! * `xpst-verify` — the read-only live identity probes and a duplicate OAuth
//!   1.0a signer. The probes are now [`probe`]; the duplicate signer is deleted
//!   in favour of [`xpst_provider::oauth1::OAuth1Signer`].
//!
//! ## The credential store
//!
//! [`credentials::CredentialStore`] is the profile-path store: Fernet under a
//! scrypt-derived key, `0600`, proven to round-trip with the Python engine in
//! both directions. It is the only Rust store that touches
//! `<config dir>/credentials/`.
//!
//! The OS keychain is an **opt-in Cargo feature** (`os-keyring`, OFF by
//! default) that compiles [`flow::keychain`]. On Linux the keychain is
//! `keyring` 4.x's `v1` store — `zbus-secret-service-keyring-store` over
//! `zbus` 5, pure Rust — so it needs no `libdbus-1` development package, but it
//! does need a D-Bus session at run time; leaving it on by default would put a
//! D-Bus stack on every build of the workspace — and on every CI runner.
//!
//! ## Scope
//!
//! The truth table is deliberately read-only: nothing in [`canonical`],
//! [`badges`] or [`table`] refreshes a token, performs HTTP, mutates a
//! credential, or reads a clock — a caller supplies `now`. The flows prepare a
//! token request but do not send it; the probes send exactly one request and
//! never refresh. The row-by-row replay of the captured truth table was removed
//! with the parity harness (M0.2), so the canonical/badge/probe behaviour is
//! covered by this crate's own unit tests rather than by a capture of the
//! Python rows.

pub mod auth_path_risk;
pub mod badges;
pub mod canonical;
pub mod credential_health;
pub mod credentials;
mod facts;
pub mod flow;
pub mod probe;
pub mod refresh;
mod state;
mod table;
pub mod youtube_token;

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
pub use flow::{AuthFlowError, AuthMode, AuthPlatform, CredentialFlow, FlowKind, FlowSupport};
pub use probe::{OfflineProbe, ProbeSource, UNVERIFIED_ERROR};
pub use state::{Badge, BanRisk, Platform, ProviderState, Role, Severity, TokenState};
pub use table::{evaluate, BanRiskAdvisory, Verdict};
pub use youtube_token::{read_youtube_token, Migration, YOUTUBE_TOKEN_FILE, YOUTUBE_TOKEN_KEY};
