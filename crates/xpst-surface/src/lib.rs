//! Payload builders shared by the CLI and the MCP server.
//!
//! `xpst-cli` depends on `xpst-mcp` (it serves the MCP surface from
//! `xpst mcp start`), so the MCP crate can never depend on the CLI. Every
//! document both surfaces serve therefore lives here, below both of them:
//! one implementation, two renderers, no second copy to drift.
//!
//! Nothing in this crate opens a socket, prompts a human, or invents a value it
//! could not read. A missing store is reported as missing, never as an empty
//! success.
//!
//! The one exception is [`net_guard`], which is a *guard* rather than a payload
//! builder: it resolves a hostname to decide whether a URL may be fetched at
//! all, and it never fetches anything itself. It lives here because the CLI's
//! `kb add` and the MCP server both need it, and `xpst-mcp` cannot be depended
//! on by the CLI.

/// Serialises the tests that mutate the process environment.
///
/// `ytdlp`'s resolver and `health`'s source rows both read `XPST_YTDLP_PATH`,
/// `PATH` and `XPST_PYTHON` from the process, and a test that pins them has to
/// write them. A per-test mutex only serialises a test against itself; this one
/// is shared by every test in the crate that touches those variables, so a
/// parallel run cannot observe another test's temporary environment.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub mod analytics;
pub mod auth_facts;
pub mod auth_status;
pub mod best_time;
pub mod bio;
pub mod bootstrap;
pub mod byo;
pub mod capabilities;
pub mod catalog;
pub mod chat;
pub mod config_save;
pub mod config_view;
pub mod content_request;
pub mod cross_post;
pub mod dashboard;
pub mod disconnect;
pub mod followers;
pub mod generate;
pub mod health;
pub mod isotime;
pub mod kb;
pub mod kb_store;
pub mod messenger_rules;
pub mod net;
pub mod net_guard;
pub mod paths;
pub mod preflight;
pub mod provider_status;
pub mod publish_job;
pub mod quota;
pub mod readiness;
pub mod schedule;
pub mod security;
pub mod server_launch;
pub mod session_health;
pub mod setup_transaction;
pub mod stream;
pub mod transcript;
pub mod wrap;
pub mod ytdlp;
