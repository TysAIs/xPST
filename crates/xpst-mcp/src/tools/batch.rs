//! `xpst_run`, `xpst_backfill` and `xpst_failures_retry` — the batch tools.
//!
//! Parity targets: `src/xpst/mcp/server.py::_handle_run` (`:1762`),
//! `_handle_backfill` (`:2377`) and `_handle_failures_retry` (`:2624`).
//!
//! **The tool's document is not the CLI's**, and each difference is the shipped
//! handler's own:
//!
//! * `xpst_run` serves `{ok, attempted, uploads, published, processed,
//!   exit_code, batch_status, failed_destinations, results}` — compact
//!   (`json.dumps(payload, default=str)`), with `results` the whole
//!   `CrossPostResult` (`asdict` of each `UploadResult`, so `metadata` is
//!   present) and `ok` derived from the same per-platform `is_published` the
//!   engine's own flags use. `dry_run` serves `{dry_run, fetch_count, videos}`
//!   with a 100-character caption preview.
//! * `xpst_backfill` serves `{attempted, successful, exit_code, batch_status,
//!   failed_destinations, results}` (pretty), and its `dry_run` is the shipped
//!   `{dry_run, source, max_count, targets}` — a *different* document from the
//!   CLI's candidate list, because the handler never resolves candidates.
//! * `xpst_failures_retry` serves `recovery_service.retry_failed_post` verbatim
//!   (compact) and is an `isError` result whenever `ok` is false.
//!
//! **The batch verdict travels as data.** MCP has no exit status, so
//! `exit_code` names the shared family and `batch_status` says what happened —
//! the same rule the CLI exits with (`xpst_publish::batch`), so an agent and a
//! shell script cannot disagree about a run.

use serde_json::{json, Value};

use xpst_publish::batch::{batch_outcome, BatchResult};
use xpst_publish::live::{publish_live_with, LiveContext, LiveOutcome};
use xpst_publish::request::PostRequest;
use xpst_source::service::{FetchOutcome, SourceService};
use xpst_surface::preflight::Host;

use crate::error::ToolError;

use super::ToolContext;

/// `xpst_run`.
pub fn run(ctx: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let dry_run = arguments
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let catch_up = arguments
        .get("catch_up")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_posts = arguments
        .get("max_posts")
        .and_then(Value::as_i64)
        .unwrap_or(5)
        .clamp(1, 50) as usize;
    let source = arguments
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("tiktok")
        .to_string();

    let view = ctx.config()?.clone();
    let config_dir = ctx.paths.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();
    let host = Host::new(&view, &config_dir, &env);

    // No destination means no run: refuse before fetching anything, with the
    // route resolver's own error (it names the connect command).
    let connected = xpst_core::preflight::connected_destinations(&host);
    let resolution = xpst_core::preflight::resolve_targets(&connected, None, false, Some("video"));
    if resolution.targets.is_empty() {
        let error = resolution
            .errors
            .first()
            .map(|reason| json!({"code": reason.code, "message": reason.message}))
            .unwrap_or_else(|| {
                json!({
                    "code": "NO_DESTINATIONS",
                    "message": "No destination was resolved for this run.",
                })
            });
        return Ok(json!({
            "ok": false,
            "status": "refused",
            "error": error,
            "blockers": [error["message"]],
        }));
    }
    let targets = resolution.targets;

    let service = SourceService::new(view.clone(), &config_dir);
    let actual_max = if catch_up { 20 } else { max_posts };
    let fetched = match service.fetch(&source, actual_max) {
        FetchOutcome::Fetched(videos) => videos,
        // A source that could not be ASKED is a per-candidate failure: the tool
        // reports it rather than claiming there was nothing to post. (The
        // shipped `fetch_new_videos` swallows the exception and returns `[]`,
        // which is why a dead source used to look like an empty cycle — issue
        // #296. This is the recorded divergence.)
        FetchOutcome::Failed { error, .. } => {
            return Err(ToolError::Handler {
                message: format!("{source} source failed: {error}"),
            })
        }
        // An UNCONFIGURED source is not a failure — the shipped engine logs it
        // and returns an empty list, so the run reports `nothing_to_do`.
        FetchOutcome::Unconfigured { .. } => Vec::new(),
    };
    let state = xpst_state::status::effective_state(&config_dir);
    let new_videos = SourceService::filter_new(fetched, &state, &targets);

    if dry_run {
        return Ok(json!({
            "dry_run": true,
            "fetch_count": new_videos.len(),
            "videos": new_videos
                .iter()
                .map(|video| json!({
                    "video_id": video.video_id,
                    "caption": video.caption.chars().take(100).collect::<String>(),
                    "source": video.source_platform,
                    "targets": targets,
                }))
                .collect::<Vec<Value>>(),
        }));
    }

    let mut outcomes: Vec<LiveOutcome> = Vec::new();
    for video in &new_videos {
        let request = request_for(video, &targets);
        outcomes.push(publish(&view, &config_dir, &env, &host, &request));
    }

    let results: Vec<Value> = outcomes
        .iter()
        .enumerate()
        .map(|(index, outcome)| {
            let mut document = xpst_publish::report::live_mcp(outcome);
            document["video_id"] = json!(new_videos
                .get(index)
                .map(|video| video.video_id.clone())
                .unwrap_or_default());
            document
        })
        .collect();
    let batch = batch_outcome(&batch_results(&outcomes));
    let uploads = results
        .iter()
        .filter_map(|document| document.get("results").and_then(Value::as_object))
        .map(serde_json::Map::len)
        .sum::<usize>();
    let published = results
        .iter()
        .filter_map(|document| document.get("results").and_then(Value::as_object))
        .flat_map(|rows| rows.values())
        .filter(|row| row.get("success").and_then(Value::as_bool) == Some(true))
        .count();

    Ok(json!({
        "ok": uploads > 0 && published == uploads,
        "attempted": results.len(),
        "uploads": uploads,
        "published": published,
        "processed": results.len(),
        "exit_code": batch["exit_code"],
        "batch_status": batch["status"],
        "failed_destinations": batch["failed_destinations"],
        "results": results,
    }))
}

/// `xpst_run`'s renderer, which depends on the payload.
///
/// The shipped handler has two `json.dumps` calls: the dry-run branch uses
/// `indent=2` and the batch branch uses the compact default. A single
/// `Render` cannot describe both, so the registry asks this function.
#[must_use]
pub fn run_render(payload: &Value) -> crate::registry::Render {
    if payload.get("dry_run").and_then(Value::as_bool) == Some(true) {
        crate::registry::Render::Pretty
    } else {
        crate::registry::Render::Compact
    }
}

/// `xpst_backfill`.
pub fn backfill(ctx: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let dry_run = arguments
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_count = arguments
        .get("max_count")
        .and_then(Value::as_i64)
        .unwrap_or(10)
        .max(0) as usize;
    let source = arguments
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("tiktok")
        .to_string();
    let platforms: Option<Vec<String>> =
        arguments
            .get("platforms")
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            });

    let view = ctx.config()?.clone();
    let config_dir = ctx.paths.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();
    let host = Host::new(&view, &config_dir, &env);

    let targets: Vec<String> = match &platforms {
        Some(names) if !names.is_empty() => names.clone(),
        _ => xpst_core::preflight::connected_destinations(&host),
    };

    if dry_run {
        // The shipped handler's dry run is a plan, not a candidate list: it
        // never resolves `posted_videos`.
        return Ok(json!({
            "dry_run": true,
            "source": source,
            "max_count": max_count,
            "targets": targets,
        }));
    }

    let state = xpst_state::status::effective_state(&config_dir);
    let candidates = candidates(&state, &targets, max_count);
    let downloads = download_dir(&view, &env);

    let mut outcomes: Vec<LiveOutcome> = Vec::new();
    for candidate in &candidates {
        let video_path = downloads.join(format!("{}.mp4", candidate.video_id));
        if !video_path.exists() {
            continue;
        }
        let request = PostRequest {
            media_paths: vec![video_path.display().to_string()],
            body: candidate.caption.clone(),
            content_type: Some("video".to_string()),
            platforms: Some(candidate.missing.clone()),
            all_connected: false,
            visibility: None,
            video_mode: None,
            caption_for: std::collections::BTreeMap::new(),
            now: false,
        };
        outcomes.push(publish(&view, &config_dir, &env, &host, &request));
    }

    let results: Vec<Value> = outcomes
        .iter()
        .enumerate()
        .map(|(index, outcome)| {
            let mut document = xpst_publish::report::live_mcp(outcome);
            document["video_id"] = json!(candidates
                .get(index)
                .map(|candidate| candidate.video_id.clone())
                .unwrap_or_default());
            document
        })
        .collect();
    let batch = batch_outcome(&batch_results(&outcomes));
    let successful = results
        .iter()
        .filter(|document| document.get("all_success").and_then(Value::as_bool) == Some(true))
        .count();

    Ok(json!({
        "attempted": results.len(),
        "successful": successful,
        "exit_code": batch["exit_code"],
        "batch_status": batch["status"],
        "failed_destinations": batch["failed_destinations"],
        "results": results,
    }))
}

/// `xpst_failures_retry`.
pub fn failures_retry(ctx: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let video_id = arguments
        .get("video_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let platform = arguments
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let dry_run = arguments
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let view = ctx.config()?.clone();
    let config_dir = ctx.paths.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();

    let state = xpst_state::status::effective_state(&config_dir);
    let downloads = download_dir(&view, &env);
    let plan = plan_failure_retry(&state, &downloads, &video_id, &platform);

    if dry_run || !plan.ok() {
        let payload = plan.to_payload(dry_run, false, false, None, None, None);
        if payload["ok"].as_bool() == Some(true) {
            return Ok(payload);
        }
        return Err(ToolError::Reported {
            message: xpst_config::python_style_json(&xpst_config::output::from_json(&payload))
                .unwrap_or_default(),
        });
    }

    let Some(media_path) = plan.media_path.clone() else {
        return Err(ToolError::Reported {
            message: xpst_config::python_style_json(&xpst_config::output::from_json(
                &plan.to_payload(false, false, false, None, None, None),
            ))
            .unwrap_or_default(),
        });
    };
    let host = Host::new(&view, &config_dir, &env);
    let request = PostRequest {
        media_paths: vec![media_path.display().to_string()],
        body: plan.caption.clone(),
        content_type: Some("video".to_string()),
        platforms: Some(vec![plan.platform.clone()]),
        all_connected: false,
        visibility: None,
        video_mode: None,
        caption_for: std::collections::BTreeMap::new(),
        now: false,
    };
    let outcome = publish(&view, &config_dir, &env, &host, &request);
    let document = xpst_publish::report::live_mcp(&outcome);
    let row = document
        .get("results")
        .and_then(|results| results.get(&plan.platform));
    let posted = row
        .and_then(|entry| entry.get("success"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if posted {
        let mut manager =
            xpst_state::StateManager::open(&config_dir).map_err(|error| ToolError::Handler {
                message: format!("state.json: {error}"),
            })?;
        let _ = manager.clear_errors(&plan.video_id);
        return Ok(plan.to_payload(
            false,
            true,
            true,
            row.and_then(|entry| entry.get("post_url"))
                .and_then(Value::as_str),
            None,
            None,
        ));
    }
    let error = row
        .and_then(|entry| entry.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("retry failed");
    let payload = plan.to_payload(false, true, false, None, Some(RETRY_FAILED), Some(error));
    Err(ToolError::Reported {
        message: xpst_config::python_style_json(&xpst_config::output::from_json(&payload))
            .unwrap_or_default(),
    })
}

/// The `PostRequest` one fetched video becomes.
fn request_for(video: &xpst_source::service::VideoMetadata, targets: &[String]) -> PostRequest {
    let media = video
        .media_paths
        .first()
        .cloned()
        .unwrap_or_else(|| video.url.clone());
    PostRequest {
        media_paths: vec![media],
        body: video.caption.clone(),
        content_type: Some(video.content_type.clone()),
        platforms: Some(targets.to_vec()),
        all_connected: false,
        visibility: None,
        video_mode: None,
        caption_for: std::collections::BTreeMap::new(),
        now: false,
    }
}

/// Drive one publish from the synchronous handler.
fn publish(
    view: &xpst_surface::config_view::ConfigView,
    config_dir: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
    host: &Host<'_>,
    request: &PostRequest,
) -> LiveOutcome {
    let now = xpst_publish::now(env);
    let account = |platform: &str| {
        let handle = view.python_text(platform, "username");
        if handle.trim().is_empty() {
            "default".to_owned()
        } else {
            handle
        }
    };
    let owner = format!("xpst-mcp:{}", std::process::id());
    let adapters =
        |platform: &str| -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
            xpst_publish::live::build_live_adapter(view, config_dir, platform)
        };
    let context = LiveContext {
        host,
        config_dir,
        env,
        now_ms: now.as_millisecond(),
        now: now.to_zoned_datetime(xpst_publish::window::local_zone()),
        account: &account,
        owner: &owner,
        shape: xpst_publish::compose::PlanShape::MCP,
        adapters: &adapters,
    };
    let run = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        runtime.block_on(publish_live_with(&context, request))
    };
    match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(run),
        Err(_) => run(),
    }
}

/// The batch rule's view of the outcomes.
fn batch_results(outcomes: &[LiveOutcome]) -> Vec<BatchResult> {
    outcomes
        .iter()
        .enumerate()
        .map(|(index, outcome)| {
            xpst_publish::batch::result_from_live(&format!("result-{index}"), outcome)
        })
        .collect()
}

/// `video.download_dir`, expanded, with the shipped default.
fn download_dir(
    view: &xpst_surface::config_view::ConfigView,
    env: &dyn Fn(&str) -> Option<String>,
) -> std::path::PathBuf {
    let raw = view
        .document()
        .get("video")
        .and_then(|section| section.get("download_dir"))
        .and_then(xpst_config::Value::as_str)
        .unwrap_or("~/.xpst/downloads");
    let fixed = raw
        .replace(".crosspstr", ".xpst")
        .replace("crosspstr", "xpst");
    std::path::PathBuf::from(xpst_surface::config_view::expand_path(&fixed, env))
}

/// The candidate selection and the retry plan, shared with the CLI.
///
/// Both live in `xpst-publish::batch` (below both surfaces) so the CLI's
/// `backfill`/`failures retry` and these tools cannot disagree about which
/// record is a candidate or which file a retry would re-post.
pub use xpst_publish::batch::{candidates, plan_failure_retry, Candidate, RetryPlan, RETRY_FAILED};
