//! `xpst_followers` — follower counts per platform from the stored snapshots.
//!
//! Ports `_handle_followers()`: `AnalyticsStore(config.config_dir / "analytics.db")`,
//! `latest_followers()`, then `follower_history(platform, limit=7)` per platform
//! for the growth figure. The payload is `indent=2`.
//!
//! `AnalyticsStore.__init__` creates the ledger and applies the schema, so a
//! fresh profile answers zeroes rather than an error — the same thing
//! `xpst_store::Store::open` does here. Under `XPST_MCP_READONLY=1` the ledger is
//! opened read-only instead: a missing file answers the same zeroes without
//! creating one, because a read-only server must not write the profile.

use serde_json::Value;

use crate::error::ToolError;

use super::ToolContext;

pub fn run(ctx: &ToolContext, _arguments: &Value) -> Result<Value, ToolError> {
    let db = ctx.paths.config_dir().join("analytics.db");
    xpst_surface::followers::payload(&db, ctx.is_read_only())
        .map(|payload| xpst_config::output::to_json(&payload))
        .map_err(|detail| ToolError::Malformed {
            kind: "analytics ledger",
            path: db.display().to_string(),
            detail,
        })
}
