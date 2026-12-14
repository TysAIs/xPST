//! `xpst post` — the manual publish command.
//!
//! Parity target: `src/xpst/cli.py::post`. This module is the clap surface, the
//! usage-error rendering and the plain-text renderer; the documents themselves
//! are built by [`xpst_publish::dry_run_cli`] and [`xpst_publish::live_cli`],
//! which the `xpst_post` MCP tool calls too.
//!
//! **The dry run publishes nothing; the live run publishes.** `--dry-run` runs
//! plan → confirm → report and stops before any adapter. Without it the command
//! builds the Bluesky adapter, runs the posting window (defer or refuse), and
//! drives the pipeline's plan → confirm → publish with the claiming gate and the
//! real `state.json` sink.
//!
//! **Exit codes.** A dry run exits 0 whenever it produced its document, and 1
//! when the request is refused before any uploader would run (a content blocker,
//! or a destination whose route cannot honour the requested visibility) — the
//! shipped `sys.exit(EXIT_GENERAL)`. A live run exits with `post_exit_code`'s
//! verdict: 0 when something published or the post was queued, 4 for a rate
//! limit, 3 for auth, 10 when nothing was attemptable, 1 otherwise. A request
//! that resolves to no destination at all exits 2 with the canonical
//! `NO_CONNECTED_ACCOUNTS` refusal, and a malformed invocation exits 2 with
//! Click's usage error.
//!
//! **Divergences, recorded in the parity ledger, removed in M0.2:** text mode renders plain lines
//! instead of Rich's coloured output (`--json` is the parity surface), the
//! usage-error program name is `xpst` where Click prints `python -m xpst`, and a
//! published Bluesky post reports its AT-URI as `post_id` where Python reports
//! `null` (the normalizer drops it and keeps only the permalink).

use std::io::Write;
use std::path::PathBuf;

use clap::ArgMatches;
use xpst_config::output::{object, string, write_python_json, write_text};
use xpst_publish::dry_run::{dry_run_cli, DryRunContext};
use xpst_publish::live::{LiveContext, LiveOutcome};
use xpst_publish::report::{live_cli, live_exit_code};
use xpst_publish::request::PostRequest;
use xpst_publish::window::PostingWindow;
use xpst_surface::preflight::Host;

use crate::commands::config_view::{self, ConfigView};
use crate::output::write_python_json_value;
use crate::{exit, flag, leaf_string, GlobalOptions};

/// `NO_DESTINATIONS_HINT` — the sentence the shipped refusal prints.
const NO_DESTINATIONS_HINT: &str =
    "Enable a destination (xpst connect) or pass --platforms youtube,x,instagram.";

/// Run `post`.
pub fn run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json_mode = global.json || leaf.is_some_and(|m| flag(m, "opt:json"));
    let quiet = global.quiet;
    let dry_run = leaf.is_some_and(|m| flag(m, "opt:dry-run"));

    let video: Vec<String> = leaf
        .and_then(|matches| matches.get_many::<String>("opt:video"))
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
    let caption_for: Vec<String> = leaf
        .and_then(|matches| matches.get_many::<String>("opt:caption-for"))
        .map(|values| values.cloned().collect())
        .unwrap_or_default();

    let request = match PostRequest::from_cli(xpst_publish::CliArguments {
        video,
        caption: leaf_string(leaf, "opt:caption"),
        caption_for,
        text: leaf_string(leaf, "opt:text"),
        content_type: leaf_string(leaf, "opt:content-type"),
        platforms: leaf_string(leaf, "opt:platforms"),
        all_connected: leaf.is_some_and(|m| flag(m, "opt:all")),
        visibility: leaf_string(leaf, "opt:visibility"),
        shorts: leaf.is_some_and(|m| flag(m, "opt:shorts")),
        long_form: leaf.is_some_and(|m| flag(m, "opt:long")),
        now: leaf.is_some_and(|m| flag(m, "opt:now")),
    }) {
        Ok(request) => request,
        Err(error) => {
            let _ = write_text(err, &usage_error(&error.message));
            return exit::CONFIG_ERROR;
        }
    };

    let view = match config_view::resolve(global) {
        Ok(view) => view,
        Err(error) => return crate::commands::bootstrap::report(out, err, &error),
    };
    let config_dir = view.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();
    let host = Host::new(&view, &config_dir, &env);

    if !dry_run {
        return run_live(
            &view,
            &config_dir,
            &env,
            &host,
            &request,
            json_mode,
            quiet,
            out,
            err,
        );
    }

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
        now: now.to_zoned_datetime(xpst_publish::window::local_zone()),
        // The CLI's dry run skips the transform plans and keeps the loudness
        // pass, exactly as `PostPlanRequest(include_transform=False)` does.
        shape: xpst_publish::compose::PlanShape::CLI,
    };

    // The destination set is resolved before anything else, and a request that
    // resolves to nothing is refused with the canonical error — the live run and
    // the dry run must never disagree about the destination set.
    let composition = context.compose(&request);
    if composition.resolution.targets.is_empty() {
        return refuse_no_destinations(
            out,
            err,
            json_mode,
            quiet,
            composition.resolution.errors.first(),
        );
    }

    let payload = dry_run_cli(&context, &request);
    let document = xpst_config::output::to_json(&payload);
    if json_mode {
        let _ = write_python_json_value(out, &document);
    } else if !quiet {
        let _ = write_text(out, &render_text(&document, &request, &composition));
    }

    // A refusal of the request as written (a content blocker, or a destination
    // whose route cannot honour the requested visibility) exits 1, exactly as
    // the shipped dry run does.
    if !composition.refusal_blockers.is_empty() || !composition.visibility_refusals().is_empty() {
        return exit::GENERAL;
    }
    exit::SUCCESS
}

/// The live half: run the guard, the window, publish through the pipeline,
/// render the report.
///
/// The order is the safety order, and it is the shipped engine's — with the
/// pause and the live switch in front of it:
///
/// 0. **the live guard** ([`xpst_publish::guard::live_guard_for`]): a paused
///    deployment refuses here, whatever the hour, and so does a deployment with
///    no `XPST_ALLOW_LIVE_PUBLISH=1`. `post` used to exempt itself from the
///    guard entirely, so a paused deployment published through it all day;
/// 1. the destination set, the content verdict and the pre-upload refusals
///    (inside `publish_live`);
/// 2. the plan — *would anything publish?* — so a post nothing could publish is
///    never queued;
/// 3. the posting window — a deferral queues and returns before any adapter is
///    built, so a deferred post never touches a provider;
/// 4. the adapter, built **lazily**: a missing credential is not a preflight
///    refusal, it is the uploader's own `BLUESKY_NOT_CONFIGURED` failure, which
///    the shipped engine reports as one failed destination row and exits 3. A
///    preflight refusal here would change both the document and the exit code;
/// 5. the pipeline's plan → confirm → publish.
#[allow(clippy::too_many_arguments)]
fn run_live(
    view: &ConfigView,
    config_dir: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
    host: &Host<'_>,
    request: &PostRequest,
    json_mode: bool,
    quiet: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    // ── 0. The live guard: the pause first, then the switch ────────────────
    //
    // `post` is a manual surface, but "manual" is not "exempt": a paused
    // deployment publishes nothing, and a live publish still needs
    // `XPST_ALLOW_LIVE_PUBLISH=1` (Gate L). The refusal comes before the clock,
    // before the destination set and before any credential is read, so a refused
    // post writes nothing at all.
    let guard = xpst_publish::guard::live_guard_for(env, false, host);
    if let Some(message) = guard.refusal() {
        if json_mode {
            let payload = guard
                .refusal_payload()
                .unwrap_or_else(|| serde_json::json!({}));
            let _ = write_python_json_value(out, &payload);
        } else if !quiet {
            let _ = xpst_surface::wrap::print_error(out, "Error: ", message);
        }
        return exit::GENERAL;
    }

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
    // The adapters are built on first use, so the window and the plan run before
    // any credential is read — exactly as the shipped engine builds its uploader
    // only after the deferral and the plan. A destination whose credential is
    // missing answers `None`, which the composition root reports as the
    // uploader's own failure (one failed row, exit 3).
    let adapters =
        |platform: &str| -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
            build_adapter(view, config_dir, platform)
        };
    let context = LiveContext {
        host,
        config_dir,
        env,
        now_ms: now.as_millisecond(),
        now: now.to_zoned_datetime(xpst_publish::window::local_zone()),
        account: &account,
        owner: &owner,
        shape: xpst_publish::compose::PlanShape::CLI,
        adapters: &adapters,
        // `post` is a MANUAL surface: outside 08:00–23:00 it queues the post.
        defer_outside_window: true,
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = write_text(
                err,
                &format!("xpst post: cannot start the runtime: {error}"),
            );
            return exit::GENERAL;
        }
    };
    let outcome = runtime.block_on(xpst_publish::live::publish_live_with(&context, request));
    let code = live_exit_code(&outcome);

    if json_mode {
        let payload = live_cli(&outcome, code);
        let _ = write_python_json_value(out, &payload);
    } else if !quiet {
        let _ = write_text(out, &render_live(&outcome));
    }
    code
}

/// Build the adapter for one destination, or `None` when its credential is
/// missing.
///
/// The factory is [`xpst_publish::live::build_live_adapter`] — the ONE place both
/// live surfaces read a credential, so the CLI and the MCP tool cannot drift
/// apart about which credential a destination needs (or about refreshing
/// YouTube's token). A missing credential is `None`, not an error: the
/// composition root turns it into the uploader's own sentence
/// (`BLUESKY_NOT_CONFIGURED`, `YOUTUBE_UPLOAD_ERROR: …`,
/// `X_API_V2_NOT_CONFIGURED`) for that destination, so the document and the exit
/// code match the shipped engine.
pub fn build_adapter(
    view: &ConfigView,
    config_dir: &std::path::Path,
    platform: &str,
) -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
    xpst_publish::live::build_live_adapter(view, config_dir, platform)
}

/// The plain-text rendering of a live outcome.
fn render_live(outcome: &LiveOutcome) -> String {
    match outcome {
        LiveOutcome::Paused { message, .. } => format!("Refused: {message}\n"),
        LiveOutcome::Window(verdict) => {
            let payload = verdict.to_payload();
            let message = payload
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if verdict.is_refusal() {
                format!("Refused: {message}\n")
            } else {
                format!("Deferred: {message}\n")
            }
        }
        LiveOutcome::Refused { blockers, .. } => {
            let mut text = String::new();
            for blocker in blockers {
                text.push_str(&format!("Refused: {blocker}\n"));
            }
            text
        }
        LiveOutcome::NoDestinations { message, .. } => format!(
            "Error: {message}\n  Nothing would be published, so xPST did not start a run.\n  \
             {NO_DESTINATIONS_HINT}\n"
        ),
        LiveOutcome::NothingToPublish { states, .. } => {
            let mut text = String::from("Nothing was published — no destination was ready.\n");
            for state in states {
                text.push_str(&format!(
                    "  - {}: {}\n",
                    state
                        .get("platform")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(""),
                    state
                        .get("state")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                ));
            }
            text
        }
        LiveOutcome::Published {
            report,
            states,
            status,
            ..
        } => {
            let mut text = format!("Posting to: bluesky (status: {status})\n");
            for entry in report.entries() {
                text.push_str(&format!(
                    "  - {}: {}\n",
                    entry.platform,
                    entry.outcome_word()
                ));
            }
            for state in states {
                if let Some(reason) = state.get("reason").and_then(serde_json::Value::as_str) {
                    text.push_str(&format!(
                        "    {}: {reason}\n",
                        state
                            .get("platform")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                    ));
                }
            }
            text
        }
        LiveOutcome::Failed { message, .. } => format!("Error: {message}\n"),
    }
}

/// `_refuse_no_destinations`: the canonical zero-destination refusal.
///
/// The code and message come from the resolver, so the CLI, the MCP server and
/// the HTTP API refuse with the same error object. Exit 2 is the documented
/// "bad configuration" slot.
fn refuse_no_destinations(
    out: &mut dyn Write,
    err: &mut dyn Write,
    json_mode: bool,
    quiet: bool,
    reason: Option<&xpst_core::preflight::Reason>,
) -> i32 {
    let code = reason
        .map(|reason| reason.code.clone())
        .unwrap_or_else(|| "NO_DESTINATIONS".to_owned());
    let message = reason
        .map(|reason| reason.message.clone())
        .unwrap_or_else(|| "No destination was resolved for this post.".to_owned());
    if json_mode {
        let payload = object(vec![
            ("ok", xpst_config::output::boolean(false)),
            (
                "error",
                object(vec![
                    ("code", string(code)),
                    ("message", string(message.clone())),
                    ("hint", string(message.clone())),
                ]),
            ),
            ("status", string("refused")),
            (
                "blockers",
                xpst_config::output::array(vec![string(message.clone())]),
            ),
            (
                "exit_code",
                xpst_config::output::integer(exit::CONFIG_ERROR as i64),
            ),
        ]);
        let _ = write_python_json(out, &payload);
    } else if !quiet {
        let _ = write_text(
            err,
            &format!(
                "Error: {message}\n  Nothing would be published, so xPST did not start a run.\n  \
                 {NO_DESTINATIONS_HINT}"
            ),
        );
    }
    exit::CONFIG_ERROR
}

/// Click's usage error: `Usage: … / Try '… --help' for help. / Error: …`.
fn usage_error(message: &str) -> String {
    format!("Usage: xpst post [OPTIONS]\nTry 'xpst post --help' for help.\n\nError: {message}")
}

/// Plain-text rendering of the same document.
///
/// The `--json` document is the contract; this is the human view, and it says
/// the same facts in the same order the shipped command does.
fn render_text(
    payload: &serde_json::Value,
    request: &PostRequest,
    composition: &xpst_publish::Composition,
) -> String {
    let mut text = String::from("Dry run — would post:\n");
    if let Some(path) = request.media_paths.first() {
        text.push_str(&format!("  File: {path}\n"));
        if request.media_paths.len() > 1 {
            text.push_str(&format!(
                "  Carousel: {} items\n",
                request.media_paths.len()
            ));
        }
    }
    text.push_str(&format!(
        "  Content type: {}\n",
        payload
            .get("effective_content_type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
    ));
    text.push_str(&format!("  Caption: {}\n", request.caption_preview()));
    for (target, override_text) in &request.caption_for {
        if let Some(override_text) = &override_text.text {
            text.push_str(&format!(
                "  Caption for {target}: {}\n",
                override_text.chars().take(80).collect::<String>()
            ));
        }
    }
    text.push_str(&format!(
        "  Targets ({}): {}\n",
        composition.resolution.source,
        composition.resolution.targets.join(", ")
    ));
    if !composition.route_plan.destinations.is_empty() {
        text.push_str("  Resolved plan:\n");
        for item in &composition.route_plan.destinations {
            text.push_str(&format!(
                "    - {}: {} — {}\n",
                item.platform, item.state, item.reason
            ));
        }
    }
    text.push_str(&format!(
        "  Visibility: {}\n",
        request
            .visibility
            .clone()
            .unwrap_or_else(|| "public (destination default)".to_owned())
    ));
    for note in &composition.visibility_advisories {
        text.push_str(&format!("  advisory: {note}\n"));
    }
    if let Some(note) = payload.get("deferral") {
        if let Some(message) = note.get("message").and_then(serde_json::Value::as_str) {
            text.push_str(&format!("  Deferral: {message}\n"));
        }
    }
    for blocker in composition.merged_blockers() {
        text.push_str(&format!("  Blocked: {blocker}\n"));
    }
    // A block the shipped engine can produce that this engine cannot is named
    // with its reason instead of being invented or dropped.
    for missing in &composition.unavailable {
        text.push_str(&format!("  {}\n", missing.message()));
    }
    let (would, total) = composition.would_publish();
    text.push_str(&format!("  would publish: {would} of {total}\n"));
    text
}

/// The posting window at `now`, for a caller that wants to render it.
#[must_use]
pub fn window_at(now: jiff::Timestamp) -> PostingWindow {
    PostingWindow::local(now)
}

/// The config directory a dry run reads, for the MCP tool's own context.
#[must_use]
pub fn profile_dir(view: &ConfigView) -> PathBuf {
    view.config_dir().to_path_buf()
}

#[cfg(test)]
mod tests {
    //! The text report's `unavailable` line, pinned where it is observable.
    //!
    //! The byte comparison cannot see this line: `unavailable` is empty on every
    //! reachable path today (the loudness check is ported), so no fixture row
    //! carries it. The contract still requires that a block this engine cannot
    //! produce is *named with its reason* rather than invented or dropped, so the
    //! renderer is pinned here — the one place a future gap would show up.

    use super::render_text;
    use xpst_publish::compose::{Composition, Unavailable};
    use xpst_publish::request::PostRequest;

    /// A composition with nothing in it but the field under test.
    fn empty_composition() -> Composition {
        Composition {
            detected_content_type: "text".to_owned(),
            resolution: xpst_core::preflight::TargetResolution {
                targets: vec!["x".to_owned()],
                source: "format_route".to_owned(),
                content_type: Some("text".to_owned()),
                errors: Vec::new(),
            },
            content_request: xpst_surface::content_request::ContentRequest::default(),
            content_verdict: serde_json::json!({"blockers": []}),
            refusal_blockers: Vec::new(),
            route_plan: xpst_core::preflight::RoutePlan {
                content_type: Some("text".to_owned()),
                source: "format_route".to_owned(),
                destinations: Vec::new(),
                errors: Vec::new(),
                request_blockers: Vec::new(),
            },
            plan: Err("no plan".to_owned()),
            visibility_advisories: Vec::new(),
            pipeline_plan: xpst_core::plan::RoutePlan {
                content_type: None,
                accepted: Vec::new(),
                destinations: Vec::new(),
                request_blockers: Vec::new(),
            },
            confirmed: Ok(xpst_publish::compose::ConfirmedSummary {
                plan_id: "plan".to_owned(),
                intents: Vec::new(),
                refused: Vec::new(),
            }),
            gate: Vec::new(),
            unavailable: Vec::new(),
        }
    }

    #[test]
    fn an_unavailable_block_is_named_in_the_text_report() {
        let mut composition = empty_composition();
        composition.unavailable.push(Unavailable {
            code: "MEDIA_SPEC_LOUDNESS".to_owned(),
            platform: "x".to_owned(),
            reason: "no ffmpeg on this host".to_owned(),
        });
        let text = render_text(
            &serde_json::json!({"effective_content_type": "text"}),
            &PostRequest::default(),
            &composition,
        );
        assert!(
            text.contains("unavailable: MEDIA_SPEC_LOUDNESS on x — no ffmpeg on this host"),
            "the report dropped the unavailable block:\n{text}"
        );
    }

    #[test]
    fn a_clean_composition_prints_no_unavailable_line() {
        let text = render_text(
            &serde_json::json!({"effective_content_type": "text"}),
            &PostRequest::default(),
            &empty_composition(),
        );
        assert!(
            !text.contains("unavailable:"),
            "a clean composition invented an unavailable line:\n{text}"
        );
    }
}
