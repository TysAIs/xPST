//! Rich-compatible rendering — the CLI's name for `xpst_surface::wrap`.
//!
//! The algorithms (word wrapping, cell widths, the `RichHandler` log block)
//! live in `xpst-surface` because the dashboard's startup block is rendered by
//! the shared server-launch code and `xpst-mcp` cannot depend on this crate.
//! This module keeps the CLI's existing call sites (`crate::rich::log_error`,
//! `crate::rich::print_error`) reading the same functions.
//!
//! See `xpst_surface::wrap` for the port notes and the named divergences.

pub use xpst_surface::wrap::*;
