//! Engine orchestration: pipeline, retry ownership, cooldowns (P2+).
//!
//! P0 scope: this crate exists so the workspace shape from
//! `docs/PROPOSAL-RUST-REBUILD.md` §2 compiles and is reviewable. No behavior is
//! declared here until the phase that owns it lands a test for it.
//!
//! Declared so far: the content vocabulary and the per-destination video format
//! envelopes ([`content`], [`envelope`]), the ingest specs a file is measured
//! against ([`ingest`]), and the per-destination publish decision that consumes
//! them ([`plan`]) — all ported from `src/xpst/content.py`,
//! `src/xpst/media/specs.py` and `src/xpst/services/route_plan.py`, and were
//! pinned row-by-row by `tests/content_parity.rs` and `tests/plan_parity.rs`
//! against fixtures captured by running the Python functions. Both tests and
//! their fixtures were removed with the parity harness (M0.2); the tables are
//! frozen with the Python tree and reviewed by hand from here on.

pub mod content;
pub mod envelope;
pub mod errors;
pub mod ingest;
pub mod json;
pub mod plan;
pub mod preflight;
pub mod visibility;
