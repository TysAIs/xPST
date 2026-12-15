//! The publish composition root: one request → the ported decisions → the
//! pipeline's plan/confirm.
//!
//! Parity targets: `src/xpst/cli.py::post` (the `--dry-run` branch) and
//! `src/xpst/mcp/server.py::_handle_post` (the `dry_run` branch).
//!
//! Why this crate exists (`docs/technical/rust-provider-integration-design.md`
//! §5.1): `xpst-cli` depends on `xpst-mcp`, so anything both surfaces need must
//! live **below** both of them, and `xpst-surface` must stay the pure
//! payload-builder crate. The composition — a request turned into the ported
//! decisions and then into the pipeline's `plan`/`confirm` — is neither a
//! payload nor a CLI concern, so it gets its own crate.
//!
//! **Nothing here publishes.** Tranche 4 stops before any adapter: the crate
//! depends on `xpst-pipeline` for the plan → confirm → publish loop but
//! registers no [`xpst_pipeline::provider::DestinationPublisher`], so a
//! `publish` call would answer `NoPublisher` rather than reach a platform. The
//! dry run calls `plan` and `confirm` only, and the gate it hands the pipeline
//! is never consulted (a test pins that).
//!
//! **Reuse, never re-derive.** Every decision in the document comes from the
//! crate that already owns it and was byte-compared against the Python engine
//! before the parity harness was removed in M0.2:
//!
//! * the route plan and the per-destination ingest verdict — `xpst-core`'s
//!   `preflight` assembly, driven by `xpst-surface::preflight::Host` (config,
//!   credential store, quota ledger, ffprobe, ban-risk registry);
//! * the content verdict — `xpst-surface::content_request`;
//! * the visibility grid — `xpst-core::visibility`;
//! * the posting window — [`window`], a port of `xpst.anti_bot`'s
//!   `should_post_now` / `next_posting_time`.
//!
//! A second implementation of any of them is the defect this crate exists to
//! avoid, so the modules here only *compose*.

#![forbid(unsafe_code)]

pub mod batch;
pub mod bidirectional;
pub mod bluesky;
pub mod candidates;
pub mod compose;
pub mod defer;
pub mod delete;
pub mod dry_run;
pub mod gate;
pub mod guard;
pub mod instagram;
pub mod live;
pub mod report;
pub mod request;
pub mod state_sink;
pub mod window;
pub mod x;
pub mod youtube;

pub use batch::{aggregate_batch_exit_code, batch_outcome, post_exit_code, BatchResult, Row};
pub use bluesky::{live_publisher, AdapterError, BlueskyPublisher, PLATFORM as BLUESKY_PLATFORM};
pub use compose::{Composition, ConfirmedSummary, DryRunGate, Unavailable};
pub use defer::{defer_manual_post, paused_verdict, DeferContext, WindowVerdict};
pub use delete::{
    confirmation_refusal, delete_and_settle, from_bluesky, from_instagram, from_x, from_youtube,
    settle_local, CanonicalDeleteOutcome, DeleteRefusal, LiveDeleter, LocalDeleteOutcome,
    DELETE_CONFIRMATION_REQUIRED, DELETE_NOT_CONFIGURED,
};
pub use dry_run::{dry_run_cli, dry_run_mcp, DryRunContext};
pub use gate::{DualLedgerGate, RecordedHit};
pub use guard::{
    live_delete_guard, live_delete_guard_for, live_delete_guard_with, live_guard, live_guard_for,
    live_guard_with, pause_reason, LiveGuard, LiveOperation, ALLOW_LIVE_PUBLISH_ENV,
    LIVE_PUBLISH_DISABLED, POSTING_PAUSED,
};
pub use instagram::InstagramPublisherAdapter;
pub use live::{publish_live, LiveContext, LiveOutcome, PUBLISHABLE};
pub use report::{live_cli, live_exit_code, live_mcp};
pub use request::{CliArguments, PostRequest, UsageError};
pub use state_sink::StateDocumentSink;
pub use window::{deferral_note, DeferralNote, PostingWindow};
pub use x::XPublisherAdapter;
pub use youtube::YouTubePublisher;

/// The clock a dry run reads, with the shipped `XPST_NOW_MS` override.
///
/// `publish_jobs._env_now_ms` already honours `XPST_NOW_MS` (milliseconds since
/// the Unix epoch) so a test can pin the clock, and `xpst.anti_bot`'s
/// `_get_local_time` reads the same variable — the posting window is the one
/// decision in the dry run that depends on the wall clock, so a fixture that
/// recorded it had to pin the instant rather than hope the capture ran at the
/// right hour (the fixture was removed with the parity harness in M0.2). Both
/// surfaces call this instead of `Timestamp::now()` so the
/// override reaches the window, the limits ledger and the pipeline together.
///
/// Unset or unparseable means the real clock, exactly as Python's
/// `int(override)` fallback does.
#[must_use]
pub fn now(env: &dyn Fn(&str) -> Option<String>) -> jiff::Timestamp {
    env("XPST_NOW_MS")
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
        .unwrap_or_else(jiff::Timestamp::now)
}
