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
//!
//! **A run where every destination failed is an ERROR result.** The document is
//! still the handler's own (an agent parses `results` either way), but
//! `isError` is true whenever nothing published and at least one destination was
//! attempted — the shipped `_handle_run`/`_handle_backfill` served that shape as
//! a success, so an agent that only checks `isError` reported a fully failed run
//! as a completed one. A run that published at least one destination stays a
//! success with a `partial` status, and a run with nothing to do stays a success
//! (nothing failed).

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

    // The live-publish guard: `xpst_run` publishes on its own, so it is off by
    // default like the CLI `run`. `dry_run: true` is always allowed. The
    // refusal comes before the destination set and before the source, so a
    // refused tool call fetches nothing and writes nothing.
    //
    // The refusal is an ERROR result, not a payload: an agent that only checks
    // `isError` must not read a refused run as a completed cycle.
    let guard = xpst_publish::guard::live_guard_for(&env, dry_run, &host);
    if guard.refusal().is_some() {
        return Err(ToolError::Reported {
            message: xpst_config::output::python_pretty_json(
                &guard.refusal_payload().unwrap_or_else(|| json!({})),
            ),
        });
    }

    // No destination means no run: refuse before fetching anything, with the
    // canonical error, instead of returning a payload for a cycle that could
    // not have published to anything.
    //
    // The shipped `_handle_run` refuses only when NO UPLOADER INITIALISED
    // (`_engine_uploaders(engine)` empty, `server.py:1926-1934`): a
    // Bluesky-only profile initialises the Bluesky uploader, so the shipped run
    // proceeds, fetches, and reports the gate's row. Refusing whenever the
    // VIDEO route resolved to nothing made the tool answer a refusal document
    // for a run the shipped handler performs.
    let connected = xpst_core::preflight::connected_destinations(&host);
    if connected.is_empty() {
        // No uploader at all: report the route resolver's own error (it names
        // the connect command) instead of a generic "choose a destination",
        // which `run` has no argument for.
        let resolution =
            xpst_core::preflight::resolve_targets(&connected, None, false, Some("video"));
        let error = resolution
            .errors
            .first()
            .map(|reason| json!({"code": reason.code, "message": reason.message}))
            .unwrap_or_else(|| {
                json!({
                    "code": xpst_core::preflight::NO_DESTINATIONS_CODE,
                    "message": xpst_core::preflight::NO_DESTINATIONS_MESSAGE,
                })
            });
        // `_no_destinations_result` serves `json.dumps(..., indent=2)` with
        // `isError=True`; the registry's `Compact` renderer and a success
        // result were a different document for the same refusal.
        return Err(ToolError::Reported {
            message: xpst_config::python_style_json_pretty(&json!({
                "ok": false,
                "status": "refused",
                "error": error,
                "blockers": [error["message"]],
            }))
            .unwrap_or_default(),
        });
    }
    // The run's targets are the CONNECTED set — the shipped `check_and_post`
    // iterates `engine._platforms` (every initialised uploader), and
    // `_process_video` has no `_content_refusal`, so a text-only destination
    // beside a video one is an ATTEMPT that fails in the encoder
    // (`Encoding failed: Unknown platform: <p>`). Serving the video route
    // dropped that destination from the wire document entirely, and made
    // `filter_new` call a video that is live on YouTube and still missing on
    // Bluesky "fully posted" — `nothing_to_do` where the shipped handler reports
    // a partial failure.
    let targets = connected.clone();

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

    let mut batch_runs: Vec<xpst_publish::candidates::CandidateRun> = Vec::new();
    let downloads = download_dir(&view, &env);
    let owner = format!("xpst-mcp:{}", std::process::id());
    let batch = xpst_publish::candidates::BatchContext {
        runtime: None,
        view: &view,
        config_dir: &config_dir,
        env: &env,
        host: &host,
        owner: &owner,
        shape: xpst_publish::compose::PlanShape::MCP,
    };
    // The anti-bot gate, asked PER CANDIDATE with the destinations that are
    // still missing. The shipped `_process_video` asks `state.is_video_posted`
    // per destination BEFORE it builds an uploader (`engine.py:726`), so a
    // destination that already carries the post is an `already_posted` no-op and
    // never reaches `upload_to_platform` — and therefore never reaches the gate.
    // Asking it once with the whole requested set stamped a gate failure onto a
    // destination that was already live.
    for video in &new_videos {
        // The download is the source's own step (a yt-dlp listing carries no
        // media path); a download that fails is a per-candidate failure, so the
        // tool reports it instead of publishing the item URL.
        let missing = xpst_publish::candidates::still_missing(&state, &video.video_id, &targets);
        // The destinations the shipped `_process_video` settles BEFORE the gate
        // (`state.is_video_posted`, `engine.py:726`): an already-live destination
        // is an `already_posted` no-op and never reaches `upload_to_platform`.
        let already_posted: Vec<String> = targets
            .iter()
            .filter(|platform| !missing.contains(platform))
            .cloned()
            .collect();
        // The destinations `_content_refusal` settles before `upload_to_platform`
        // (`engine.py:143`): a destination that cannot publish video is refused
        // with its own sentence and never reaches the anti-bot gate.
        //
        // **`xpst_run` has no content refusal.** The shipped `check_and_post` →
        // `_process_video` goes straight to `upload_to_platform`, which asks the
        // anti-bot gate FIRST and only then encodes — so a text-only destination
        // gets the gate's deferral outside the window and the encoder's own
        // `Encoding failed: Unknown platform: <p>` inside it. Passing the
        // unsupported set here stamped `UNSUPPORTED_FORMAT` onto a destination
        // the shipped run had not refused yet.
        let unsupported: Vec<String> = Vec::new();
        let window_refusal = xpst_publish::candidates::batch_window_refusal_with(
            &env,
            &targets,
            &connected,
            &already_posted,
            &unsupported,
        );
        // Inside the window the shipped run reaches the encoder, which has no
        // profile for a text-only destination and answers
        // `Encoding failed: Unknown platform: <p>`. Outside it the gate answers
        // first. Either way the row is the shipped one.
        let window_refusal = window_refusal.map(|refusal| {
            if xpst_publish::window::PostingWindow::local(xpst_publish::now(&env)).is_open() {
                xpst_publish::candidates::with_encoding_failures(
                    refusal,
                    &targets,
                    &connected,
                    &already_posted,
                )
            } else {
                refusal
            }
        });
        batch_runs.push(match &window_refusal {
            Some(refusal) => {
                // The shipped `check_and_post` → `_process_video` → the engine's
                // `self.state.save()` after each video, so a candidate the gate
                // refused still materialises `state.json` with the facts it
                // already had (and a legacy `health` section gains `sources` at
                // the END).
                materialise_state(&config_dir);
                xpst_publish::candidates::CandidateRun {
                    video_id: video.video_id.clone(),
                    caption: video.caption.clone(),
                    media_path: None,
                    download_error: None,
                    outcome: Some(xpst_publish::candidates::with_candidate_identity(
                        refusal,
                        &video.video_id,
                        &video.caption,
                    )),
                }
            }
            None => {
                let run = xpst_publish::candidates::publish_candidate(
                    &batch, &service, video, &targets, &downloads,
                );
                // The shipped `_process_video` has no content refusal: it hands
                // every destination to `upload_to_platform`, which asks the gate
                // and then encodes. A text-only destination therefore fails in
                // the ENCODER (`Encoding failed: Unknown platform: <p>`), not
                // with `UNSUPPORTED_FORMAT` — which is what the pipeline's plan
                // would otherwise report for it.
                match run.outcome {
                    Some(outcome) => xpst_publish::candidates::CandidateRun {
                        outcome: Some(xpst_publish::candidates::with_encoding_failures(
                            outcome,
                            &targets,
                            &connected,
                            &already_posted,
                        )),
                        ..run
                    },
                    None => run,
                }
            }
        });
    }

    let results: Vec<Value> = batch_runs
        .iter()
        .map(|run| {
            let mut document = match &run.outcome {
                Some(outcome) => xpst_publish::report::batch_mcp(outcome),
                // A candidate that never reached a provider: the shipped engine
                // returns an empty `CrossPostResult`, which serialises to no
                // platform rows at all.
                None => json!({"video_id": run.video_id, "caption": run.caption, "results": {}, "all_success": false, "partial_success": false, "quota_blocked": {}}),
            };
            document["video_id"] = json!(run.video_id);
            // `_serialize_result`'s `quota_blocked`: the destinations whose
            // failure carries a `QUOTA_EXHAUSTED` sentence, with the uploader's
            // own quota metadata. An empty map is the shipped answer for a run
            // where nothing was quota-blocked.
            let quota: serde_json::Map<String, Value> = document
                .get("results")
                .and_then(Value::as_object)
                .map(|rows| {
                    rows.iter()
                        .filter(|(_, row)| {
                            row.get("success").and_then(Value::as_bool) != Some(true)
                                && row
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .is_some_and(|error| error.contains("QUOTA_EXHAUSTED"))
                        })
                        .map(|(platform, row)| {
                            (
                                platform.clone(),
                                row.get("metadata")
                                    .and_then(|metadata| metadata.get("quota"))
                                    .cloned()
                                    .unwrap_or(Value::Null),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            document["quota_blocked"] = Value::Object(quota);
            document
        })
        .collect();
    let batch_rows: Vec<BatchResult> = batch_runs
        .iter()
        .map(xpst_publish::candidates::batch_result)
        .collect();
    let batch = batch_outcome(&batch_rows);

    // The cycle stamp: the shipped handler calls `engine.check_and_post`, which
    // stamps `last_check` only on the branch that processed a candidate (it
    // returns early for an empty fetch / an all-posted fetch, before
    // `update_last_check_time`). `xpst_status` renders it as `last_check`.
    if !new_videos.is_empty() {
        if let Ok(mut manager) = xpst_state::StateManager::open(&config_dir) {
            let _ = manager.update_last_check_time();
        }
    }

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
    .and_then(|payload| failed_run_is_an_error(payload, uploads, published))
}

/// Turn a batch document into an error result when every attempt failed.
///
/// `uploads` counts the destination rows the run attempted and `published` the
/// ones that landed. Nothing attempted is a success (there was nothing to do);
/// at least one attempt with nothing published is a failure, and an agent that
/// only checks `isError` must see it as one. The document is served verbatim as
/// the error body, so a caller that parses `results` loses nothing.
fn failed_run_is_an_error(
    payload: Value,
    uploads: usize,
    published: usize,
) -> Result<Value, ToolError> {
    if uploads > 0 && published == 0 {
        return Err(ToolError::Reported {
            message: xpst_config::python_style_json_compact(&payload)
                .unwrap_or_else(|_| payload.to_string()),
        });
    }
    Ok(payload)
}

/// `xpst_run`'s renderer, which depends on the payload.
///
/// The shipped handler has two `json.dumps` calls: the dry-run branch uses
/// `indent=2` and the batch branch uses the compact default. A single
/// `Render` cannot describe both, so the registry asks this function.
///
/// The batch branch is `json.dumps(payload, default=str)` — no `indent` — so
/// its body is the COMPACT document, exactly like `xpst_backfill`'s. Serving it
/// pretty-printed made `xpst_run`'s wire body a different document from the
/// shipped server's for the same payload.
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

    // The live-publish guard: `xpst_backfill` re-posts on its own, so it is off
    // by default like the CLI `backfill`. `dry_run: true` is always allowed.
    // The refusal is an ERROR result, not a payload.
    let guard = xpst_publish::guard::live_guard_for(&env, dry_run, &host);
    if guard.refusal().is_some() {
        return Err(ToolError::Reported {
            message: xpst_config::output::python_pretty_json(
                &guard.refusal_payload().unwrap_or_else(|| json!({})),
            ),
        });
    }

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
    // The shipped `_handle_backfill` passes `source=source` to
    // `engine.backfill`, which filters `source_platform == source` BEFORE the
    // limit (`engine.py:1354-1363`). Ignoring it made
    // `xpst_backfill {"source": "tiktok"}` attempt a youtube record.
    let candidates = candidates_for_source(&state, &targets, max_count, Some(&source));
    let downloads = download_dir(&view, &env);

    let mut batch_runs: Vec<xpst_publish::candidates::CandidateRun> = Vec::new();
    let owner = format!("xpst-mcp:{}", std::process::id());
    let batch = xpst_publish::candidates::BatchContext {
        runtime: None,
        view: &view,
        config_dir: &config_dir,
        env: &env,
        host: &host,
        owner: &owner,
        shape: xpst_publish::compose::PlanShape::MCP,
    };
    // The anti-bot gate, asked PER CANDIDATE with that candidate's own `missing`
    // set — the shipped `engine.backfill` → `post_manual(missing_platforms)`
    // shape. Asking it once with the REQUESTED target set stamped a gate failure
    // onto a candidate that was already posted to every requested destination,
    // where the shipped engine skips it (`engine.py:1370-1371`). A
    // requested-but-unconnected destination is `skipped_unconnected_result`
    // (R3), never a gate failure.
    let connected = xpst_core::preflight::connected_destinations(&host);
    for candidate in &candidates {
        let video_path = downloads.join(format!("{}.mp4", candidate.video_id));
        if !video_path.exists() {
            continue;
        }
        if let Some(refusal) = xpst_publish::candidates::batch_window_refusal_with(
            &env,
            &candidate.missing,
            &connected,
            &[],
            &xpst_publish::candidates::unsupported_video_destinations(&candidate.missing),
        ) {
            // `post_manual` ends with `self.state.save()`, so a candidate the
            // gate refused still materialises `state.json` with the facts it
            // already had (and a legacy `health` section gains `sources` at the
            // END).
            materialise_state(&config_dir);
            let published_id = xpst_publish::live::video_id_for(
                &PostRequest {
                    media_paths: vec![video_path.display().to_string()],
                    body: candidate.caption.clone(),
                    content_type: Some("video".to_string()),
                    platforms: Some(candidate.missing.clone()),
                    all_connected: false,
                    visibility: None,
                    video_mode: None,
                    caption_for: std::collections::BTreeMap::new(),
                    now: false,
                    record_id: None,
                    source_platform: None,
                },
                "video",
            );
            batch_runs.push(xpst_publish::candidates::CandidateRun {
                video_id: published_id.clone(),
                caption: candidate.caption.clone(),
                media_path: Some(video_path.display().to_string()),
                download_error: None,
                outcome: Some(xpst_publish::candidates::with_candidate_identity(
                    &refusal,
                    &published_id,
                    &candidate.caption,
                )),
            });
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
            // The shipped `backfill` re-posts through `post_manual`, which keys
            // on the FILE (`<stem>-<content_hash[:8]>`, `engine.py:817`) and
            // writes a NEW record; the original record's `posted_to` is never
            // touched. Keying on the record id instead left the two engines
            // with different `state.json` documents for the same act.
            record_id: None,
            // `post_manual` passes `source_platform="local"`.
            source_platform: None,
        };
        let outcome = xpst_publish::candidates::publish_request(&batch, &request);
        // The shipped `engine.backfill` appends `post_manual`'s own
        // `CrossPostResult`, whose `video_id` is the FILE-derived key
        // (`<stem>-<content_hash[:8]>`) — not the record it was selected from.
        // Reporting the record id made the tool's `results[].video_id` a
        // different document from the shipped one.
        let published_id = xpst_publish::live::video_id_for(&request, "video");
        batch_runs.push(xpst_publish::candidates::CandidateRun {
            video_id: published_id,
            caption: candidate.caption.clone(),
            media_path: Some(video_path.display().to_string()),
            download_error: None,
            outcome: Some(outcome),
        });
    }

    let results: Vec<Value> = batch_runs
        .iter()
        .map(|run| {
            let mut document = match &run.outcome {
                Some(outcome) => xpst_publish::report::batch_mcp(outcome),
                None => json!({"video_id": run.video_id, "caption": run.caption, "results": {}, "all_success": false, "partial_success": false, "quota_blocked": {}}),
            };
            document["video_id"] = json!(run.video_id);
            document
        })
        .collect();
    let batch_rows: Vec<BatchResult> = batch_runs
        .iter()
        .map(xpst_publish::candidates::batch_result)
        .collect();
    let batch = batch_outcome(&batch_rows);
    let successful = results
        .iter()
        .filter(|document| document.get("all_success").and_then(Value::as_bool) == Some(true))
        .count();

    let payload = json!({
        "attempted": results.len(),
        "successful": successful,
        "exit_code": batch["exit_code"],
        "batch_status": batch["status"],
        "failed_destinations": batch["failed_destinations"],
        "results": results,
    });
    // A backfill where every attempted destination failed is an ERROR result:
    // `attempted`/`successful` alone are counts, and an agent that only checks
    // `isError` read a fully failed backfill as a completed one. Nothing
    // attempted stays a success (there was nothing to do).
    let attempted = payload["attempted"].as_u64().unwrap_or(0);
    if attempted > 0 && successful == 0 {
        return Err(ToolError::Reported {
            message: xpst_config::python_style_json_pretty(&payload)
                .unwrap_or_else(|_| payload.to_string()),
        });
    }
    Ok(payload)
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
    let host = Host::new(&view, &config_dir, &env);

    // The live-publish guard: `xpst_failures_retry` re-posts on its own, so it
    // is off by default like the CLI `failures retry`. `dry_run: true` is
    // always allowed. The refusal comes before the target is resolved, and it is
    // an ERROR result, not a payload.
    let guard = xpst_publish::guard::live_guard_for(&env, dry_run, &host);
    if guard.refusal().is_some() {
        return Err(ToolError::Reported {
            message: xpst_config::output::python_pretty_json(
                &guard.refusal_payload().unwrap_or_else(|| json!({})),
            ),
        });
    }

    // The record as the shipped `StateManager.get_video` returns it: the RAW
    // `posted_videos[video_id]` document, so the plan's `failure` block is
    // whatever the file holds rather than a re-serialised typed record. Read
    // through the tolerant loader `status` uses — the typed `StateManager`
    // round-trip ADDS `timestamp: ""`/`count: 0` to a seeded `{"error": "boom"}`.
    let state = xpst_state::status::effective_state(&config_dir);
    let record = state
        .get("posted_videos")
        .and_then(|videos| videos.get(&video_id))
        .cloned();
    let downloads = download_dir(&view, &env);
    let plan = plan_failure_retry(record.as_ref(), &downloads, &video_id, &platform);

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
        // The shipped `execute_failure_retry` re-posts through `post_manual`,
        // which keys on the FILE (`<stem>-<content_hash[:8]>`) and writes a new
        // record; the retried record's own `posted_to` is never touched.
        record_id: None,
        // `post_manual` passes `source_platform="local"`.
        source_platform: None,
    };
    let outcome = match xpst_publish::candidates::batch_window_refusal_with(
        &env,
        std::slice::from_ref(&plan.platform),
        &xpst_core::preflight::connected_destinations(&host),
        &[],
        &xpst_publish::candidates::unsupported_video_destinations(std::slice::from_ref(
            &plan.platform,
        )),
    ) {
        Some(refusal) => {
            // The shipped `execute_failure_retry` calls `post_manual`, whose last
            // act is `self.state.save()` — so a refused retry still materialises
            // `state.json` with the facts it already had (and a legacy `health`
            // section gains `sources` at the END).
            materialise_state(&config_dir);
            refusal
        }
        None => publish(&view, &config_dir, &env, &host, &request),
    };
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
        let _ = manager.clear_dead_letter_queue(&plan.video_id);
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
        // `xpst_failures_retry` is a BATCH surface: the shipped
        // `execute_failure_retry` → `post_manual` reaches `upload_to_platform`
        // with `ignore_window=False`, so outside the window the anti-bot gate
        // answers a FAILED row and nothing is queued.
        defer_outside_window: false,
    };
    let run = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        runtime.block_on(publish_live_with(&context, request))
    };
    let outcome = match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(run),
        Err(_) => run(),
    };
    // `merge_plan_destinations`: a destination the plan refused on its own
    // merits (`_content_refusal`) is a row in the shipped document, and the
    // pipeline only reports the destinations it attempted. Without this the
    // `xpst_failures_retry` / `xpst_post` document dropped a format refusal the
    // shipped engine records.
    match outcome {
        LiveOutcome::Published {
            composition,
            mut report,
            states,
            status,
            video_id,
            caption,
            captions,
            rate_limits,
            cooldown_write_error,
            now_ms,
        } => {
            xpst_publish::candidates::merge_plan_destinations(&mut report, &composition);
            LiveOutcome::Published {
                composition,
                report,
                states,
                status,
                video_id,
                caption,
                captions,
                rate_limits,
                cooldown_write_error,
                now_ms,
            }
        }
        other => other,
    }
}

/// The batch rule's view of the outcomes.
#[allow(dead_code)]
fn batch_results(outcomes: &[LiveOutcome]) -> Vec<BatchResult> {
    outcomes
        .iter()
        .enumerate()
        .map(|(index, outcome)| {
            xpst_publish::batch::result_from_live(&format!("result-{index}"), outcome)
        })
        .collect()
}

/// `self.state.save()` — materialise `state.json` with the facts it already has.
///
/// The shipped `post_manual` / `post_text` end with it whether or not anything
/// published, and `StateStore.save()` writes the in-memory document `_load()`
/// already ran `_ensure_state_keys` over. A batch attempt that published nothing
/// therefore still leaves a `state.json`, and a legacy `health` section gains
/// `sources` at the END.
fn materialise_state(config_dir: &std::path::Path) {
    if let Ok(mut manager) = xpst_state::StateManager::open(config_dir) {
        let _ = manager.save();
    }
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
pub use xpst_publish::batch::{
    candidates, candidates_for_source, plan_failure_retry, Candidate, RetryPlan, RETRY_FAILED,
};
