//! Commands the Rust engine actually implements.
//!
//! The list lives in [`crate::implemented::IMPLEMENTED`] — one table that
//! `dispatch` reads. The generated parity ledger that also read it was removed
//! with the parity harness (M0.2), so the table is now the only record.
//!
//! Everything else in the tree is declared-but-unimplemented and answers with
//! `not implemented in the Rust engine yet` (see `crate::not_implemented`).
//!
//! # Scope
//!
//! Only cross-poster commands live here. The knowledge base and its store, live
//! chat and stream relay, the link-in-bio page, the caption generator,
//! transcript lookup, the Messenger auto-replier and the Python plugin
//! inventory were removed in M0.4. Their command *paths* still exist in the
//! frozen Click manifest, so `xpst kb query` still parses and answers the
//! ordinary `NOT_IMPLEMENTED` document — the tree keeps answering to every
//! documented path, it just no longer carries a second product's behaviour.

pub mod analytics;
pub mod api_token;
pub mod app;
pub mod auth;
pub mod auth_status;
pub mod backfill;
pub mod best_time;
pub mod bootstrap;
pub mod byo;
pub mod capabilities;
pub mod config;
pub mod config_view;
pub mod connect;
pub mod delete;
pub mod devices;
pub mod diagnostics;
pub mod disconnect;
pub mod doctor;
pub mod failures;
pub mod failures_retry;
pub mod followers;
pub mod health;
pub mod logs;
pub mod mcp;
pub mod media;
pub mod pidfile;
pub mod post;
pub mod preflight;
pub mod provider_status;
pub mod providers;
pub mod quota;
pub mod readiness;
pub mod refresh_tokens;
pub mod run;
pub mod schedule;
pub mod schedule_run;
pub mod security;
pub mod serve;
pub mod setup;
pub mod setup_transaction;
pub mod state;
pub mod status;
pub mod update;
pub mod updates;
pub mod version;
pub mod watch;
pub mod wizard;
