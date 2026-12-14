//! `xpst backfill` — re-post videos that are missing from a destination.
//!
//! Parity target: `src/xpst/cli.py::backfill` → `CrossPostEngine.backfill`
//! (`src/xpst/engine.py:1325`).
//!
//! The candidate rule is the shipped one and it has three parts:
//!
//! 1. **Which destinations are missing.** For each record in `posted_videos`, a
//!    destination is missing when its key is absent from `posted_to` — the
//!    shipped `platform not in video_data.get("posted_to", {})`. A destination
//!    recorded with an EMPTY object is therefore *not* missing (the shipped
//!    engine creates the record for a failed attempt too), which is why the
//!    question is asked of the key and not of the value.
//! 2. **Which file to re-post.** `<download_dir>/<video_id>.mp4`, and a record
//!    whose file is gone is skipped with a warning — never posted from a
//!    guessed path. The rule lives in `xpst_publish::batch::resolve_backfill_target`
//!    so the MCP tool resolves the same file.
//! 3. **The limit applies AFTER the source filter**, so `--source` cannot
//!    silently consume the candidate budget with records from other sources.
//!
//! **The destination set is the engine's insertion order.** `engine.backfill`
//! defaults to `list(self._platforms.keys())`, which is
//! `xpst_publish::batch::BATCH_DESTINATION_ORDER` — NOT
//! `xpst_core::content::PUBLISH_DESTINATIONS` (that one puts rumble before
//! bluesky). The order is the order `missing_platforms` lists destinations in,
//! so it is byte-compared.
//!
//! **`--dry-run` is a different document.** The shipped dry run lists
//! `{video_id, missing_platforms}` over the first `limit` records and never
//! resolves a file; the live run posts and reports `_result_to_dict` rows. Both
//! are reproduced, because an agent that reads the dry run to decide what to do
//! must see the same candidates the live run would attempt.

use std::io::Write;
use std::path::Path;

use clap::ArgMatches;
use serde_json::{json, Value};
use xpst_config::output::{write_python_json_value, write_text};
use xpst_core::preflight::PreflightHost;
use xpst_publish::live::{publish_live_with, LiveContext, LiveOutcome};
use xpst_publish::request::PostRequest;
use xpst_surface::preflight::Host;

use crate::commands::config_view;
use crate::commands::post::build_adapter;
use crate::commands::run::download_dir;
use crate::{exit, flag, leaf_string, GlobalOptions};

/// Run `xpst backfill`.
pub fn run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json_mode = global.json || leaf.is_some_and(|m| flag(m, "opt:json"));
    let quiet = global.quiet;
    let dry_run = leaf.is_some_and(|m| flag(m, "opt:dry-run"));
    let limit = crate::clickargs::leaf_integer(leaf, "opt:limit")
        .unwrap_or(10)
        .max(0) as usize;
    let requested: Option<Vec<String>> = leaf_string(leaf, "opt:platforms").map(|raw| {
        raw.split(',')
            .map(|name| name.trim().to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect()
    });

    let view = match config_view::resolve(global) {
        Ok(view) => view,
        Err(error) => return crate::commands::bootstrap::report(out, err, &error),
    };
    let config_dir = view.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();
    let host = Host::new(&view, &config_dir, &env);

    // The destination set: an explicit `--platforms` wins; otherwise every
    // destination the engine would initialise, in the engine's own insertion
    // order (`list(engine._platforms.keys())`). The order is load-bearing — it
    // is the order `missing_platforms` lists destinations in.
    let targets: Vec<String> = match &requested {
        Some(names) if !names.is_empty() => names.clone(),
        _ => xpst_publish::batch::batch_destinations(|platform| host.enabled(platform)),
    };

    // The live-publish guard: `backfill` re-posts on its own, so it is off by
    // default like `run`. `--dry-run` is always allowed. The refusal sits after
    // the destination set (a backfill with nothing connected is a diagnosis) and
    // before the state read, so a refused backfill writes nothing.
    let guard = xpst_publish::guard::live_guard_for(&env, dry_run, &host);
    if let Some(message) = guard.refusal() {
        if json_mode {
            let _ =
                write_python_json_value(out, &guard.refusal_payload().unwrap_or_else(|| json!({})));
        } else if !quiet {
            let _ = xpst_surface::wrap::print_error(out, "Error: ", message);
        }
        return exit::GENERAL;
    }

    let state = xpst_state::status::effective_state(&config_dir);
    let candidates = candidates(&state, &targets, limit);

    if dry_run {
        let rows: Vec<Value> = candidates
            .iter()
            .map(|candidate| {
                json!({
                    "video_id": candidate.video_id,
                    "missing_platforms": candidate.missing,
                })
            })
            .collect();
        if json_mode {
            let _ = write_python_json_value(out, &json!({"dry_run": true, "candidates": rows}));
        } else if !quiet {
            let _ = write_text(
                out,
                &format!("Dry run — {} videos need backfilling:\n", candidates.len()),
            );
            for candidate in &candidates {
                let _ = write_text(
                    out,
                    &format!(
                        "  {} → {}\n",
                        candidate.video_id,
                        candidate.missing.join(", ")
                    ),
                );
            }
        }
        return exit::SUCCESS;
    }

    if !json_mode && !quiet {
        let _ = write_text(out, &format!("Backfilling (limit: {limit})...\n"));
    }

    let downloads = download_dir(&view, &env);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = write_text(
                err,
                &format!("xpst backfill: cannot start the runtime: {error}\n"),
            );
            return exit::GENERAL;
        }
    };

    let mut results: Vec<Value> = Vec::new();
    let mut outcomes: Vec<LiveOutcome> = Vec::new();
    // The connected set: the destinations that actually have an uploader. The
    // shipped `engine.backfill` → `post_manual(missing_platforms)` records a row
    // per REQUESTED platform and asks whether an uploader exists, so a
    // requested-but-unconnected destination is `skipped_unconnected_result` — a
    // neutral skip, never a gate failure and never a silent drop.
    let connected = xpst_core::preflight::connected_destinations(&host);
    for candidate in &candidates {
        // The shipped `engine.backfill` file rule: `<download_dir>/<video_id>.mp4`,
        // one extension, no search. A record whose file is gone is a typed
        // per-target failure — the shipped engine warns and skips it, and
        // guessing a path would post the wrong video.
        let video_path =
            match xpst_publish::batch::resolve_backfill_target(&downloads, &candidate.video_id) {
                Ok(path) => path,
                Err(failure) => {
                    if !quiet && !json_mode {
                        let _ = write_text(out, &format!("{}\n", failure.message()));
                    }
                    continue;
                }
            };
        // The anti-bot gate, asked PER CANDIDATE with that candidate's own
        // `missing` set — the shipped `engine.backfill` → `post_manual(
        // missing_platforms)` shape (`engine.py:1370-1371`). Asking it once with
        // the REQUESTED target set stamped a gate failure onto a destination the
        // record was already posted to, where the shipped engine skips it.
        //
        // A destination `_content_refusal` settles first (`engine.py:143`) is
        // refused with its own sentence and never reaches the gate.
        let unsupported =
            xpst_publish::candidates::unsupported_video_destinations(&candidate.missing);
        // The gate is asked with the candidate's own missing set; a destination
        // `_content_refusal` settles is rendered as its format refusal instead
        // of the gate's deferral, so a candidate whose every missing destination
        // is a format refusal still produces its rows (and exits 10).
        let window_refusal = xpst_publish::candidates::batch_window_refusal_with(
            &env,
            &candidate.missing,
            &connected,
            &[],
            &unsupported,
        );
        if let Some(refusal) = &window_refusal {
            // The shipped `engine.backfill` appends `post_manual`'s own
            // `CrossPostResult`, whose `video_id` is the FILE-derived key
            // (`<stem>-<content_hash[:8]>`) — not the record it was selected
            // from — and whose caption is the record's.
            //
            // `post_manual` also ends with `self.state.save()`, so a candidate
            // the gate refused still materialises `state.json` with the facts it
            // already had (and a legacy `health` section gains `sources` at the
            // END). Leaving the seed untouched was a different document for the
            // same act.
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
            let code = xpst_publish::report::live_exit_code(refusal);
            results.push(xpst_publish::report::batch_cli(
                &xpst_publish::candidates::with_candidate_identity(
                    refusal,
                    &published_id,
                    &candidate.caption,
                ),
                code,
            ));
            outcomes.push(xpst_publish::candidates::with_candidate_identity(
                refusal,
                &published_id,
                &candidate.caption,
            ));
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
        let now = xpst_publish::now(&env);
        let account = |platform: &str| {
            let handle = view.python_text(platform, "username");
            if handle.trim().is_empty() {
                "default".to_owned()
            } else {
                handle
            }
        };
        let owner = format!("xpst-cli:{}", std::process::id());
        let adapters =
            |platform: &str| -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
                build_adapter(&view, &config_dir, platform)
            };
        let context = LiveContext {
            host: &host,
            config_dir: &config_dir,
            env: &env,
            now_ms: now.as_millisecond(),
            now: now.to_zoned_datetime(xpst_publish::window::local_zone()),
            account: &account,
            owner: &owner,
            shape: xpst_publish::compose::PlanShape::CLI,
            adapters: &adapters,
            // `backfill` is a BATCH surface: the shipped `engine.backfill` →
            // `post_manual` reaches `upload_to_platform` with
            // `ignore_window=False`, so outside the window the anti-bot gate
            // answers a FAILED row and nothing is queued.
            defer_outside_window: false,
        };
        let mut outcome = runtime.block_on(publish_live_with(&context, &request));
        // A plan whose every destination the content profile refused never
        // reaches the pipeline, so its report is empty and the batch document
        // would carry no rows. The shipped `post_manual` records one row per
        // requested platform, so the plan's own rows are merged in here.
        if let xpst_publish::live::LiveOutcome::Published {
            composition,
            report,
            ..
        } = &mut outcome
        {
            if report.entries().is_empty() {
                xpst_publish::candidates::merge_plan_destinations(report, composition);
            }
        }
        let code = xpst_publish::report::live_exit_code(&outcome);
        // `_result_to_dict`: the ENGINE's `CrossPostResult`, which is what the
        // shipped `backfill` serves — not the live `post` document.
        results.push(xpst_publish::report::batch_cli(&outcome, code));
        outcomes.push(outcome);
    }

    let batch = xpst_publish::batch::batch_outcome(&batch_results(&outcomes));
    let exit_code = batch["exit_code"].as_i64().unwrap_or(0) as i32;

    if json_mode {
        // The shipped `backfill` serves `_result_to_dict` rows — the ENGINE's
        // `CrossPostResult`, not the live `post` document — and names the exit
        // code only when the batch failed.
        let mut payload = json!({"status": "ok", "results": results});
        if exit_code != exit::SUCCESS {
            payload["exit_code"] = json!(exit_code);
        }
        let _ = write_python_json_value(out, &payload);
    } else if !quiet {
        for result in &results {
            let _ = write_text(out, &render_result(result));
        }
        if exit_code != exit::SUCCESS {
            let _ = write_text(
                out,
                &format!("{}\n", xpst_publish::batch::post_failure_message(exit_code)),
            );
        }
    }
    exit_code
}

/// `self.state.save()` — materialise `state.json` with the facts it already has.
///
/// The shipped `post_manual` ends with it whether or not anything published, and
/// `StateStore.save()` writes the in-memory document `_load()` already ran
/// `_ensure_state_keys` over. A candidate the gate refused therefore still
/// leaves a `state.json`, and a legacy `health` section gains `sources` at the
/// END.
fn materialise_state(config_dir: &Path) {
    if let Ok(mut manager) = xpst_state::StateManager::open(config_dir) {
        let _ = manager.save();
    }
}

/// The plain-text rendering of one `_result_to_dict` row.
fn render_result(result: &Value) -> String {
    let video_id = result.get("video_id").and_then(Value::as_str).unwrap_or("");
    let caption = result.get("caption").and_then(Value::as_str).unwrap_or("");
    let mut text = format!("{video_id}: {caption}\n");
    if let Some(platforms) = result.get("platforms").and_then(Value::as_object) {
        for (platform, entry) in platforms {
            text.push_str(&format!(
                "  - {platform}: {}\n",
                entry
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            ));
        }
    }
    text
}

pub use xpst_publish::batch::{candidates, Candidate};

/// The batch rule's view of the outcomes.
fn batch_results(outcomes: &[LiveOutcome]) -> Vec<xpst_publish::batch::BatchResult> {
    outcomes
        .iter()
        .enumerate()
        .map(|(index, outcome)| {
            xpst_publish::batch::result_from_live(&format!("result-{index}"), outcome)
        })
        .collect()
}

/// The download directory, exposed for the tests.
#[must_use]
pub fn downloads_for(
    view: &config_view::ConfigView,
    env: &dyn Fn(&str) -> Option<String>,
) -> std::path::PathBuf {
    download_dir(view, env)
}

/// Whether a path exists (a tiny helper so the caller reads like the Python).
#[must_use]
pub fn exists(path: &Path) -> bool {
    path.exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_destination_is_a_candidate() {
        let state = json!({
            "posted_videos": {
                "clip-1": {"caption": "one", "posted_to": {"youtube": {"id": "a"}}},
                "clip-2": {"caption": "two", "posted_to": {"youtube": {"id": "b"}, "x": {"id": "c"}}},
            }
        });
        let targets = vec!["youtube".to_string(), "x".to_string()];
        let found = candidates(&state, &targets, 10);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].video_id, "clip-1");
        assert_eq!(found[0].missing, vec!["x"]);
        assert_eq!(found[0].caption, "one");
    }

    #[test]
    fn an_empty_posted_to_object_is_not_a_missing_destination() {
        // The shipped engine creates the record for a failed attempt too, so the
        // question is whether the KEY exists, not whether it carries an id.
        let state = json!({
            "posted_videos": {
                "clip-1": {"posted_to": {"youtube": {}}},
            }
        });
        let found = candidates(&state, &["youtube".to_string()], 10);
        assert!(found.is_empty());
    }

    #[test]
    fn the_limit_applies_before_the_filter() {
        // `cli.py:1938` slices `list(posted_videos.items())[:limit]` FIRST and
        // only then asks which destinations are missing, so a fully-posted
        // record still consumes the budget.
        let state = json!({
            "posted_videos": {
                "a": {"posted_to": {"youtube": {"id": "y"}, "x": {"id": "x"}}},
                "b": {"posted_to": {}},
                "c": {"posted_to": {}},
            }
        });
        // The first record is complete, so `--limit 1` selects nothing at all.
        assert!(candidates(&state, &["youtube".to_string()], 1).is_empty());
        // `--limit 2` reaches `b` and stops there.
        let found = candidates(&state, &["youtube".to_string()], 2);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].video_id, "b");
    }
}
