//! `xpst run` — one check-and-post cycle.
//!
//! Parity target: `src/xpst/cli.py::run` → `_run_check_and_post` →
//! `CrossPostEngine.check_and_post`. The command is the composition of four
//! pieces that already exist and were byte-compared against the Python engine
//! (the harness that did it was removed in M0.2):
//!
//! 1. **the destination set** — `_refuse_unless_routed`: the format route ∩
//!    connected accounts, refused with the canonical `NO_CONNECTED_ACCOUNTS`
//!    error (exit 2) when nothing is connected. A run with no destination
//!    publishes nothing, so it is refused *before* the source is asked;
//! 2. **the pidfile guard** — `PidfileLock`, the same `xpst.pid` file the
//!    shipped engine locks, so a `run` cannot overlap a `watch` or a `serve`
//!    loop and double-post;
//! 3. **the source fetch** — `xpst-source`'s service, which records a failure in
//!    `health.sources.<name>` and reports it instead of claiming "nothing new";
//! 4. **the publish** — `xpst_publish::live::publish_live_with`, the one
//!    composition root, once per new video.
//!
//! **Exit codes.** `0` when something published or there was nothing to do;
//! otherwise the shared batch family (`4` quota, `3` auth, `10` unavailable,
//! `1` general). A source that could not be fetched is a per-candidate failure
//! and exits `1` — never `0` with an empty `results` list.
//!
//! **Divergences, recorded in the parity ledger, removed in M0.2:** the shipped engine encodes
//! media before uploading (no Rust encoder exists), so a video is published from
//! the file the source produced; the network probe is reported but never blocks
//! (the shipped engine only warns); and text mode renders plain lines instead of
//! Rich's output (`--json` is the parity surface).

use std::io::Write;
use std::path::PathBuf;

use clap::ArgMatches;
use serde_json::{json, Value};
use xpst_config::output::{write_python_json_value, write_text};
use xpst_publish::live::LiveOutcome;
use xpst_source::service::{FetchOutcome, SourceService};
use xpst_surface::preflight::Host;

use crate::commands::config_view::{self, ConfigView};
use crate::commands::pidfile::Pidfile;
use crate::{exit, flag, leaf_string, GlobalOptions};

/// Run `xpst run`.
pub fn run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json_mode = global.json || leaf.is_some_and(|m| flag(m, "opt:json"));
    let quiet = global.quiet;
    let dry_run = leaf.is_some_and(|m| flag(m, "opt:dry-run"));
    let source = leaf_string(leaf, "opt:source").unwrap_or_else(|| "tiktok".to_string());
    let bidirectional = leaf.is_some_and(|m| flag(m, "opt:bidirectional")) || source == "all";

    let view = match config_view::resolve(global) {
        Ok(view) => view,
        Err(error) => return crate::commands::bootstrap::report(out, err, &error),
    };
    let config_dir = view.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();
    let host = Host::new(&view, &config_dir, &env);

    // ── 1. The destination set, before anything else ───────────────────────
    //
    // The shipped `run` prints the first-run nudge BEFORE the refusal
    // (`_maybe_show_onboarding_hint` runs first), and never under `--json` or
    // `--quiet`. It gates on the persisted `first_run_complete` flag only.
    if !json_mode && !quiet && !first_run_complete(&view) {
        let _ = write_text(
            out,
            "First-run setup is not complete — run xpst wizard to connect your accounts.\n",
        );
    }

    // The destination set is the CONNECTED set, not the video route: the shipped
    // `check_and_post` iterates `engine._platforms` — every initialised uploader
    // (`engine.py:708`) — and `_process_video` has no `_content_refusal`, so a
    // text-only destination beside a video one reaches `upload_to_platform` and
    // fails in the ENCODER (`Encoding failed: Unknown platform: <p>`). Using the
    // video route dropped that destination from the document entirely, and made
    // `filter_new` call a video that is live on YouTube and still missing on
    // Bluesky "fully posted" — a `no_new_videos`/exit 0 where the shipped engine
    // reports a partial failure.
    //
    // The video route still decides the ZERO-destination refusal: a run whose
    // connected accounts accept no video is refused with the resolver's own
    // `NO_ROUTE_FOR_FORMAT` (exit 2) before the source is asked.
    let (targets, connected) = match resolve_run_targets(&view, &config_dir, &env) {
        Ok(resolved) => resolved,
        Err((code, reason)) => {
            return refuse_no_destinations(out, err, json_mode, quiet, &code, &reason);
        }
    };

    // ── 1b. The live-publish guard ─────────────────────────────────────────
    //
    // A batch command publishes to whatever profile it resolves, so a bare
    // `xpst run` posts to the operator's real accounts — which is what happened
    // during this tranche's review. It is off by default and needs
    // `XPST_ALLOW_LIVE_PUBLISH=1`; `--dry-run` is always allowed. The refusal
    // sits after the destination refusal (a run with nothing connected is a
    // diagnosis, not a publish) and before the pidfile, the source fetch and the
    // journal, so a refused run writes nothing at all.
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

    // ── 2. The pidfile guard ───────────────────────────────────────────────
    let _guard = match Pidfile::acquire(&config_dir) {
        Ok(guard) => guard,
        Err(error) => {
            if !quiet {
                // The shipped `run` prints this with `console.print`, which is
                // stdout — not stderr — and it prints it even under `--json`
                // (there is no JSON envelope for the pidfile refusal). Rich
                // wraps it at the console width, so it goes through the ported
                // renderer.
                let _ = xpst_surface::wrap::print_error(
                    out,
                    "Error: ",
                    &format!("Another xPST instance is already running. {error}"),
                );
            }
            return exit::GENERAL;
        }
    };

    // ── 3. The source fetch ────────────────────────────────────────────────
    let service = SourceService::new(view.clone(), &config_dir);
    let network = xpst_surface::net::check_network();
    if !network.online && !quiet {
        // The shipped `run` prints this with `console.print`, which is STDOUT —
        // even under `--json`, so the payload is the tail of the stream rather
        // than the whole of it — and it adds a second line unless `--dry-run`.
        // Both facts are part of the compared bytes.
        let _ = xpst_surface::wrap::print_error(out, "xPST is offline: ", &network.detail);
        if !dry_run {
            for line in xpst_surface::wrap::wrap(
                "Nothing will be posted during this run. Local state is readable; retry once \
                 connectivity returns.",
                80,
            ) {
                let _ = write_text(out, &format!("{line}\n"));
            }
        }
    }

    // ── 3a. The bidirectional cycle is a different cycle ───────────────────
    //
    // `check_and_post_bidirectional` refuses OUTSIDE the posting window before
    // it fetches anything (`engine.py:1646`), keys its records on the composite
    // `source:video_id`, and cross-posts to the OTHER platforms only. It is not
    // "fetch every source and publish to the run's targets", so it gets its own
    // path rather than a flag on the unidirectional one.
    if bidirectional {
        return run_bidirectional(
            global,
            leaf,
            out,
            err,
            &view,
            &config_dir,
            &env,
            &host,
            &service,
            &network,
            dry_run,
            json_mode,
            quiet,
        );
    }

    let sources: Vec<String> = vec![source.clone()];

    let mut fetched: Vec<xpst_source::service::VideoMetadata> = Vec::new();
    let mut failures: Vec<Value> = Vec::new();
    for name in &sources {
        match service.fetch(name, 5) {
            FetchOutcome::Fetched(videos) => fetched.extend(videos),
            // A source that could not be asked is a per-candidate failure: the
            // run reports it and exits non-zero rather than claiming there was
            // nothing to post.
            FetchOutcome::Failed { source, error } => {
                failures.push(json!({
                    "source": source,
                    "error": error,
                }));
            }
            // An UNCONFIGURED source is not a failure — the shipped engine logs
            // it and reports `no_new_videos` with exit 0, because "you have not
            // configured TikTok" is not "TikTok is broken".
            FetchOutcome::Unconfigured { .. } => {}
        }
    }

    // The state document the "is this new?" question is asked against.
    let state = xpst_state::status::effective_state(&config_dir);
    let new_videos = SourceService::filter_new(fetched, &state, &targets);

    if dry_run {
        // The shipped dry run serves `list(engine._platforms.keys())` — the
        // CONNECTED set, not the video route (`cli.py:744`). Serving the route
        // reported `["youtube"]` where the shipped engine reports
        // `["youtube", "bluesky"]` for the same profile.
        let payload = json!({
            "dry_run": true,
            "network": network.to_value(),
            "videos": new_videos.iter().map(|video| json!({
                "video_id": video.video_id,
                "caption": truncate(&video.caption, 50),
                "targets": connected,
            })).collect::<Vec<Value>>(),
        });
        if json_mode {
            let _ = write_python_json_value(out, &payload);
        } else if !quiet {
            let _ = write_text(out, &render_dry_run(&new_videos, &connected));
        }
        return exit::SUCCESS;
    }

    // ── 4. The publish, once per new video ─────────────────────────────────
    //
    // The shipped `_run_check_and_post` announces the cycle before it fetches
    // anything: `xPST - Checking <source> for new videos...`, on stdout, never
    // under `--json` or `--quiet`. (The bidirectional banner belongs to the
    // bidirectional path, which has its own function.)
    if !json_mode && !quiet {
        let _ = write_text(
            out,
            &format!("xPST - Checking {source} for new videos...\n"),
        );
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = write_text(err, &format!("xpst run: cannot start the runtime: {error}"));
            return exit::GENERAL;
        }
    };

    let downloads = download_dir(&view, &env);
    let owner = format!("xpst-cli:{}", std::process::id());
    let batch = xpst_publish::candidates::BatchContext {
        runtime: Some(&runtime),
        view: &view,
        config_dir: &config_dir,
        env: &env,
        host: &host,
        owner: &owner,
        shape: xpst_publish::compose::PlanShape::CLI,
    };
    let mut results: Vec<Value> = Vec::new();
    let mut batch_runs: Vec<xpst_publish::candidates::CandidateRun> = Vec::new();
    // The shipped `_process_video` asks `state.is_video_posted` per destination
    // BEFORE it builds an uploader (`engine.py:726`), so a destination that
    // already carries the post is an `already_posted` no-op and never reaches
    // `upload_to_platform` — and therefore never reaches the anti-bot gate. The
    // gate is asked per candidate with the destinations that are STILL missing,
    // which is the shipped order; asking it once with the whole requested set
    // stamped a gate failure onto a destination that was already live.
    let state_for_gate = xpst_state::status::effective_state(&config_dir);
    for video in &new_videos {
        // The download is the source's own step: a yt-dlp listing carries no
        // media path, so publishing the item URL would fail every destination
        // with `REMOTE_MEDIA_UNSUPPORTED`. A download that fails is a
        // per-candidate failure, reported and counted — never a silent skip.
        let missing =
            xpst_publish::candidates::still_missing(&state_for_gate, &video.video_id, &targets);
        // The destinations the shipped `_process_video` settles BEFORE the gate
        // (`state.is_video_posted`, `engine.py:726`): an already-live destination
        // is an `already_posted` no-op and never reaches `upload_to_platform`.
        let already_posted: Vec<String> = targets
            .iter()
            .filter(|platform| !missing.contains(platform))
            .cloned()
            .collect();
        // **`run` has no content refusal.** The shipped `check_and_post` →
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
        let run = match &window_refusal {
            Some(refusal) => xpst_publish::candidates::CandidateRun {
                video_id: video.video_id.clone(),
                caption: video.caption.clone(),
                media_path: None,
                download_error: None,
                outcome: Some(xpst_publish::candidates::with_candidate_identity(
                    refusal,
                    &video.video_id,
                    &video.caption,
                )),
            },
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
        };
        if let Some(failure) = xpst_publish::candidates::download_failure(&run) {
            failures.push(failure);
        }
        if let Some(outcome) = &run.outcome {
            let code = xpst_publish::report::live_exit_code(outcome);
            results.push(xpst_publish::report::batch_cli(outcome, code));
        }
        batch_runs.push(run);
    }

    // The batch verdict: nothing to do is a success, a source failure is not.
    //
    // The rows are keyed on the SOURCE's `video_id`, as the shipped
    // `_aggregate_post_exit_code` sees `CrossPostResult.video_id` — a
    // `failed_destinations` entry that named `result-0` was a different
    // document for the same fact.
    let batch_rows: Vec<xpst_publish::batch::BatchResult> = batch_runs
        .iter()
        .map(xpst_publish::candidates::batch_result)
        .collect();
    let batch = xpst_publish::batch::batch_outcome(&batch_rows);
    let mut exit_code = batch["exit_code"].as_i64().unwrap_or(0) as i32;
    if !failures.is_empty() && results.is_empty() {
        // Nothing was even attempted because the source never answered (or the
        // download never produced a file): the shipped engine would have
        // printed "No new videos to post" and exited 0, which is the false
        // success this card exists to remove.
        exit_code = exit::GENERAL;
    }

    // The cycle stamp: the shipped `check_and_post` stamps `last_check` only on
    // the branch that got as far as processing a candidate — it returns early
    // (`engine.py:590` `if not videos`, `:596` `if not new_videos`) BEFORE
    // `update_last_check_time()` at `:635`. So a cycle with nothing to do leaves
    // `last_check` untouched, and a cycle that fetched and failed every upload
    // records that it ran. `xpst status` renders it as `last_check`.
    //
    // (`watch` is the exception and it is the shipped one: `Scheduler._run_check`
    // stamps unconditionally after `check_and_post` returns, so an empty watch
    // tick DOES stamp. Measured against the shipped engine, not assumed.)
    if !new_videos.is_empty() {
        if let Ok(mut manager) = xpst_state::StateManager::open(&config_dir) {
            let _ = manager.update_last_check_time();
        }
    }

    // The shipped status vocabulary: `no_new_videos` (nothing was attempted
    // because there was nothing to do), `offline_no_network` (the same, with the
    // probe's own reason), `ok` (the batch ran) and `source_failed` (a source
    // that could not be asked — the one shape the shipped engine reported as a
    // false `no_new_videos`).
    let status = if results.is_empty() {
        if !failures.is_empty() {
            "source_failed"
        } else if network.online {
            "no_new_videos"
        } else {
            "offline_no_network"
        }
    } else {
        "ok"
    };

    if json_mode {
        let mut payload = json!({
            "status": status,
            "network": network.to_value(),
            "results": results,
        });
        if !failures.is_empty() {
            payload["source_failures"] = Value::Array(failures.clone());
        }
        if exit_code != exit::SUCCESS {
            payload["exit_code"] = json!(exit_code);
        }
        let _ = write_python_json_value(out, &payload);
    } else if !quiet {
        if results.is_empty() {
            if failures.is_empty() {
                let _ = write_text(out, "No new videos to post\n");
            } else {
                for failure in &failures {
                    let _ = write_text(
                        out,
                        &format!(
                            "Error: {} source failed: {}\n",
                            failure["source"].as_str().unwrap_or(""),
                            failure["error"].as_str().unwrap_or("")
                        ),
                    );
                }
            }
        } else {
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
    }
    exit_code
}

/// The bidirectional cycle (`check_and_post_bidirectional`).
///
/// Four rules, each the shipped engine's own (see
/// `xpst_publish::bidirectional`):
///
/// 1. **Outside the posting window nothing happens at all.** The shipped
///    `check_and_post_bidirectional` returns an empty list before it fetches, so
///    the CLI reports `no_new_videos` with exit 0 — not a deferral, not a
///    failure, and nothing downloaded.
/// 2. **The record key is the composite `source:video_id`.**
/// 3. **A post goes to the OTHER platforms only.**
/// 4. **Dedupe by caption hash, and a 24-hour age window.**
#[allow(clippy::too_many_arguments)]
fn run_bidirectional(
    _global: &GlobalOptions,
    _leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    view: &ConfigView,
    config_dir: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
    host: &Host<'_>,
    service: &SourceService,
    network: &xpst_surface::net::NetworkStatus,
    dry_run: bool,
    json_mode: bool,
    quiet: bool,
) -> i32 {
    let now = xpst_publish::now(env);
    let window = xpst_publish::window::PostingWindow::local(now);

    // 1. The window is a precondition of the whole cycle.
    if !window.is_open() {
        if dry_run {
            // The shipped dry run asks the monitor directly and never consults
            // the window; it is a plan, not a cycle.
        } else {
            if json_mode {
                let _ = write_python_json_value(
                    out,
                    &json!({
                        "status": if network.online { "no_new_videos" } else { "offline_no_network" },
                        "network": network.to_value(),
                        "results": [],
                    }),
                );
            } else if !quiet {
                let _ = write_text(out, "No new videos to post\n");
            }
            return exit::SUCCESS;
        }
    }

    let targets = match resolve_run_targets(view, config_dir, env) {
        Ok((targets, _connected)) => targets,
        Err((code, reason)) => {
            return refuse_no_destinations(out, err, json_mode, quiet, &code, &reason)
        }
    };
    let state = xpst_state::status::effective_state(config_dir);
    let posts = xpst_publish::bidirectional::check_all_sources(service, &state, &targets, 5, now);

    if dry_run {
        if json_mode {
            let _ = write_python_json_value(
                out,
                &json!({
                    "dry_run": true,
                    "network": network.to_value(),
                    "posts": xpst_publish::bidirectional::dry_run_posts(&posts),
                }),
            );
        } else if !quiet {
            if posts.is_empty() {
                let _ = write_text(out, "No new videos to post\n");
            } else {
                let _ = write_text(out, "Dry run — would cross-post:\n");
                for post in &posts {
                    let _ = write_text(
                        out,
                        &format!(
                            "  {}:{} → {}\n",
                            post.source_platform,
                            post.video_id,
                            post.target_platforms.join(", ")
                        ),
                    );
                }
            }
        }
        return exit::SUCCESS;
    }

    if !json_mode && !quiet {
        let _ = write_text(out, "xPST - Bidirectional cross-posting check...\n");
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = write_text(err, &format!("xpst run: cannot start the runtime: {error}"));
            return exit::GENERAL;
        }
    };
    let downloads = download_dir(view, env);
    let owner = format!("xpst-cli:{}", std::process::id());
    let batch = xpst_publish::candidates::BatchContext {
        runtime: Some(&runtime),
        view,
        config_dir,
        env,
        host,
        owner: &owner,
        shape: xpst_publish::compose::PlanShape::CLI,
    };

    let mut results: Vec<Value> = Vec::new();
    let mut batch_runs: Vec<xpst_publish::candidates::CandidateRun> = Vec::new();
    let mut failures: Vec<Value> = Vec::new();
    for post in &posts {
        let run = xpst_publish::bidirectional::publish_post(&batch, service, post, &downloads);
        if let Some(failure) = xpst_publish::candidates::download_failure(&run) {
            failures.push(failure);
        }
        if let Some(outcome) = &run.outcome {
            let code = xpst_publish::report::live_exit_code(outcome);
            results.push(xpst_publish::report::batch_cli(outcome, code));
        }
        batch_runs.push(run);
    }

    let batch_rows: Vec<xpst_publish::batch::BatchResult> = batch_runs
        .iter()
        .map(xpst_publish::candidates::batch_result)
        .collect();
    let batch = xpst_publish::batch::batch_outcome(&batch_rows);
    let mut exit_code = batch["exit_code"].as_i64().unwrap_or(0) as i32;
    if !failures.is_empty() && results.is_empty() {
        exit_code = exit::GENERAL;
    }

    // The shipped cycle stamps `last_check` only when it processed something
    // (`if not new_posts: return results` precedes `update_last_check_time`).
    if !posts.is_empty() {
        if let Ok(mut manager) = xpst_state::StateManager::open(config_dir) {
            let _ = manager.update_last_check_time();
        }
    }

    let status = if results.is_empty() {
        if !failures.is_empty() {
            "source_failed"
        } else if network.online {
            "no_new_videos"
        } else {
            "offline_no_network"
        }
    } else {
        "ok"
    };

    if json_mode {
        let mut payload = json!({
            "status": status,
            "network": network.to_value(),
            "results": results,
        });
        if !failures.is_empty() {
            payload["source_failures"] = Value::Array(failures.clone());
        }
        if exit_code != exit::SUCCESS {
            payload["exit_code"] = json!(exit_code);
        }
        let _ = write_python_json_value(out, &payload);
    } else if !quiet {
        if results.is_empty() {
            if failures.is_empty() {
                let _ = write_text(out, "No new videos to post\n");
            } else {
                for failure in &failures {
                    let _ = write_text(
                        out,
                        &format!(
                            "Error: {} source failed: {}\n",
                            failure["source"].as_str().unwrap_or(""),
                            failure["error"].as_str().unwrap_or("")
                        ),
                    );
                }
            }
        } else {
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
    }
    exit_code
}

/// `_refuse_unless_routed`: the format route ∩ connected accounts, plus the
/// connected set itself.
///
/// The shipped `run`/`watch` refuse on the ROUTE (a run whose connected accounts
/// accept no video is `NO_ROUTE_FOR_FORMAT`, exit 2) but then publish to
/// `engine._platforms` — every initialised uploader, which is the CONNECTED set.
/// Returning both keeps the refusal the shipped one and the destination set the
/// shipped one.
pub fn resolve_run_targets(
    view: &ConfigView,
    config_dir: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(Vec<String>, Vec<String>), (String, String)> {
    let host = Host::new(view, config_dir, env);
    let connected = xpst_core::preflight::connected_destinations(&host);
    let resolution = xpst_core::preflight::resolve_targets(&connected, None, false, Some("video"));
    if resolution.targets.is_empty() {
        return Err(resolution
            .errors
            .first()
            .map(|reason| (reason.code.clone(), reason.message.clone()))
            .unwrap_or_else(|| {
                (
                    "NO_CONNECTED_ACCOUNTS".to_string(),
                    "No destination was resolved for this run.".to_string(),
                )
            }));
    }
    Ok((connected.clone(), connected))
}

/// The batch rule's view of the outcomes.
#[allow(dead_code)]
fn batch_results(outcomes: &[LiveOutcome]) -> Vec<xpst_publish::batch::BatchResult> {
    outcomes
        .iter()
        .enumerate()
        .map(|(index, outcome)| {
            xpst_publish::batch::result_from_live(&format!("result-{index}"), outcome)
        })
        .collect()
}

/// `_refuse_no_destinations`: the canonical zero-destination refusal.
fn refuse_no_destinations(
    out: &mut dyn Write,
    _err: &mut dyn Write,
    json_mode: bool,
    quiet: bool,
    code: &str,
    message: &str,
) -> i32 {
    if json_mode {
        let payload = json!({
            "ok": false,
            "error": {
                "code": code,
                "message": message,
                "hint": message,
            },
            "status": "refused",
            "blockers": [message],
            "exit_code": exit::CONFIG_ERROR,
        });
        let _ = write_python_json_value(out, &payload);
    } else if !quiet {
        // The shipped `_refuse_no_destinations` prints all three lines with
        // `console.print`, which is STDOUT, and passes the resolver's own
        // message as the hint (`_refuse_unless_routed` sets `hint=message`), so
        // the third line repeats the first rather than naming `--platforms`.
        // Rich wraps each line at the console width, so this goes through the
        // ported renderer rather than a plain write.
        let _ = xpst_surface::wrap::print_error(out, "Error: ", message);
        let _ = write_text(
            out,
            "  Nothing would be published, so xPST did not start a run.\n",
        );
        for line in xpst_surface::wrap::wrap(&format!("  {message}"), 80) {
            let _ = write_text(out, &format!("{line}\n"));
        }
    }
    exit::CONFIG_ERROR
}

/// `onboarding_required(config)`: `not config.first_run_complete`.
///
/// The single source of truth is the persisted flag — never the presence of a
/// `wizard_state.json`, which a stale or missing progress file would re-trigger
/// onboarding for an install that has genuinely completed.
fn first_run_complete(view: &ConfigView) -> bool {
    view.document()
        .get("first_run_complete")
        .map(|value| match value {
            xpst_config::Value::Bool(flag) => *flag,
            xpst_config::Value::String(text) => !text.trim().is_empty() && text.trim() != "false",
            xpst_config::Value::Null => false,
            _ => true,
        })
        .unwrap_or(false)
}

/// `caption[:limit]` on a character boundary.
fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// The plain-text dry run (the unidirectional shape; the bidirectional one is
/// rendered by `run_bidirectional` from its own `NewPost` list).
fn render_dry_run(videos: &[xpst_source::service::VideoMetadata], targets: &[String]) -> String {
    if videos.is_empty() {
        return "No new videos to post\n".to_string();
    }
    let mut text = "Dry run — would post:\n".to_string();
    for video in videos {
        text.push_str(&format!(
            "  {}: {} → {}\n",
            video.video_id,
            truncate(&video.caption, 50),
            targets.join(", ")
        ));
    }
    text
}

/// The plain-text result of one publish.
fn render_result(document: &Value) -> String {
    let mut text = String::new();
    if let Some(platforms) = document.get("platforms").and_then(Value::as_object) {
        for (platform, entry) in platforms {
            let state = entry
                .get("outcome")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            text.push_str(&format!("  - {platform}: {state}\n"));
            if let Some(error) = entry.get("error").and_then(Value::as_str) {
                text.push_str(&format!("    {error}\n"));
            }
        }
    }
    text
}

/// The download directory a source writes into (`video.download_dir`).
#[must_use]
pub fn download_dir(view: &ConfigView, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    let raw = view
        .document()
        .get("video")
        .and_then(|section| section.get("download_dir"))
        .and_then(xpst_config::Value::as_str)
        .unwrap_or("~/.xpst/downloads");
    let fixed = raw
        .replace(".crosspstr", ".xpst")
        .replace("crosspstr", "xpst");
    PathBuf::from(config_view::expand_path(&fixed, env))
}
