//! `xpst_auth_status` — the live authentication report over MCP.
//!
//! Ports `_handle_auth_status()`: the same live collector the CLI uses, so an
//! agent asking "is this account usable?" gets the honest badge plus the
//! timestamp it was derived from. A platform xPST cannot prove is reported
//! `unknown`/`needs_reauth` — never as connected.
//!
//! **The document is not the CLI's.** The tool orders platforms by
//! `token_state.PLATFORM_ORDER`, adds `auto_reply` to Messenger, omits the
//! CLI's `providers`/`roles` aliases and labels the store
//! `"File Storage (encrypted fallback)"`. Both are reproduced by
//! [`xpst_surface::auth_status`] from one builder.
//!
//! The Python handler renders with `json.dumps(result, indent=2, default=str)`,
//! so the registry row is [`Render::Pretty`](crate::registry::Render).
//!
//! **This tool opens a socket.** It is the first one in the Rust engine that
//! does: one identity request per platform, no retries, no token refresh. A
//! credential shape the read-only endpoint cannot use (a browser cookie
//! session) is `unsupported`, and a provider with no identity endpoint keeps the
//! honest `unverified` placeholder.

use std::time::Duration;

use jiff::Timestamp;
use serde_json::Value;
use xpst_surface::auth_status::{self, Surface};
use xpst_verify::live_probe::LiveProbe;
use xpst_verify::{HttpTransport, Transport};

use crate::error::ToolError;

use super::ToolContext;

pub fn run(ctx: &ToolContext, _arguments: &Value) -> Result<Value, ToolError> {
    let view = ctx.config()?;
    let dir = view.config_dir().to_path_buf();
    let now = Timestamp::now().as_second() as f64;

    let transport = HttpTransport::new();
    let probe = LiveProbe {
        config_dir: &dir,
        transport: Some(&transport as &dyn Transport),
        timeout: Duration::from_secs(xpst_verify::LIVE_CHECK_TIMEOUT_SECONDS),
        now,
        ytdlp_path: xpst_surface::ytdlp::resolve_ytdlp_path(),
        // The same builder the CLI uses, so the two surfaces cannot disagree
        // about which credential exists.
        inputs: xpst_surface::auth_facts::credential_inputs(view, &dir),
    };
    Ok(auth_status::build(view, &dir, now, &probe, Surface::Mcp))
}
