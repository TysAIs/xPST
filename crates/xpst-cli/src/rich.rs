//! Terminal rendering — the CLI's name for `xpst_surface::wrap`.
//!
//! The wrapping, the console width and the startup log block live in
//! `xpst-surface` because the dashboard's startup block is rendered by the
//! shared server-launch code and `xpst-mcp` cannot depend on this crate. This
//! module keeps the CLI's call sites (`crate::rich::log_error`,
//! `crate::rich::print_error`) reading the same functions.

pub use xpst_surface::wrap::*;
