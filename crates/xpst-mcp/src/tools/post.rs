//! `xpst_post` — the manual publish tool.
//!
//! Ports `_handle_post()`: the `dry_run` branch serves
//! [`xpst_publish::dry_run_mcp`], the live branch drives the same composition
//! root the CLI's `post` uses and serves [`xpst_publish::live_mcp`].
//!
//! **The tool's document is not the CLI's.** `results.<p>` is the whole
//! `UploadResult` (`asdict`), the caption is the whole body rather than an
//! 80-character preview, `target_source` is present, and `quota_blocked` is
//! always there. See `xpst_publish::report`'s table.
//!
//! **The tool is `Consent::Mutating`** because the live half posts to real
//! accounts; the consent tier is a property of the tool, not of one call. A
//! `dry_run` call is still refused by the default scenario's mutation guard
//! unless `XPST_MCP_ALLOW_MUTATIONS=1`, exactly as before.
//!
//! **Nothing here writes on a dry run.** The limits ledger is opened through
//! `LimitsStore::empty_at` when the profile has none, and the gate is the
//! advisory path, so a dry run leaves `rate_limits.json`, `state.json` and
//! `schedule.json` untouched. A live run writes all three through the same
//! crates the CLI does.

use serde_json::Value;

use xpst_publish::dry_run::{
    dry_run_mcp, mcp_invalid_overrides, mcp_nothing_to_post, DryRunContext,
};
use xpst_publish::live::{publish_live_with, LiveContext, LiveOutcome};
use xpst_publish::report::live_mcp;
use xpst_publish::request::PostRequest;
use xpst_surface::preflight::Host;

use crate::error::ToolError;

use super::ToolContext;

pub fn run(ctx: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let dry_run = arguments
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);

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

    if dry_run {
        let context = DryRunContext {
            host: &host,
            config_dir: &config_dir,
            env: &env,
            now_ms: now.as_millisecond(),
            account: &account,
            now: now.to_zoned_datetime(xpst_publish::window::local_zone()),
            // The tool passes neither knob, so it gets `PostPlanRequest`'s
            // defaults: transform plans AND the loudness pass.
            shape: xpst_publish::compose::PlanShape::MCP,
        };
        return Ok(xpst_config::output::to_json(&dry_run_mcp(
            &context, &request,
        )));
    }

    // ── The live half ──────────────────────────────────────────────────────
    let owner = format!("xpst-mcp:{}", std::process::id());
    let context = LiveContext {
        host: &host,
        config_dir: &config_dir,
        env: &env,
        now_ms: now.as_millisecond(),
        now: now.to_zoned_datetime(xpst_publish::window::local_zone()),
        account: &account,
        owner: &owner,
        shape: xpst_publish::compose::PlanShape::MCP,
    };

    // The adapter is built on first use — after the window and after the plan —
    // so a missing credential is the uploader's own `BLUESKY_NOT_CONFIGURED`
    // failure (one failed destination row, `isError: false`), exactly as the
    // shipped handler reports it. A preflight refusal here would change both the
    // document and the error flag.
    let service = view.python_text("bluesky", "service");
    let identifier = {
        let from_store = xpst_auth::credentials::CredentialStore::new(&config_dir)
            .retrieve("bluesky_identifier")
            .unwrap_or_default();
        if from_store.trim().is_empty() {
            view.python_text("bluesky", "identifier")
        } else {
            from_store
        }
    };
    let app_password = xpst_auth::credentials::CredentialStore::new(&config_dir)
        .retrieve("bluesky_app_password")
        .unwrap_or_default();
    let mut adapter: Option<Result<xpst_publish::BlueskyPublisher<_>, String>> = None;
    let mut build = || {
        if adapter.is_none() {
            adapter = Some(
                xpst_publish::live_publisher(&service, &identifier, &app_password)
                    .map_err(|error| error.to_string()),
            );
        }
        adapter.as_ref().expect("just filled").clone()
    };

    let outcome = block_on_publish(&context, &request, &mut build);
    let payload = live_mcp(&outcome, &config_dir);
    // A paused deployment is an ERROR result on this surface: an agent that only
    // checks `isError` must not treat a refused post as a success (or as a
    // deferral it can wait on).
    if matches!(&outcome, LiveOutcome::Window(verdict) if verdict.is_refusal()) {
        return Err(ToolError::Reported {
            message: xpst_config::output::python_pretty_json(&payload),
        });
    }
    Ok(payload)
}

/// Drive the async publish from the synchronous handler.
///
/// The MCP server dispatches handlers from inside its own runtime, so a nested
/// `Runtime::block_on` would panic with "cannot start a runtime from within a
/// runtime". `block_in_place` hands the current worker thread to a blocking
/// section first, which is what makes the nested runtime legal. Outside a
/// runtime (a unit test calling the handler directly) there is nothing to hand
/// over, so the plain `block_on` is used.
fn block_on_publish<T, F>(
    context: &LiveContext<'_>,
    request: &PostRequest,
    build: &mut F,
) -> LiveOutcome
where
    T: xpst_provider_bluesky::BlueskyTransport + 'static,
    F: FnMut() -> Result<xpst_publish::BlueskyPublisher<T>, String>,
{
    let mut run = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        runtime.block_on(publish_live_with(context, request, build))
    };
    match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(run),
        Err(_) => run(),
    }
}
