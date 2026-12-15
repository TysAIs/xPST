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
    //
    // `C-16`: the live-publish guard covers this tool too. `xpst_post` is the
    // manual surface, and it used to be exempt on the theory that a human had
    // already said "publish this now" — but this tool is precisely the surface
    // with NO human in the loop, so an agent that decides to "test the
    // pipeline" posted to the operator's real accounts. A live call now needs
    // `XPST_ALLOW_LIVE_PUBLISH=1`; `dry_run: true` is still free.
    //
    // `live_guard_for` rather than `live_guard`: the pause is a fact about the
    // deployment, so it has to come from the config this handler already
    // resolved. A paused deployment publishes nothing whatever the hour and
    // whatever the switch says.
    //
    // The refusal is a REPORTED error (not a payload) so an agent that only
    // checks `isError` cannot mistake a refused post for a success, and it
    // carries the same `LIVE_PUBLISH_DISABLED` / `POSTING_PAUSED` code the CLI
    // serves.
    let guard = xpst_publish::guard::live_guard_for(&env, false, &host);
    if guard.refusal().is_some() {
        let payload = guard
            .refusal_payload()
            .unwrap_or_else(|| serde_json::json!({}));
        return Err(ToolError::Reported {
            message: xpst_config::output::python_pretty_json(&payload),
        });
    }

    let owner = format!("xpst-mcp:{}", std::process::id());
    // The adapter factory borrows the config view, which outlives the context.
    let adapters =
        |platform: &str| -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
            build_adapter(view, &config_dir, platform)
        };
    let context = LiveContext {
        host: &host,
        config_dir: &config_dir,
        env: &env,
        now_ms: now.as_millisecond(),
        now: now.to_zoned_datetime(xpst_publish::window::local_zone()),
        account: &account,
        owner: &owner,
        shape: xpst_publish::compose::PlanShape::MCP,
        adapters: &adapters,
        // `xpst_post` is a MANUAL surface: outside 08:00–23:00 it queues the
        // post (`defer_manual_post_to_schedule`), exactly as the CLI `post` does.
        defer_outside_window: true,
    };

    // The adapters are built on first use — after the window and after the plan —
    // so a missing credential is the uploader's own failure (one failed
    // destination row, `isError: false`), exactly as the shipped handler reports
    // it. A preflight refusal here would change both the document and the error
    // flag.
    let outcome = block_on_publish(&context, &request);
    let payload = live_mcp(&outcome);
    // A paused deployment is an ERROR result on this surface: an agent that only
    // checks `isError` must not treat a refused post as a success (or as a
    // deferral it can wait on).
    if matches!(&outcome, LiveOutcome::Window(verdict) if verdict.is_refusal()) {
        return Err(ToolError::Reported {
            message: xpst_config::output::python_pretty_json(&payload),
        });
    }
    // A live post where every attempted destination failed is an ERROR result
    // too. The shipped handler served it as a success with `status: "failed"`,
    // so an agent that only checks `isError` reported a post that landed nowhere
    // as a completed one. A partial success (at least one destination posted)
    // stays a success, and a run with nothing attempted stays a success.
    if every_attempt_failed(&payload) {
        return Err(ToolError::Reported {
            message: xpst_config::output::python_pretty_json(&payload),
        });
    }
    Ok(payload)
}

/// True when the document reports at least one failed destination and no
/// success at all.
///
/// Read from the tool's own `results` map, so the rule is the same one the
/// payload states: `success: true` on any row means something landed.
fn every_attempt_failed(payload: &Value) -> bool {
    let Some(rows) = payload.get("results").and_then(Value::as_object) else {
        return false;
    };
    if rows.is_empty() {
        return false;
    }
    let mut failed = 0usize;
    for row in rows.values() {
        match row.get("success").and_then(Value::as_bool) {
            Some(true) => return false,
            Some(false) => failed += 1,
            None => {}
        }
    }
    failed > 0
}

/// Drive the async publish from the synchronous handler.
///
/// The MCP server dispatches handlers from inside its own runtime, so a nested
/// `Runtime::block_on` would panic with "cannot start a runtime from within a
/// runtime". `block_in_place` hands the current worker thread to a blocking
/// section first, which is what makes the nested runtime legal. Outside a
/// runtime (a unit test calling the handler directly) there is nothing to hand
/// over, so the plain `block_on` is used.
fn block_on_publish(context: &LiveContext<'_>, request: &PostRequest) -> LiveOutcome {
    let run = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        runtime.block_on(publish_live_with(context, request))
    };
    match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(run),
        Err(_) => run(),
    }
}

/// Build the adapter for one destination, or `None` when its credential is
/// missing.
///
/// The factory is [`xpst_publish::live::build_live_adapter`] — the ONE place both
/// live surfaces read a credential, so the CLI and the MCP tool cannot drift
/// apart about which credential a destination needs (or about refreshing
/// YouTube's token). A missing credential is `None`, not an error: the
/// composition root turns it into the uploader's own sentence for that
/// destination, so the document and the error flag match the shipped handler.
fn build_adapter(
    view: &xpst_surface::config_view::ConfigView,
    config_dir: &std::path::Path,
    platform: &str,
) -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
    xpst_publish::live::build_live_adapter(view, config_dir, platform)
}
