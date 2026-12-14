//! `xpst schedule run` — fire every due scheduled post.
//!
//! Parity target: `src/xpst/cli.py::schedule_run` → `ScheduleManager.get_due` /
//! `claim_due` / `requeue` / `mark_complete` (`src/xpst/schedule_manager.py`).
//!
//! The order is the safety order and it is the shipped one:
//!
//! 1. **A paused queue fires nothing.** The pause marker is a sibling file, and
//!    an unreadable marker fails CLOSED — releasing a queue an operator paused is
//!    worse than refusing to post. The command reports `paused` and exits 1.
//! 2. **`get_due()` selects, `claim_due()` claims.** The selection is
//!    `status == "pending"` and `scheduled_time <= now`, compared as instants (a
//!    legacy naive stamp is local wall clock). The claim moves each entry to
//!    `processing` under the cross-process lock, so cron and a daemon cannot both
//!    post it; a claim that finds nothing reports `nothing_due` with the
//!    `claimed by another worker` note.
//! 3. **Each entry fires through the composition root.** A text entry posts its
//!    caption; a media entry posts its file. The route is resolved from the
//!    entry's stored `content_type` (or, for a legacy entry, from the media file
//!    itself) — never from a guess.
//! 4. **A deferral is a requeue, not a failure.** When every destination of an
//!    entry deferred (the posting window), the entry goes back to `pending` with
//!    the window's own resume instant, so the next tick fires it.
//!
//! **Exit codes.** `0` when something published or nothing was due; otherwise the
//! shared batch family. A paused queue exits 1 (`EXIT_GENERAL`), exactly as the
//! shipped command does.

use std::io::Write;
use std::path::Path;

use clap::ArgMatches;
use serde_json::{json, Value};
use xpst_config::output::{write_python_json_value, write_text};
use xpst_publish::live::{publish_live_with, LiveContext, LiveOutcome};
use xpst_publish::request::PostRequest;
use xpst_surface::preflight::Host;

use crate::commands::config_view::{self, ConfigView};
use crate::commands::post::build_adapter;
use crate::{exit, flag, GlobalOptions};

/// Run `xpst schedule run`.
pub fn run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json_mode = global.json || leaf.is_some_and(|m| flag(m, "opt:json"));
    let quiet = global.quiet;
    let dry_run = leaf.is_some_and(|m| flag(m, "opt:dry-run"));

    let view = match config_view::resolve(global) {
        Ok(view) => view,
        Err(error) => return crate::commands::bootstrap::report(out, err, &error),
    };
    let config_dir = view.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();
    let host = Host::new(&view, &config_dir, &env);

    // ── 1. The pause marker ────────────────────────────────────────────────
    let pause = xpst_state::schedule::pause_state(&config_dir);
    if pause["paused"].as_bool().unwrap_or(false) {
        if json_mode {
            let mut payload = json!({"status": "paused", "processed": 0});
            payload["paused"] = pause["paused"].clone();
            payload["paused_at"] = pause["paused_at"].clone();
            payload["reason"] = pause["reason"].clone();
            let _ = write_python_json_value(out, &payload);
        } else if !quiet {
            let _ = write_text(
                out,
                "Queue is paused — no entry will fire. Run xpst schedule resume first.\n",
            );
        }
        return exit::GENERAL;
    }

    // The live-publish guard: a cron-fired `schedule run` publishes on its own,
    // so it is off by default like `run`. `--dry-run` is always allowed. The
    // refusal sits after the pause marker (a paused queue is the operator's own
    // answer) and before `get_due()`, so a refused tick claims nothing and
    // leaves the queue untouched. `live_guard_for` also honours
    // `schedule.posting_paused`, which the queue marker does not cover.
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

    let now = xpst_publish::now(&env);

    // ── 2. Selection, then the claim ───────────────────────────────────────
    let due = xpst_state::fire::get_due(&config_dir, now);
    if due.is_empty() {
        if json_mode {
            let _ = write_python_json_value(out, &json!({"status": "nothing_due", "processed": 0}));
        } else if !quiet {
            let _ = write_text(out, "No scheduled posts are due.\n");
        }
        return exit::SUCCESS;
    }

    if dry_run {
        if json_mode {
            let posts: Vec<Value> = due
                .iter()
                .map(|entry| json!({"id": entry["id"], "status": "would_post"}))
                .collect();
            let _ = write_python_json_value(
                out,
                &json!({"status": "dry_run", "count": due.len(), "posts": posts}),
            );
        } else if !quiet {
            let _ = write_text(out, &format!("Found {} due post(s)\n", due.len()));
            for entry in &due {
                let _ = write_text(
                    out,
                    &format!(
                        "  Would post: {} — {} → {}\n",
                        entry["id"].as_str().unwrap_or(""),
                        entry
                            .get("video_path")
                            .and_then(Value::as_str)
                            .filter(|path| !path.trim().is_empty())
                            .and_then(|path| Path::new(path).file_name())
                            .and_then(|name| name.to_str())
                            .unwrap_or("text post"),
                        entry
                            .get("platforms")
                            .and_then(Value::as_array)
                            .map(|names| names
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<&str>>()
                                .join(", "))
                            .unwrap_or_else(|| "all".to_string())
                    ),
                );
            }
        }
        return exit::SUCCESS;
    }

    let claimed = match xpst_state::fire::claim_due(&config_dir, now) {
        Ok(claimed) => claimed,
        Err(error) => {
            let _ = write_text(err, &format!("xpst schedule run: cannot claim: {error}\n"));
            return exit::GENERAL;
        }
    };
    if claimed.is_empty() {
        if json_mode {
            let _ = write_python_json_value(
                out,
                &json!({
                    "status": "nothing_due",
                    "processed": 0,
                    "note": "claimed by another worker",
                }),
            );
        } else if !quiet {
            let _ = write_text(out, "Due posts were claimed by another worker.\n");
        }
        return exit::SUCCESS;
    }

    // ── 3. Fire each claimed entry ─────────────────────────────────────────
    //
    // The loop is [`fire_claimed`], which takes the adapter factory as a
    // parameter: production passes the same `build_adapter` the CLI's `post` and
    // the MCP `xpst_post` build, and a test passes a scripted one. Nothing about
    // the fire path changes with the factory — a missing credential is still the
    // uploader's own per-destination failure, settled by the composition root.
    let host = Host::new(&view, &config_dir, &env);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = write_text(
                err,
                &format!("xpst schedule run: cannot start the runtime: {error}\n"),
            );
            return exit::GENERAL;
        }
    };
    let adapters =
        |platform: &str| -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
            build_adapter(&view, &config_dir, platform)
        };
    let fire = FireContext {
        view: &view,
        config_dir: &config_dir,
        env: &env,
        host: &host,
        runtime: &runtime,
        now,
        adapters: &adapters,
    };
    let batch = fire_claimed(&fire, &claimed, json_mode, quiet, out);

    // ── 4. The batch verdict ───────────────────────────────────────────────
    let exit_code = batch.exit_code();

    if json_mode {
        let posts: Vec<Value> = claimed
            .iter()
            .map(|entry| json!({"id": entry["id"], "status": "pending"}))
            .collect();
        let mut payload = json!({
            "status": "processing",
            "count": claimed.len(),
            "posts": posts,
        });
        if exit_code != exit::SUCCESS {
            payload["exit_code"] = json!(exit_code);
        }
        let _ = write_python_json_value(out, &payload);
    } else if !quiet {
        let _ = write_text(
            out,
            &format!("\nProcessed {} scheduled post(s)\n", claimed.len()),
        );
        if exit_code != exit::SUCCESS {
            let _ = write_text(
                out,
                &format!("{}\n", xpst_publish::batch::post_failure_message(exit_code)),
            );
        }
    }
    exit_code
}

/// Everything the fire loop reads, so the loop can be driven by a test with a
/// scripted adapter factory instead of the credential store.
pub struct FireContext<'a> {
    pub view: &'a ConfigView,
    pub config_dir: &'a Path,
    pub env: &'a dyn Fn(&str) -> Option<String>,
    pub host: &'a Host<'a>,
    pub runtime: &'a tokio::runtime::Runtime,
    /// The comparison clock (`xpst_publish::now`), also the `mark_complete`
    /// stamp.
    pub now: jiff::Timestamp,
    /// The adapter factory. Production passes `build_adapter` — the same
    /// `xpst_publish::live::build_live_adapter` the CLI's `post` and the MCP
    /// `xpst_post` build — so a missing credential stays the uploader's own
    /// per-destination failure rather than a pre-flight refusal here.
    pub adapters:
        &'a dyn Fn(&str) -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>>,
}

/// What the fire loop did, for the batch verdict and the JSON document.
pub struct BatchFire {
    /// Whether any entry published something.
    pub published: bool,
    /// The per-entry exit codes of the entries that failed.
    pub failure_codes: Vec<i32>,
    /// The outcomes, in fire order.
    pub outcomes: Vec<LiveOutcome>,
}

impl BatchFire {
    /// The shipped `_aggregate_post_exit_code`: any entry that published makes
    /// the batch a success, otherwise the shared family of the entries that
    /// failed (one distinct code is that code; several collapse to `GENERAL`).
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        if self.published || self.failure_codes.is_empty() {
            return exit::SUCCESS;
        }
        let mut codes = self.failure_codes.clone();
        codes.sort_unstable();
        codes.dedup();
        match codes.as_slice() {
            [single] => *single,
            _ => exit::GENERAL,
        }
    }
}

/// Fire every claimed entry through the composition root, in claim order.
///
/// One `publish_live_with` per entry (never a re-implemented loop): the entry's
/// route decides the `PostRequest`, the anti-bot gate is asked the BATCH way for
/// the entry's own route, an all-deferred entry is REQUEUED with the window's
/// resume instant, and everything else is `mark_complete`d with the shipped
/// `post_results` document.
pub fn fire_claimed(
    fire: &FireContext<'_>,
    claimed: &[Value],
    json_mode: bool,
    quiet: bool,
    out: &mut dyn Write,
) -> BatchFire {
    let mut batch = BatchFire {
        published: false,
        failure_codes: Vec::new(),
        outcomes: Vec::new(),
    };
    for entry in claimed {
        let entry_id = entry["id"].as_str().unwrap_or_default().to_string();
        let route = entry_fire_route(entry);
        let video_path = entry
            .get("video_path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        if route != "text" && !Path::new(&video_path).exists() {
            if !json_mode && !quiet {
                let _ = write_text(
                    out,
                    &format!("  ✗ {entry_id}: file not found — {video_path}\n"),
                );
            }
            let _ = xpst_state::fire::mark_complete(
                fire.config_dir,
                &entry_id,
                false,
                Some(&format!("File not found: {video_path}")),
                None,
                fire.now,
            );
            batch.failure_codes.push(exit::GENERAL);
            continue;
        }

        let request = request_for(entry, &route);
        // The anti-bot gate: the shipped fire path reaches `upload_to_platform`
        // with `ignore_window=False`, so outside 08:00–23:00 local every
        // destination fails with `Outside posting hours (8am-11pm), deferred`
        // and the entry is marked FAILED — nothing is queued and nothing is
        // requeued. (The Rust engine used to defer, which is the manual
        // surfaces' behaviour, and then requeued the entry.)
        //
        // A destination `_content_refusal` settles first (`engine.py:143`) is
        // refused with its own sentence and never reaches the gate — and the
        // format it is asked about is the ENTRY's route: a text entry fires
        // through `post_text`, which asks `_content_refusal(platform, "text")`,
        // so a text entry to a video-only destination is a `UNSUPPORTED_FORMAT`
        // row naming the text format (the Rust engine asked about video, found
        // nothing to refuse, and reported no row at all).
        //
        // The connected set is the shipped `post_manual`'s uploader map: a
        // requested-but-unconnected destination is `skipped_unconnected_result`
        // and never reaches the gate, so it must not be stamped with the gate's
        // deferral (which made the entry a requeue where the shipped engine
        // marked it failed).
        let requested = request.platforms.clone().unwrap_or_default();
        let connected = xpst_core::preflight::connected_destinations(fire.host);
        let unsupported =
            xpst_publish::candidates::unsupported_destinations_for(&requested, &route);
        let window_refusal = xpst_publish::candidates::batch_window_refusal_for_format(
            fire.env,
            &requested,
            &connected,
            &[],
            &unsupported,
            &route,
        );
        let account = |platform: &str| {
            let handle = fire.view.python_text(platform, "username");
            if handle.trim().is_empty() {
                "default".to_owned()
            } else {
                handle
            }
        };
        let owner = format!("xpst-cli:{}", std::process::id());
        let context = LiveContext {
            host: fire.host,
            config_dir: fire.config_dir,
            env: fire.env,
            now_ms: fire.now.as_millisecond(),
            now: fire
                .now
                .to_zoned_datetime(xpst_publish::window::local_zone()),
            account: &account,
            owner: &owner,
            shape: xpst_publish::compose::PlanShape::CLI,
            adapters: fire.adapters,
            // `schedule run` is a BATCH surface: the shipped fire path reaches
            // `upload_to_platform` with `ignore_window=False`, so outside the
            // window the anti-bot gate answers a FAILED row and the entry is
            // marked failed — nothing is queued.
            defer_outside_window: false,
        };
        let outcome = match &window_refusal {
            Some(refusal) => {
                // The shipped fire path calls `engine.post_manual` /
                // `engine.post_text`, both of which end with
                // `self.state.save()` — so an entry the gate refused still
                // materialises `state.json` with the facts it already had (and a
                // legacy `health` section gains `sources` at the END). Writing
                // nothing left the file ABSENT where the shipped engine left a
                // 491-byte document.
                materialise_state(fire.config_dir);
                refusal.clone()
            }
            None => fire.runtime.block_on(publish_live_with(&context, &request)),
        };
        let code = xpst_publish::report::live_exit_code(&outcome);

        // G11 on the fire path: all-deferred is a requeue, not a failure.
        //
        // The shipped `cli.py:6839` branch asks `metadata.deferred` on every
        // row — the anti-bot gate's answer is `success=False,
        // outcome="failed"` carrying that marker — and requeues the entry with
        // the window's own resume instant. The Rust engine asked the outcome
        // WORD, so the gate's row was marked `failed` instead.
        if let Some(resume) = all_deferred_resume(&outcome) {
            let _ = xpst_state::fire::requeue(
                fire.config_dir,
                &entry_id,
                resume,
                Some("deferred: outside posting window"),
            );
            if !json_mode && !quiet {
                let _ = write_text(
                    out,
                    &format!("  ⏸ {entry_id}: deferred (window), requeued\n"),
                );
            }
            continue;
        }

        // The shipped `post_results` is `{platform: upload_result.to_dict()}` —
        // the CLI-shaped entry, which carries `metadata` (the `caption_sent`
        // the uploader actually sent) and omits `retryable` unless the uploader
        // declared a class.
        let post_results = match &outcome {
            LiveOutcome::Published { report, .. } => {
                let mut rows = serde_json::Map::new();
                for entry in report.entries() {
                    if let Some(destination) = entry.outcome.as_ref() {
                        rows.insert(
                            entry.platform.clone(),
                            xpst_publish::report::upload_result_to_dict(
                                &entry.platform,
                                destination,
                            ),
                        );
                    }
                }
                Value::Object(rows)
            }
            _ => json!({}),
        };
        // The shipped `success` is `result.all_success` — `all(is_published)`
        // over EVERY row, `skipped_unconnected` included — not the batch exit
        // code. A fire whose only destination is unconnected is a FAILED entry
        // with the skip's own sentence (and the batch still exits 0, because
        // nothing was attempted and nothing failed); reading the exit code made
        // it a `completed` entry with no error at all.
        let success = all_rows_published(&post_results);
        // The shipped `error_msg` is `"; ".join(f"{p}: {ur.error}" for p, ur in
        // result.results.items() if not ur.success)` — built from the ENGINE's
        // result, whose `success` is `is_published`. A destination that was
        // attempted and failed is named; a deferred one is not a failure.
        let error = if success {
            None
        } else {
            Some(failure_summary(&post_results))
        };
        let _ = xpst_state::fire::mark_complete(
            fire.config_dir,
            &entry_id,
            success,
            error.as_deref(),
            Some(post_results),
            fire.now,
        );
        if success {
            batch.published = true;
        } else {
            batch.failure_codes.push(code);
        }
        if !json_mode && !quiet {
            if success {
                let _ = write_text(out, &format!("  ✓ {entry_id}: posted successfully\n"));
            } else {
                let _ = write_text(
                    out,
                    &format!("  ⚠ {entry_id}: partial — {}\n", error.unwrap_or_default()),
                );
            }
        }
        batch.outcomes.push(outcome);
    }
    batch
}

/// `self.state.save()` — materialise `state.json` with the facts it already has.
///
/// The shipped fire path calls `engine.post_manual` / `engine.post_text`, both of
/// which end with `self.state.save()`, and `StateStore.save()` writes the
/// in-memory document `_load()` already ran `_ensure_state_keys` over. An entry
/// the gate refused therefore still leaves a `state.json`, and a legacy `health`
/// section gains `sources` at the END.
fn materialise_state(config_dir: &Path) {
    if let Ok(mut manager) = xpst_state::StateManager::open(config_dir) {
        let _ = manager.save();
    }
}

/// `entry_fire_route(entry)`: `video`, `image`, `carousel` or `text`.
///
/// A stored `content_type` always wins; a legacy entry (no stored route) is
/// classified by its media file, and a file that is neither video nor image (a
/// placeholder `.txt`) fires as TEXT — its caption, not its path, is the post.
#[must_use]
pub fn entry_fire_route(entry: &Value) -> String {
    let stored = entry
        .get("content_type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if stored == "carousel" {
        let media = entry
            .get("media_paths")
            .and_then(Value::as_array)
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|path| !path.trim().is_empty())
                    .count()
            })
            .unwrap_or(0);
        return if media >= 2 { "carousel" } else { "video" }.to_string();
    }
    if matches!(stored.as_str(), "video" | "image" | "text") {
        return stored;
    }
    let media_paths = entry
        .get("media_paths")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let media_count = media_paths
        .iter()
        .filter_map(Value::as_str)
        .filter(|path| !path.trim().is_empty())
        .count();
    if media_count >= 2 {
        return "carousel".to_string();
    }
    let primary = entry
        .get("video_path")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            media_paths
                .iter()
                .filter_map(Value::as_str)
                .find(|path| !path.trim().is_empty())
                .map(str::to_string)
        });
    match primary {
        Some(path) => match xpst_source::extensions::media_kind(&path) {
            "video" => "video".to_string(),
            "image" => "image".to_string(),
            _ => "text".to_string(),
        },
        None => "text".to_string(),
    }
}

/// The `PostRequest` one schedule entry becomes.
fn request_for(entry: &Value, route: &str) -> PostRequest {
    let caption = entry
        .get("caption")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let platforms = entry
        .get("platforms")
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<String>>()
        })
        .filter(|names| !names.is_empty());
    let mut caption_for = std::collections::BTreeMap::new();
    if let Some(overrides) = entry
        .get("per_platform_captions")
        .and_then(Value::as_object)
    {
        for (platform, text) in overrides {
            if let Some(text) = text.as_str() {
                caption_for.insert(
                    platform.trim().to_ascii_lowercase(),
                    xpst_surface::content_request::DestinationOverride {
                        text: Some(text.to_string()),
                        content_type: None,
                    },
                );
            }
        }
    }
    let media_paths = if route == "text" {
        Vec::new()
    } else {
        let mut paths: Vec<String> = entry
            .get("media_paths")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|path| !path.trim().is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if paths.is_empty() {
            if let Some(path) = entry
                .get("video_path")
                .and_then(Value::as_str)
                .filter(|path| !path.trim().is_empty())
            {
                paths.push(path.to_string());
            }
        }
        paths
    };
    PostRequest {
        media_paths,
        body: caption,
        content_type: Some(route.to_string()),
        platforms,
        all_connected: false,
        visibility: None,
        video_mode: None,
        caption_for,
        now: false,
        // A scheduled entry fires through `post_manual`/`post_text`, which key
        // on the file (or the text); the entry's own id is the schedule store's,
        // not a `posted_videos` key.
        record_id: None,
        // A scheduled entry fires through `post_manual`, which passes
        // `source_platform="local"`.
        source_platform: None,
    }
}

/// The resume instant when EVERY destination of an outcome deferred.
///
/// `None` when anything published, failed or was skipped — only an all-deferred
/// entry is a requeue.
fn all_deferred_resume(outcome: &LiveOutcome) -> Option<Option<jiff::Timestamp>> {
    let LiveOutcome::Published { report, .. } = outcome else {
        return None;
    };
    let rows = report.entries();
    if rows.is_empty() {
        return None;
    }
    // The shipped `_deferred_rows` is `not ur.success and metadata.deferred` —
    // the marker, not the state word. A gate row is `state: "failed"` carrying
    // `metadata.deferred`, so asking the state word never matched it; and a row
    // that failed for another reason (a content refusal, an uploader error) is
    // not a deferral, so a mixed fire is a FAILED entry, not a requeue.
    for entry in rows {
        let deferred = match entry.outcome.as_ref() {
            Some(xpst_pipeline::outcome::DestinationOutcome::Failed(failed)) => {
                failed.metadata.get("deferred").and_then(Value::as_bool) == Some(true)
            }
            // A provider's own deferral (a 429, a pacing wait): the shipped
            // uploader answers `metadata.deferred` for those too, and the
            // pipeline records the wait as a `Deferred` outcome.
            Some(xpst_pipeline::outcome::DestinationOutcome::Deferred(_)) => true,
            _ => false,
        };
        if !deferred {
            return None;
        }
    }
    // The instant is the gate's own `resume_after`; a provider deferral carries
    // its wait in milliseconds and has no ISO stamp, so it requeues with none.
    Some(xpst_publish::candidates::window_resume_after(outcome))
}

/// `CrossPostResult.all_success`: every row published, and there was at least
/// one row.
///
/// The shipped `update_status` is `all(r.is_published for r in results.values())
/// and len(results) > 0`, so a `skipped_unconnected` row (which is not published)
/// makes the entry a failure — the batch verdict is a different question and
/// still exits 0 for it.
fn all_rows_published(post_results: &Value) -> bool {
    let Some(rows) = post_results.as_object() else {
        return false;
    };
    !rows.is_empty()
        && rows
            .values()
            .all(|entry| entry.get("success").and_then(Value::as_bool) == Some(true))
}

/// The `; `-joined per-destination failure sentences (`error_msg`).
fn failure_summary(post_results: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(platforms) = post_results.as_object() {
        for (platform, entry) in platforms {
            if entry.get("success").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(error) = entry.get("error").and_then(Value::as_str) {
                parts.push(format!("{platform}: {error}"));
            }
        }
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_route_wins() {
        let entry = json!({"content_type": "text", "video_path": "/tmp/clip.mp4"});
        assert_eq!(entry_fire_route(&entry), "text");
        let entry = json!({"content_type": "image", "video_path": "/tmp/clip.mp4"});
        assert_eq!(entry_fire_route(&entry), "image");
    }

    #[test]
    fn a_legacy_entry_is_classified_by_its_file() {
        let entry = json!({"video_path": "/tmp/clip.mp4"});
        assert_eq!(entry_fire_route(&entry), "video");
        let entry = json!({"video_path": "/tmp/clip.jpg"});
        assert_eq!(entry_fire_route(&entry), "image");
        // A placeholder .txt is a TEXT post: its caption, not its path.
        let entry = json!({"video_path": "/tmp/clip.txt"});
        assert_eq!(entry_fire_route(&entry), "text");
        let entry = json!({"video_path": ""});
        assert_eq!(entry_fire_route(&entry), "text");
    }

    #[test]
    fn a_carousel_needs_two_media_paths() {
        let entry = json!({"content_type": "carousel", "media_paths": ["/a.jpg", "/b.jpg"]});
        assert_eq!(entry_fire_route(&entry), "carousel");
        let entry = json!({"content_type": "carousel", "media_paths": ["/a.jpg"]});
        assert_eq!(entry_fire_route(&entry), "video");
    }
}
