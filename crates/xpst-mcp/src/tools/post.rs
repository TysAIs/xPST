//! `xpst_post` — the manual publish tool, dry-run half.
//!
//! Ports `_handle_post()`'s `if dry_run:` branch. The document is built by
//! [`xpst_publish::dry_run_mcp`], the same composition root the CLI's
//! `post --dry-run` uses, so the two surfaces cannot disagree about a
//! destination's state — but they serve **different documents**, and this module
//! reproduces the tool's own shape rather than the CLI's (see
//! `xpst_publish::dry_run`'s table).
//!
//! **The live half stays a stub.** Without `"dry_run": true` the tool answers a
//! typed `not_implemented` naming the missing piece — the `DestinationPublisher`
//! adapters, tranche 5 — so an agent that forgets `dry_run` gets a refusal, never
//! a publish it cannot make. The tool is still `Consent::Mutating`, because the
//! live half posts to real accounts and the consent tier is a property of the
//! tool, not of one call.
//!
//! **Nothing here writes.** The limits ledger is opened through
//! `LimitsStore::empty_at` when the profile has none, and the gate is the
//! advisory path, so a dry run leaves `rate_limits.json`, `state.json` and
//! `schedule.json` untouched.

use serde_json::Value;

use xpst_publish::dry_run::{
    dry_run_mcp, mcp_invalid_overrides, mcp_nothing_to_post, DryRunContext,
};
use xpst_publish::request::PostRequest;
use xpst_surface::preflight::Host;

use crate::error::ToolError;

use super::ToolContext;

pub fn run(ctx: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let dry_run = arguments
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !dry_run {
        return Err(ToolError::NotImplemented {
            tool: "xpst_post",
            reason: "publishes through provider adapters, which are not ported; pass \
                     \"dry_run\": true for the plan",
        });
    }

    let request = match PostRequest::from_mcp(arguments) {
        Ok(Some(request)) => request,
        // The one shape the handler answers as a payload rather than an error.
        Ok(None) => return Ok(xpst_config::output::to_json(&mcp_nothing_to_post())),
        Err(error) => {
            return Ok(xpst_config::output::to_json(&mcp_invalid_overrides(
                &error.to_string(),
            )))
        }
    };

    let view = ctx.config()?;
    let config_dir = ctx.paths.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();
    let host = Host::new(view, &config_dir, &env);
    let now = xpst_publish::now(&env);
    let account = |platform: &str| {
        let handle = view.python_text(platform, "username");
        if handle.trim().is_empty() {
            "default".to_owned()
        } else {
            handle
        }
    };
    let context = DryRunContext {
        host: &host,
        config_dir: &config_dir,
        env: &env,
        now_ms: now.as_millisecond(),
        account: &account,
        now: now.to_zoned_datetime(jiff::tz::TimeZone::system()),
        // The tool passes neither knob, so it gets `PostPlanRequest`'s defaults:
        // transform plans AND the loudness pass.
        shape: xpst_publish::compose::PlanShape::MCP,
    };
    Ok(xpst_config::output::to_json(&dry_run_mcp(
        &context, &request,
    )))
}
