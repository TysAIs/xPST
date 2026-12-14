//! `xpst failures retry` — re-post one recorded failure.
//!
//! Parity target: `src/xpst/cli.py::failures_retry` →
//! `xpst.services.recovery_service` (`plan_failure_retry`,
//! `execute_failure_retry`), which the MCP `xpst_failures_retry` tool calls too.
//!
//! **The target is resolved before anything is built.** `plan_failure_retry` is
//! side-effect free and answers the exact verdict the executing path will act
//! on, so a retry that is going to be refused never constructs an engine (which
//! runs crash recovery and can rotate state files). Four distinct refusals, each
//! with its own code:
//!
//! * `VIDEO_NOT_FOUND` — no record with that id;
//! * `NO_RECORDED_FAILURE` — the record has no `errors.<platform>`;
//! * `NO_LOCAL_FILE` — no `<download_dir>/*<id-suffix>*` media file;
//! * `RETRY_FAILED` — the destination was asked and refused.
//!
//! **`posted` is only true when the destination accepted the post.** The
//! payload's `attempted` records that a platform call was made at all, and
//! `scope: platform_upload` says where the effect lands. A retry that reports
//! `ok: true` for a refused upload is the fabricated-success class this service
//! exists to prevent.
//!
//! **The file search is the shipped glob.** `sorted(download_dir.glob(
//! f"*{video_id.split(':')[-1]}*"))` filtered to the four video suffixes — so a
//! composite id (`tiktok:123`) searches on `123`, and the first match in sorted
//! order wins. The rule lives in `xpst_publish::batch::resolve_retry_target` so
//! the MCP tool resolves the same file; a target that cannot be resolved is a
//! typed per-target failure (`TargetFailure::NoLocalFile`), never a silent skip.

use std::io::Write;
use std::path::Path;

use clap::ArgMatches;
use serde_json::{json, Value};
use xpst_config::output::{write_python_json_value, write_text};
use xpst_publish::live::{publish_live_with, LiveContext, LiveOutcome};
use xpst_publish::request::PostRequest;
use xpst_surface::preflight::Host;

use crate::commands::config_view;
use crate::commands::post::build_adapter;
use crate::commands::run::download_dir;
use crate::{exit, flag, leaf_string, GlobalOptions};

pub use xpst_publish::batch::{
    plan_failure_retry, resolve_retry_target, RetryPlan, TargetFailure, FAILURE_RETRY_SCOPE,
    RETRY_FAILED, RETRY_NO_LOCAL_FILE, RETRY_NO_RECORDED_FAILURE, RETRY_VIDEO_NOT_FOUND,
};

/// Run `xpst failures retry`.
pub fn run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json_mode = global.json || leaf.is_some_and(|m| flag(m, "opt:json"));
    let video_id = leaf_string(leaf, "arg:video_id").unwrap_or_default();
    let platform = leaf_string(leaf, "opt:platform").unwrap_or_default();

    let view = match config_view::resolve(global) {
        Ok(view) => view,
        Err(error) => return crate::commands::bootstrap::report(out, err, &error),
    };
    let config_dir = view.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();
    let host = Host::new(&view, &config_dir, &env);

    // The live-publish guard: a retry re-posts on its own, so it is off by
    // default like `run`. `failures retry` has no `--dry-run` in either engine,
    // so the switch is the only way in. The refusal comes before the target is
    // resolved, so a refused retry reads nothing and writes nothing.
    let guard = xpst_publish::guard::live_guard_for(&env, false, &host);
    if let Some(message) = guard.refusal() {
        if json_mode {
            let _ =
                write_python_json_value(out, &guard.refusal_payload().unwrap_or_else(|| json!({})));
        } else {
            let _ = xpst_surface::wrap::print_error(out, "Error: ", message);
        }
        return exit::GENERAL;
    }

    // Resolve the target BEFORE constructing anything: a retry that is going to
    // be refused must not run crash recovery or rotate a state file.
    // The record as the shipped `StateManager.get_video` returns it: the RAW
    // `posted_videos[video_id]` document, so the plan's `failure` block is
    // whatever the file holds rather than a re-serialised typed record.
    //
    // Read through the tolerant loader `status` uses, NOT through the typed
    // `StateManager`: the manager deserialises into `VideoRecord` and
    // re-serialises it, which ADDS the fields the file never had
    // (`timestamp: ""`, `count: 0`) to a seeded `{"error": "boom"}`. The
    // `batch` MCP scenario's `xpst_failures_retry` body caught exactly that.
    let state = xpst_state::status::effective_state(&config_dir);
    let record = state
        .get("posted_videos")
        .and_then(|videos| videos.get(&video_id))
        .cloned();
    let downloads = download_dir(&view, &env);
    let plan = plan_failure_retry(record.as_ref(), &downloads, &video_id, &platform);

    let payload = if plan.ok() {
        if json_mode {
            let _ = write_text(err, &format!("Retrying {video_id} on {platform}...\n"));
        } else {
            let _ = write_text(
                out,
                &format!(
                    "Retrying {video_id} on {platform} from {}...\n",
                    plan.media_path
                        .as_ref()
                        .and_then(|path| path.file_name())
                        .and_then(|name| name.to_str())
                        .unwrap_or_default()
                ),
            );
        }
        // The anti-bot gate: the shipped `execute_failure_retry` → `post_manual`
        // reaches `upload_to_platform` with `ignore_window=False`, so outside
        // 08:00–23:00 local the retry FAILS with `Outside posting hours
        // (8am-11pm), deferred` (`attempted: true`, `posted: false`,
        // `RETRY_FAILED`) and nothing is queued. The Rust engine used to defer
        // (queue a schedule entry) and then report `retry failed` with no
        // sentence at all.
        //
        // A destination `_content_refusal` settles first (`engine.py:143`) is
        // refused with its own sentence and never reaches the gate; a
        // requested-but-unconnected one is `skipped_unconnected_result` before
        // either (`engine.py:832-836`), because `post_manual` asks the uploader
        // map first.
        let requested = std::slice::from_ref(&plan.platform);
        let connected =
            xpst_core::preflight::connected_destinations(&Host::new(&view, &config_dir, &env));
        let unsupported = xpst_publish::candidates::unsupported_video_destinations(requested);
        match xpst_publish::candidates::batch_window_refusal_with(
            &env,
            requested,
            &connected,
            &[],
            &unsupported,
        ) {
            Some(refusal) => {
                // The shipped `execute_failure_retry` calls `post_manual`, whose
                // last act is `self.state.save()` — so a refused retry still
                // materialises `state.json` with the facts it already had (and a
                // legacy `health` section gains `sources` at the END).
                materialise_state(&config_dir);
                let document = xpst_publish::report::live_cli(
                    &refusal,
                    xpst_publish::report::live_exit_code(&refusal),
                );
                let sentence = document
                    .get("platforms")
                    .and_then(|platforms| platforms.get(&plan.platform))
                    .and_then(|row| row.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or(xpst_publish::candidates::BATCH_WINDOW_SENTENCE)
                    .to_string();
                plan.to_payload(
                    false,
                    true,
                    false,
                    None,
                    Some(RETRY_FAILED),
                    Some(&sentence),
                )
            }
            None => execute(&view, &config_dir, &env, &plan),
        }
    } else {
        plan.to_payload(false, false, false, None, None, None)
    };

    let ok = payload["ok"].as_bool().unwrap_or(false);
    if ok {
        if json_mode {
            let _ = write_python_json_value(out, &payload);
        } else {
            let _ = write_text(
                out,
                &format!(
                    "Retry succeeded: {}\n",
                    payload["post_url"].as_str().unwrap_or("posted")
                ),
            );
        }
        return exit::SUCCESS;
    }

    let error = payload.get("error").cloned().unwrap_or_else(|| json!({}));
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("retry failed")
        .to_string();
    if json_mode {
        // The shipped `cli.py:5800-5806` spreads `_error_payload(...)` over the
        // plan's own payload: `ok` is false and `error` is `{code, message,
        // video_id, platform}`, while the plan's `attempted`/`posted`/`failure`/
        // `media_path` survive — `_error_payload` only sets `ok` and `error`.
        // The document is therefore the plan's payload with those two replaced,
        // never a rebuilt one.
        let mut document = payload.clone();
        document["ok"] = json!(false);
        document["error"] = json!({
            "code": error.get("code").and_then(Value::as_str).unwrap_or("RETRY_FAILED"),
            "message": message,
            "video_id": video_id,
            "platform": platform,
        });
        let _ = write_python_json_value(out, &document);
    } else if payload["attempted"].as_bool().unwrap_or(false) {
        // The shipped `console.print(f"[red]Retry failed[/red]: {message}")`
        // wraps at the console width, so the sentence is rendered through the
        // ported Rich renderer rather than written as one long line.
        let _ = xpst_surface::wrap::print_error(out, "Retry failed: ", &message);
    } else {
        let _ = write_text(out, &format!("{message}\n"));
    }
    exit::GENERAL
}

/// `execute_failure_retry(engine, plan)`: one real upload to `plan.platform`.
fn execute(
    view: &config_view::ConfigView,
    config_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    plan: &RetryPlan,
) -> Value {
    let Some(media_path) = plan.media_path.clone() else {
        return plan.to_payload(false, false, false, None, None, None);
    };
    let host = Host::new(view, config_dir, env);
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
    let now = xpst_publish::now(env);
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
            build_adapter(view, config_dir, platform)
        };
    let context = LiveContext {
        host: &host,
        config_dir,
        env,
        now_ms: now.as_millisecond(),
        now: now.to_zoned_datetime(xpst_publish::window::local_zone()),
        account: &account,
        owner: &owner,
        shape: xpst_publish::compose::PlanShape::CLI,
        adapters: &adapters,
        // `failures retry` is a BATCH surface: the shipped
        // `execute_failure_retry` → `post_manual` reaches `upload_to_platform`
        // with `ignore_window=False`, so outside the window the anti-bot gate
        // answers a FAILED row and nothing is queued.
        defer_outside_window: false,
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            return plan.to_payload(
                false,
                true,
                false,
                None,
                Some(RETRY_FAILED),
                Some("cannot start the runtime"),
            )
        }
    };
    let outcome: LiveOutcome = runtime.block_on(publish_live_with(&context, &request));
    let document =
        xpst_publish::report::live_cli(&outcome, xpst_publish::report::live_exit_code(&outcome));
    let row = document
        .get("platforms")
        .and_then(|platforms| platforms.get(&plan.platform));
    let published = row
        .and_then(|entry| entry.get("success"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if published {
        // `state.clear_dead_letter_queue(video_id)` — the post landed, so the
        // failure record is bookkeeping.
        let _ = clear_dead_letter(config_dir, &plan.video_id);
        return plan.to_payload(
            false,
            true,
            true,
            row.and_then(|entry| entry.get("post_url"))
                .and_then(Value::as_str),
            None,
            None,
        );
    }
    let error = row
        .and_then(|entry| entry.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("retry failed");
    plan.to_payload(false, true, false, None, Some(RETRY_FAILED), Some(error))
}

/// `StateManager.clear_dead_letter_queue(video_id)` for one record.
fn clear_dead_letter(config_dir: &Path, video_id: &str) -> Result<(), xpst_state::StateError> {
    let mut manager = xpst_state::StateManager::open(config_dir)?;
    manager.clear_dead_letter_queue(video_id).map(|_| ())
}

/// `self.state.save()` — materialise `state.json` with the facts it already has.
///
/// The shipped `post_manual` ends with it whether or not anything published, and
/// `StateStore.save()` writes the in-memory document `_load()` already ran
/// `_ensure_state_keys` over. A batch attempt that published nothing therefore
/// still leaves a `state.json`, and a legacy `health` section gains `sources` at
/// the END. Writing only on a mutation left the file absent where the shipped
/// engine left a document.
fn materialise_state(config_dir: &Path) {
    if let Ok(mut manager) = xpst_state::StateManager::open(config_dir) {
        let _ = manager.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The RAW `posted_videos[video_id]` record, which is what the shipped
    /// `StateManager.get_video` hands the planner.
    fn record_with(platform: &str) -> Value {
        json!({
            "caption": "the caption",
            "posted_to": {},
            "errors": {platform: {"error": "boom", "timestamp": "t", "count": 1}},
        })
    }

    #[test]
    fn an_unknown_video_is_refused_with_its_own_code() {
        let plan = plan_failure_retry(None, Path::new("/nonexistent"), "x", "youtube");
        assert_eq!(plan.error_code.as_deref(), Some(RETRY_VIDEO_NOT_FOUND));
        assert_eq!(plan.error_message.as_deref(), Some("Unknown video id: x"));
        assert!(!plan.ok());
    }

    #[test]
    fn a_record_without_that_failure_is_refused() {
        let record = record_with("youtube");
        let plan = plan_failure_retry(Some(&record), Path::new("/nonexistent"), "clip", "x");
        assert_eq!(plan.error_code.as_deref(), Some(RETRY_NO_RECORDED_FAILURE));
        assert_eq!(
            plan.error_message.as_deref(),
            Some("clip has no recorded failure on x.")
        );
    }

    #[test]
    fn a_record_without_a_local_file_is_refused() {
        let dir = std::env::temp_dir().join(format!("xpst-retry-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let record = record_with("youtube");
        let plan = plan_failure_retry(Some(&record), &dir, "clip", "youtube");
        assert_eq!(plan.error_code.as_deref(), Some(RETRY_NO_LOCAL_FILE));
        assert!(plan
            .error_message
            .as_deref()
            .is_some_and(|text| text.starts_with("No local file for clip in ")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_composite_id_searches_on_its_suffix() {
        let dir = std::env::temp_dir().join(format!("xpst-retry-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("tiktok-123.mp4"), b"x").expect("media");
        let record = record_with("youtube");
        let plan = plan_failure_retry(Some(&record), &dir, "tiktok:123", "youtube");
        assert!(plan.ok(), "{:?}", plan.error_code);
        assert_eq!(
            plan.media_path
                .as_ref()
                .and_then(|path| path.file_name())
                .and_then(|name| name.to_str()),
            Some("tiktok-123.mp4")
        );
        assert_eq!(plan.caption, "the caption");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The typed per-target failure the CLI reports for an unresolvable target.
    ///
    /// `resolve_retry_target` is the shared rule; a caller that reported a bare
    /// "not found" instead of the shipped sentence would be a different
    /// document for the same fact.
    #[test]
    fn an_unresolvable_target_is_a_typed_failure_with_the_shipped_sentence() {
        let dir = std::env::temp_dir().join(format!("xpst-retry-typed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("tiktok_333.txt"), b"not a video").expect("text");
        let failure = resolve_retry_target(&dir, "tiktok:333").expect_err("no video file");
        assert_eq!(failure.code(), Some(RETRY_NO_LOCAL_FILE));
        assert_eq!(
            failure.message(),
            format!(
                "No local file for tiktok:333 in {}. Re-run the source cycle (`xpst run`) or \
                 post manually with `xpst post`.",
                dir.display()
            )
        );
        // …and the plan built from the same record carries it, so the CLI's
        // payload and the shared rule cannot disagree.
        let plan = plan_failure_retry(Some(&record_with("youtube")), &dir, "tiktok:333", "youtube");
        assert_eq!(plan.error_code.as_deref(), Some(RETRY_NO_LOCAL_FILE));
        assert_eq!(plan.error_message, Some(failure.message()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A resolvable target resolves to the file the shared rule names.
    #[test]
    fn a_known_target_resolves_to_its_local_file() {
        let dir = std::env::temp_dir().join(format!("xpst-retry-known-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let media = dir.join("tiktok_111.mp4");
        std::fs::write(&media, b"x").expect("media");
        let plan = plan_failure_retry(Some(&record_with("youtube")), &dir, "tiktok:111", "youtube");
        assert!(plan.ok(), "{:?}", plan.error_code);
        assert_eq!(plan.media_path.as_deref(), Some(media.as_path()));
        assert_eq!(
            resolve_retry_target(&dir, "tiktok:111").expect("the same file"),
            media
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_non_video_file_is_not_a_retry_target() {
        let dir = std::env::temp_dir().join(format!("xpst-retry-txt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("clip.txt"), b"x").expect("text");
        let record = record_with("youtube");
        let plan = plan_failure_retry(Some(&record), &dir, "clip", "youtube");
        assert_eq!(plan.error_code.as_deref(), Some(RETRY_NO_LOCAL_FILE));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_payload_shape_is_the_shipped_one() {
        let plan = RetryPlan {
            video_id: "v".to_string(),
            platform: "youtube".to_string(),
            failure: Some(json!({"error": "boom"})),
            media_path: Some(std::path::PathBuf::from("/tmp/v.mp4")),
            caption: "c".to_string(),
            error_code: None,
            error_message: None,
        };
        let payload = plan.to_payload(
            false,
            true,
            true,
            Some("https://example.invalid/p"),
            None,
            None,
        );
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["operation"], "failure_retry");
        assert_eq!(payload["scope"], "platform_upload");
        assert_eq!(payload["attempted"], true);
        assert_eq!(payload["posted"], true);
        assert_eq!(payload["error"], Value::Null);
        assert_eq!(payload["media_path"], "/tmp/v.mp4");
    }
}
