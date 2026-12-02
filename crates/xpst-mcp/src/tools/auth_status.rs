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

use std::collections::BTreeMap;
use std::time::Duration;

use jiff::Timestamp;
use serde_json::Value;
use xpst_auth::Platform;
use xpst_surface::auth_status::{self, Surface};
use xpst_surface::config_view::ConfigView;
use xpst_verify::identity::CredentialInput;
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
        inputs: credential_inputs(view, &dir),
    };
    Ok(auth_status::build(view, &dir, now, &probe, Surface::Mcp))
}

/// The credential facts the identity planner reads, per platform.
///
/// The same builder the CLI uses, so the two surfaces cannot disagree about
/// which credential exists.
fn credential_inputs(
    view: &ConfigView,
    dir: &std::path::Path,
) -> BTreeMap<Platform, CredentialInput> {
    let mut inputs = BTreeMap::new();
    for platform in Platform::ALL {
        let name = platform.as_str();
        let path = |field: &str| {
            let value = view.text_or_empty(name, field);
            if value.is_empty() {
                None
            } else {
                Some(xpst_surface::auth_facts::expand_home_path(&value))
            }
        };
        let text = |field: &str| {
            let value = view.text_or_empty(name, field).trim().to_string();
            if value.is_empty() {
                None
            } else {
                Some(value)
            }
        };
        inputs.insert(
            platform,
            CredentialInput {
                enabled: if platform == Platform::Local {
                    true
                } else {
                    view.truthy(name, "enabled")
                },
                auth_mode: view.python_text(name, "auth_mode"),
                token_file: path("token_file").or_else(|| {
                    (platform == Platform::YouTube)
                        .then(|| dir.join("credentials").join("youtube_token.json"))
                }),
                cookies_file: path("cookies_file"),
                session_file: path("session_file"),
                bearer_token: text("bearer_token"),
                graph_access_token: text("graph_access_token"),
                graph_ig_user_id: text("graph_ig_user_id"),
                bluesky_identifier: text("identifier"),
                bluesky_service: text("service"),
            },
        );
    }
    inputs
}
