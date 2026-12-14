//! Read-only live credential probes: one identity request per platform.
//!
//! The Rust engine had never made a live call. Before it may, it needs the
//! cheapest possible contact with reality: ask each platform *who is this
//! credential*, with a request that cannot publish, cannot change anything and
//! cannot renew a token.
//!
//! ## Two halves, one trait
//!
//! [`offline::OfflineProbe`] reproduces every verdict the shipped engine reaches
//! **before** a socket opens — missing credentials, disabled accounts, the local
//! source, TikTok's two independent capabilities — and reports a credentialed
//! provider as `unverified` rather than inventing a verdict.
//!
//! [`live::LiveProbe`] replaces that placeholder for the providers that have a
//! read-only identity endpoint, and keeps it for the ones that do not. Both are
//! [`crate::probe::offline::ProbeSource`] implementations, so the report
//! assembly cannot tell the difference and a test can drive either.
//!
//! ## Two properties that are structural, not conventions
//!
//! * **Nothing happens without an explicit opt-in.** Building plans reads local
//!   files; only [`run`] takes a [`transport::Transport`], and the caller
//!   constructs one solely behind its own `--live` flag.
//! * **No secret, cookie or account id can be printed.** Credentials live in
//!   [`secret::Secret`], which has no `Serialize` and redacts its `Debug`;
//!   requests are never printed (a Graph URL carries an id); transport errors are
//!   summarised without the URL.
//!
//! What it deliberately does not do: refresh a token, rewrite any file under
//! `~/.xpst`, follow a redirect into a login page, or retry. One attempt per
//! platform, and a refusal is reported as one.
//!
//! Credentials are read through the same two places the engine uses: the typed
//! account sections in `xpst-config` (`accounts.bluesky`, `accounts.mastodon`)
//! and the encrypted-file credential store those sections name. The store is
//! opened read-only — no keychain probe, no fallback-secret creation — so a probe
//! run never changes the profile it is inspecting. The one request that is not a
//! `GET` is Bluesky's `createSession`, because an app password cannot be sent as
//! a bearer token.
//!
//! ## Where this came from
//!
//! This module was the `xpst-verify` crate until M0.6. The crate's standalone
//! `xpst-verify` binary and its duplicate `oauth1.rs` are gone: the signer is
//! [`xpst_provider::oauth1::OAuth1Signer`], the one `xpst-provider-x` already
//! signs its publishing requests with, so there is a single RFC 5849
//! implementation in the workspace rather than two that can drift.
//!
//! ```
//! use xpst_auth::probe::{plans, report_lines};
//! let dir = std::path::Path::new("/nonexistent");
//! let planned = plans(dir); // Err: no config.yaml there
//! assert!(planned.is_err());
//! assert!(report_lines(&[]).contains("proven live: 0 of 0"));
//! ```

pub mod classify;
pub mod credentials;
pub mod identity;
pub mod live;
pub mod offline;
pub mod plan;
pub mod platform;
pub mod report;
pub mod secret;
pub mod transport;

use std::time::Duration;

pub use classify::{classify, Attempt, Context, Verdict};
pub use credentials::{plans, PlanError};
pub use identity::{
    execute, plan, CredentialInput, IdentityPlan, IdentityProbe, LIVE_CHECK_TIMEOUT_SECONDS,
};
pub use live::{LiveProbe, LIVE_PLATFORMS};
pub use offline::{OfflineProbe, ProbeSource, UNVERIFIED_ERROR};
pub use plan::{Action, Plan};
pub use platform::{Method, OAuth1Credential, Platform, Request};
pub use report::{plan_lines, PlatformReport, Report};
pub use secret::Secret;
pub use transport::{HttpTransport, Transport};

/// Execute the plans, at most one request per platform.
///
/// The loop is the retry policy: it is straight-line, so no plan can be sent
/// twice, and a transport failure ends that platform's turn.
#[must_use]
pub fn run(plans: Vec<Plan>, transport: &dyn Transport, timeout: Duration) -> Report {
    let mut results = Vec::with_capacity(plans.len());
    for plan in plans {
        let platform = plan.platform;
        match plan.action {
            Action::Decided(verdict) => results.push(PlatformReport {
                platform,
                verdict,
                note: None,
            }),
            Action::Call {
                request,
                refreshable,
                note,
            } => {
                let attempt = transport.send(&request, timeout);
                let verdict = classify(&attempt, Context::new(platform, refreshable));
                results.push(PlatformReport {
                    platform,
                    verdict,
                    note,
                });
            }
        }
    }
    Report { results }
}

/// Render a report from rows (used by callers and by tests that assert on
/// output without a transport).
#[must_use]
pub fn report_lines(rows: &[PlatformReport]) -> String {
    Report {
        results: rows.to_vec(),
    }
    .to_text()
}
