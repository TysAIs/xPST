//! `xpst_health` — the connectivity report over MCP.
//!
//! Ports `_handle_health()`: `engine.check_health(include_platforms=False)` plus
//! the canonical auth table, the persisted cooldown view and — unlike the CLI —
//! **no** `sessions` or `network` block. The Python handler assembles
//! `sources`, `platforms`, `circuit_breakers`, `state`, `quotas` and
//! `rate_limit_cooldowns`; the CLI's `health` adds `sessions` and `network` on
//! top. The two documents are deliberately different, so this module projects
//! the shared builder rather than serving the CLI's payload.
//!
//! The Python handler renders with `json.dumps(health, indent=2, default=str)`,
//! so the registry row is [`Render::Pretty`](crate::registry::Render).
//!
//! Platform auth comes from the canonical collector, so this tool cannot answer
//! a different verdict than `xpst_auth_status` for the same account (one fact,
//! one answer — `tests/test_status_surface_agreement.py`). A provider that HOLDS
//! a credential is reported `unverified` rather than probed: the Rust engine has
//! no live transport yet, and inventing a verdict is the bug this surface exists
//! to prevent.

use jiff::Timestamp;
use serde_json::Value;

use crate::error::ToolError;

use super::ToolContext;

pub fn run(ctx: &ToolContext, _arguments: &Value) -> Result<Value, ToolError> {
    let view = ctx.config()?;
    let dir = view.config_dir().to_path_buf();
    let now = Timestamp::now().as_second() as f64;
    // A read-only server converges the quota ledger in memory but never writes
    // it back, so `XPST_MCP_READONLY=1` leaves `quotas.json` untouched.
    let payload = if ctx.is_read_only() {
        xpst_surface::health::build_read_only(view, &dir, now)
    } else {
        xpst_surface::health::build(view, &dir, now)
    };

    // The MCP document is the CLI's minus the two blocks the Python handler
    // never adds. Dropping them here (rather than building a second document)
    // keeps one implementation of every block that IS shared.
    let mut payload = payload;
    if let Some(map) = payload.as_object_mut() {
        map.remove("sessions");
        map.remove("network");
    }
    Ok(payload)
}
