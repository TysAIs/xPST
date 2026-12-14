//! `xpst watch` — the loop, and the interval policy.
//!
//! Parity target: `src/xpst/cli.py::watch` → `Scheduler` (`src/xpst/scheduler.py`)
//! and `AntiBot.get_jittered_interval` (`src/xpst/anti_bot.py:148`).
//!
//! The command is `run` in a loop, and the loop's two policies are the shipped
//! ones:
//!
//! * **The interval.** `--interval` wins; otherwise `schedule.check_interval`
//!   (900 s by default). In bidirectional mode the sleep is *jittered*:
//!   `base + base * uniform(-0.3, 0.3)`, floored at 60 s — the anti-bot
//!   behaviour that stops the loop posting at exact intervals. A unidirectional
//!   watch sleeps the plain interval.
//! * **The catch-up.** `Scheduler._needs_catch_up` compares `last_wake_check`
//!   with **`check_interval * 2`** (not `schedule.catchup_window`, which the
//!   shipped scheduler never reads): a tick that finds the machine has been
//!   asleep for more than two intervals prints `Mac was asleep. Running
//!   catch-up...` and fetches 20 videos instead of 5, so a laptop that slept
//!   through several cycles does not silently drop them.
//!
//! **The guard is the same pidfile `run` takes**, held for the whole loop: a
//! watch that overlapped a cron `run` would double-post.
//!
//! **The failure policy.** The shipped loop's `try:` wraps the whole cycle and
//! its `except Exception` logs, prints `Error: <e>` and sleeps a flat **60 s**
//! — the loop continues, and the retry does not wait the interval. A cycle that
//! raises therefore costs a minute, not fifteen. `run_cycle` is that block and
//! `FAILED_CYCLE_RETRY_S` is the delay.
//!
//! **Ctrl+C.** The shipped `time.sleep` is interrupted by the signal and the
//! loop's `except KeyboardInterrupt` prints `Stopped by user` and breaks. A
//! Rust `thread::sleep` is not interrupted, so the sleep waits on a SIGINT
//! channel instead — otherwise Ctrl+C would sit out the whole interval.
//!
//! **Divergence, recorded in the parity ledger, removed in M0.2:** the shipped loop prints Rich
//! progress and sleeps in-process; this one prints plain lines and sleeps the
//! same computed interval. `--json` is not a watch surface in either engine (the
//! shipped `watch` has no `--json`), so the parity surface is the interval
//! policy, which is pinned by a unit test against the shipped formula.

use std::io::Write;

use clap::ArgMatches;
use serde_json::Value;
use xpst_config::output::write_text;
use xpst_source::service::{FetchOutcome, SourceService};
use xpst_surface::preflight::Host;

use crate::commands::config_view;
use crate::commands::pidfile::Pidfile;
use crate::commands::run::{download_dir, resolve_run_targets};
use crate::{exit, flag, leaf_string, GlobalOptions};

/// The floor `get_jittered_interval` applies, in seconds.
pub const MIN_JITTERED_INTERVAL_S: f64 = 60.0;

/// How long a finished plan record is kept, in milliseconds (one day).
///
/// A `watch` loop journals one plan per cycle; a record whose every destination
/// settled is not resumable, so keeping it forever is a leak. A day is long
/// enough that a retry inside the window still finds its record.
pub const PLAN_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

/// `AntiBot.get_jittered_interval(base)`: `max(60, base + base * u(-0.3, 0.3))`.
///
/// `sample` is the uniform draw in `[-1, 1]` scaled by 0.3, injected so the
/// policy is testable without a random source.
#[must_use]
pub fn jittered_interval(base: f64, sample: f64) -> f64 {
    let jitter = base * sample;
    (base + jitter).max(MIN_JITTERED_INTERVAL_S)
}

/// Run `xpst watch`.
pub fn run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let quiet = global.quiet;
    let source = leaf_string(leaf, "opt:source").unwrap_or_else(|| "tiktok".to_string());
    let bidirectional = leaf.is_some_and(|m| flag(m, "opt:bidirectional")) || source == "all";
    // `check_interval = interval or config.schedule.check_interval`: Python's
    // `or` is TRUTHINESS, so `--interval 0` falls back to the configured 900
    // rather than sleeping zero seconds. `unwrap_or_else` would keep the 0.
    let interval = leaf
        .and_then(|matches| crate::clickargs::leaf_integer(Some(matches), "opt:interval"))
        .filter(|seconds| *seconds != 0);

    let view = match config_view::resolve(global) {
        Ok(view) => view,
        Err(error) => return crate::commands::bootstrap::report(out, err, &error),
    };
    let config_dir = view.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();
    let host = Host::new(&view, &config_dir, &env);

    // A watch loop with no destination can never publish anything: refuse at
    // startup instead of looping forever on an empty run. The refusal is the
    // shipped ROUTE refusal; the destination set is the CONNECTED set, because
    // the shipped `check_and_post` iterates `engine._platforms` (every
    // initialised uploader) and `_process_video` has no content refusal.
    let (targets, connected) = match resolve_run_targets(&view, &config_dir, &env) {
        Ok(resolved) => resolved,
        Err((_code, reason)) => {
            // The shipped `watch` calls `_refuse_unless_routed` with
            // `as_json=False`, so the refusal is the three plain lines on
            // STDOUT (not stderr) and the exit is `EXIT_CONFIG_ERROR`.
            if !quiet {
                let _ = xpst_surface::wrap::print_error(out, "Error: ", &reason);
                let _ = write_text(
                    out,
                    "  Nothing would be published, so xPST did not start a run.\n",
                );
                for line in xpst_surface::wrap::wrap(&format!("  {reason}"), 80) {
                    let _ = write_text(out, &format!("{line}\n"));
                }
            }
            return exit::CONFIG_ERROR;
        }
    };

    // The live-publish guard: a watch loop publishes on its own, so it is off
    // by default like `run`. `watch` has no `--dry-run` in either engine (a dry
    // watch would be a loop that does nothing), so the switch is the only way
    // in. The refusal sits after the destination refusal (a watch with nothing
    // connected is a diagnosis) and before the banner, the pidfile and the
    // loop, so a refused watch writes nothing.
    let guard = xpst_publish::guard::live_guard_for(&env, false, &host);
    if let Some(message) = guard.refusal() {
        if !quiet {
            let _ = xpst_surface::wrap::print_error(out, "Error: ", message);
        }
        return exit::GENERAL;
    }

    let service = SourceService::new(view.clone(), &config_dir);
    let check_interval = interval.unwrap_or_else(|| service.check_interval());

    // The banner comes BEFORE the guard, exactly as the shipped `watch` does
    // (`console.print` the mode line, then `engine.acquire_pidfile()`), so a
    // refused start still announces what it was about to watch.
    let mode_label = if bidirectional {
        "Bidirectional".to_string()
    } else {
        format!("Source: {source}")
    };
    if !quiet {
        let _ = write_text(
            out,
            &format!("xPST - {mode_label} watching every {check_interval}s (Ctrl+C to stop)\n"),
        );
    }

    // The interrupt channel: the shipped loop's `except KeyboardInterrupt`
    // prints `Stopped by user` and breaks, and its `time.sleep` is interrupted
    // by the signal rather than run to completion. A Rust `thread::sleep` is
    // NOT interrupted by a signal, so the handler is installed here and the
    // sleep waits on the channel instead — otherwise Ctrl+C would sit out the
    // whole interval (15 minutes by default) before the loop noticed.
    //
    // Installed BEFORE the pidfile is taken, because Python's SIGINT handling
    // exists from process start: a Ctrl+C that lands between `acquire_pidfile`
    // and the first `time.sleep` raises `KeyboardInterrupt` there too. With the
    // handler installed after the acquire, that window killed the process with
    // the default SIGINT action (exit by signal, no `Stopped by user`, pidfile
    // left behind) — `a_concurrent_invocation_is_refused_while_the_loop_holds_
    // the_lock` interrupts as soon as the pidfile appears and caught it.
    let interrupts = Interrupts::install();

    // The single-instance guard, held for the whole loop.
    let _guard = match Pidfile::acquire(&config_dir) {
        Ok(guard) => guard,
        Err(error) => {
            // The shipped `watch` prints this unconditionally (it does not
            // consult `quiet`) and on stdout, like `run`'s, wrapped by Rich.
            let _ = xpst_surface::wrap::print_error(
                out,
                "Error: ",
                &format!("Another xPST instance is already running. {error}"),
            );
            return exit::GENERAL;
        }
    };

    // A Ctrl+C that arrived while the guard was being taken is honoured before
    // the first cycle, so an immediate interrupt is a clean stop rather than a
    // full cycle followed by one.
    if interrupts.pending() {
        if !quiet {
            let _ = write_text(out, "\nStopped by user\n");
        }
        return exit::SUCCESS;
    }

    let downloads = download_dir(&view, &env);
    let host = Host::new(&view, &config_dir, &env);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = write_text(
                err,
                &format!("xpst watch: cannot start the runtime: {error}\n"),
            );
            return exit::GENERAL;
        }
    };
    // The interrupt channel was installed BEFORE the pidfile (see above), so a
    // Ctrl+C that lands while the guard is being taken is already queued.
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
    loop {
        // The shipped loop's `try:` block wraps the WHOLE cycle — the catch-up
        // question, the fetch, every publish, the two stamps and the sleep —
        // and its `except Exception` logs, prints `Error: <e>` and sleeps a
        // flat 60 s before the next iteration. So a cycle that raises does not
        // end the loop and does not sleep the interval: it retries a minute
        // later. `cycle` is that block; `None` means it raised.
        let cycle = run_cycle(
            &env,
            &config_dir,
            &service,
            &batch,
            &downloads,
            &targets,
            &connected,
            &source,
            bidirectional,
            check_interval,
            quiet,
            out,
        );
        let sleep_s = match cycle {
            Ok(sleep_s) => sleep_s,
            Err(error) => {
                // `except Exception as e: logger.error(f"Error in watch loop:
                // {e}"); console.print(f"[red]Error:[/red] {e}");
                // _time.sleep(60)` — the loop CONTINUES, a minute later, and
                // the interval is not used for the retry.
                if !quiet {
                    let _ = write_text(out, &format!("Error: {error}\n"));
                }
                FAILED_CYCLE_RETRY_S
            }
        };

        if !quiet {
            // The shipped `console.print(f"[dim]Next check in {jittered:.0f}s...[/dim]")`
            // follows the cycle's own output, which ends with a blank line
            // (`_display_result`'s table, or the empty-cycle's own line); the
            // Rust CLI prints the same blank line so the two streams agree.
            let _ = write_text(out, &format!("\nNext check in {sleep_s:.0}s...\n"));
        }
        // `time.sleep(jittered)`, interrupted by Ctrl+C: the shipped loop's
        // `except KeyboardInterrupt` prints `Stopped by user` and breaks.
        if interrupts.wait(sleep_s) {
            if !quiet {
                let _ = write_text(out, "\nStopped by user\n");
            }
            break;
        }
    }
    exit::SUCCESS
}

/// The flat retry delay after a failed cycle (`_time.sleep(60)`).
pub const FAILED_CYCLE_RETRY_S: f64 = 60.0;

/// One iteration of the shipped loop's `try:` block.
///
/// `Ok(interval)` is the interval to sleep before the next iteration;
/// `Err(sentence)` is the exception the shipped `except Exception` would have
/// caught, and the caller retries after [`FAILED_CYCLE_RETRY_S`]. Everything
/// the shipped `try:` covers lives here, so the failure boundary is the same
/// one Python has: a fetch that throws, a publish that throws, a state write
/// that throws — all of them end the iteration, not the loop.
#[allow(clippy::too_many_arguments)]
fn run_cycle(
    env: &dyn Fn(&str) -> Option<String>,
    config_dir: &std::path::Path,
    service: &SourceService,
    batch: &xpst_publish::candidates::BatchContext<'_>,
    downloads: &std::path::Path,
    targets: &[String],
    connected: &[String],
    source: &str,
    bidirectional: bool,
    check_interval: i64,
    quiet: bool,
    out: &mut dyn Write,
) -> Result<f64, String> {
    // The catch-up question is asked at the CYCLE's clock, not the wall
    // clock: `XPST_NOW_MS` pins it (the shipped `_needs_catch_up` reads
    // `datetime.now()`, which the harness pinned the same way), so a row
    // could pin the threshold instead of drifting with the runner's hour.
    // The harness was removed in M0.2; the override is still the seam.
    let catch_up = needs_catch_up(config_dir, check_interval, xpst_publish::now(env));
    let max_count = if catch_up { 20 } else { 5 };

    // The shipped `watch` prints this BEFORE the cycle it describes
    // (`console.print("[yellow]Mac was asleep. Running catch-up...[/yellow]")`
    // then `scheduler._run_check(catch_up=True)`), and only in the
    // unidirectional branch — the bidirectional branch never asks.
    if catch_up && !bidirectional && !quiet {
        let _ = write_text(out, "Mac was asleep. Running catch-up...\n");
    }

    if bidirectional {
        // The shipped bidirectional branch calls
        // `engine.check_and_post_bidirectional()` directly — a different
        // cycle from the unidirectional one (posting window first, composite
        // `source:video_id` keys, cross-post to the OTHER platforms only).
        let now = xpst_publish::now(env);
        let state = xpst_state::status::effective_state(config_dir);
        let posts =
            xpst_publish::bidirectional::check_all_sources(service, &state, targets, 5, now);
        for post in &posts {
            let run = xpst_publish::bidirectional::publish_post(batch, service, post, downloads);
            if !quiet {
                if let Some(error) = &run.download_error {
                    let _ = write_text(
                        out,
                        &format!("  {}: download failed: {error}\n", run.video_id),
                    );
                } else if let Some(outcome) = &run.outcome {
                    let code = xpst_publish::report::live_exit_code(outcome);
                    let document = xpst_publish::report::batch_cli(outcome, code);
                    let _ = write_text(out, &render_result(&document));
                }
            }
        }
    } else {
        let mut fetched = Vec::new();
        match service.fetch(source, max_count) {
            FetchOutcome::Fetched(videos) => fetched.extend(videos),
            FetchOutcome::Failed { source, error } => {
                if !quiet {
                    let _ = write_text(out, &format!("Error: {source} source failed: {error}\n"));
                }
            }
            FetchOutcome::Unconfigured { source, reason } => {
                if !quiet {
                    let _ = write_text(out, &format!("{source}: {reason}\n"));
                }
            }
        }

        let state = xpst_state::status::effective_state(config_dir);
        let new_videos = SourceService::filter_new(fetched, &state, targets);
        for video in &new_videos {
            // The anti-bot gate, asked PER CANDIDATE with the destinations
            // that are still missing: the shipped `Scheduler._run_check` →
            // `check_and_post` → `_process_video` settles
            // `state.is_video_posted` per destination BEFORE it builds an
            // uploader (`engine.py:726`), so an already-live destination is
            // an `already_posted` no-op (`published`) and never reaches the
            // gate. Asking it with an EMPTY already-posted set stamped the
            // gate's deferral onto a destination the shipped engine reports
            // as `OK` — B44's defect, fixed for `run`/`xpst_run` and left
            // here.
            let already_posted = already_posted_for(&state, &video.video_id, targets);
            // **`watch` has no content refusal either.** The shipped
            // `_process_video` hands every destination to
            // `upload_to_platform`, which asks the gate FIRST and only then
            // encodes — so a text-only destination gets the gate's deferral
            // outside the window and the encoder's own
            // `Encoding failed: Unknown platform: <p>` inside it.
            let unsupported: Vec<String> = Vec::new();
            let window_refusal = xpst_publish::candidates::batch_window_refusal_with(
                env,
                targets,
                connected,
                &already_posted,
                &unsupported,
            );
            let window_refusal = window_refusal.map(|refusal| {
                if xpst_publish::window::PostingWindow::local(xpst_publish::now(env)).is_open() {
                    xpst_publish::candidates::with_encoding_failures(
                        refusal,
                        targets,
                        connected,
                        &already_posted,
                    )
                } else {
                    refusal
                }
            });
            // The loop publishes through the SAME composition root `run`
            // uses: download the candidate, compose the request, call
            // `publish_live_with`. A download failure is reported and the
            // loop continues to the next candidate rather than dying.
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
                        batch, service, video, targets, downloads,
                    );
                    match run.outcome {
                        Some(outcome) => xpst_publish::candidates::CandidateRun {
                            outcome: Some(xpst_publish::candidates::with_encoding_failures(
                                outcome,
                                targets,
                                connected,
                                &already_posted,
                            )),
                            ..run
                        },
                        None => run,
                    }
                }
            };
            if !quiet {
                if let Some(error) = &run.download_error {
                    let _ = write_text(
                        out,
                        &format!("  {}: download failed: {error}\n", video.video_id),
                    );
                } else if let Some(outcome) = &run.outcome {
                    let code = xpst_publish::report::live_exit_code(outcome);
                    let document = xpst_publish::report::batch_cli(outcome, code);
                    let _ = write_text(out, &render_result(&document));
                }
            }
        }
    }

    // `update_last_check_time` + `save`: the shipped `Scheduler._run_check`
    // stamps the cycle's clock after `check_and_post` returns, so a cycle
    // that failed every upload still records that it ran. `xpst status`
    // renders it as `last_check`. A write that fails IS an exception in the
    // shipped `try:` block, so it fails the cycle (and the loop retries).
    xpst_state::StateManager::open(config_dir)
        .and_then(|mut manager| manager.update_last_check_time())
        .map_err(|error| error.to_string())?;

    // `update_last_wake_check` + `save`: the catch-up heuristic's clock.
    record_wake_check(config_dir).map_err(|error| error.to_string())?;

    // The journal is one record per cycle, so a loop that runs for months
    // would grow `plans/` without limit (~8,600 files a month at a 5-minute
    // interval). Prune the records that are finished and older than a day:
    // a plan whose every destination settled is not resumable, and a day is
    // long enough that a retry inside the window still finds its record.
    // (The shipped engine has no journal; a prune failure is not a cycle
    // failure, so it stays best-effort.)
    let _ = xpst_pipeline::journal::PlanJournal::open(config_dir)
        .prune(xpst_publish::now(env).as_millisecond(), PLAN_RETENTION_MS);

    Ok(if bidirectional {
        jittered_interval(check_interval as f64, uniform_sample())
    } else {
        check_interval as f64
    })
}

/// The SIGINT channel the loop's sleep waits on.
///
/// The shipped `watch` sleeps with `time.sleep`, which a `KeyboardInterrupt`
/// interrupts; the loop's `except KeyboardInterrupt` then prints
/// `Stopped by user` and breaks. A Rust `thread::sleep` is not interrupted, so
/// the handler is installed once and the sleep waits on a channel with a
/// timeout — the same "wake early on Ctrl+C" behaviour.
struct Interrupts {
    #[cfg(unix)]
    receiver: Option<std::sync::mpsc::Receiver<()>>,
}

impl Interrupts {
    fn install() -> Self {
        #[cfg(unix)]
        {
            use std::sync::mpsc;
            let (sender, receiver) = mpsc::channel::<()>();
            // `tokio::signal` needs a runtime, and `signal()` REGISTERS the
            // handler when it is called — so the runtime is built and entered
            // here, on the caller's thread, and only the `recv()` loop moves to
            // the worker. Spawning the thread first and registering inside it
            // left a window where a SIGINT still had the default action (kill
            // the process, no `Stopped by user`, pidfile left behind), which is
            // exactly what an interrupt issued as soon as the pidfile appeared
            // hit.
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return Self { receiver: None };
            };
            let stream = {
                let _entered = runtime.enter();
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            };
            let Ok(mut interrupt) = stream else {
                return Self { receiver: None };
            };
            let installed = std::thread::Builder::new()
                .name("xpst-watch-signals".to_string())
                .spawn(move || {
                    runtime.block_on(async move {
                        while interrupt.recv().await.is_some() {
                            if sender.send(()).is_err() {
                                return;
                            }
                        }
                    });
                });
            Self {
                receiver: installed.ok().map(|_| receiver),
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    /// Sleep `seconds`, returning `true` when an interrupt arrived first.
    fn wait(&self, seconds: f64) -> bool {
        #[cfg(unix)]
        {
            if let Some(receiver) = &self.receiver {
                let budget = std::time::Duration::from_secs_f64(seconds.max(0.0));
                return receiver.recv_timeout(budget).is_ok();
            }
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(seconds.max(1.0)));
        false
    }

    /// Whether an interrupt is already queued (a Ctrl+C that landed while the
    /// pidfile was being taken). Non-blocking: `try_recv` on the same channel
    /// [`Self::wait`] reads, so the signal is consumed exactly once.
    fn pending(&self) -> bool {
        #[cfg(unix)]
        {
            if let Some(receiver) = &self.receiver {
                return receiver.try_recv().is_ok();
            }
        }
        false
    }
}

/// The destinations the shipped `_process_video` settles BEFORE the anti-bot
/// gate: `state.is_video_posted` per destination (`engine.py:726`), so an
/// already-live destination is an `already_posted` no-op (`published`) and never
/// reaches `upload_to_platform`.
///
/// The Rust loop passed an EMPTY set, so outside the window a live post was
/// stamped with the gate's deferral — B44's defect, fixed for `run`/`xpst_run`
/// and left here. The local-surface row that would have seen it could not (the
/// shipped `watch` runs `_check_crash_recovery` before its first cycle, and on a
/// partially-posted record that prompt consumes the cycle); that row was removed
/// with the parity harness (M0.2), so
/// `the_gate_is_asked_with_the_destinations_the_record_still_misses` is the
/// guard.
fn already_posted_for(state: &Value, video_id: &str, targets: &[String]) -> Vec<String> {
    let missing = xpst_publish::candidates::still_missing(state, video_id, targets);
    targets
        .iter()
        .filter(|platform| !missing.contains(platform))
        .cloned()
        .collect()
}

/// `Scheduler._needs_catch_up()`: has the machine been asleep past the window?
///
/// The shipped heuristic (`src/xpst/scheduler.py:154-188`) compares
/// `last_wake_check` with **`config.schedule.check_interval * 2`** — it never
/// reads `schedule.catchup_window`. A missing or unparseable stamp is "no
/// catch-up" — the first tick of a fresh profile is a normal one.
///
/// The stored stamp is naive UTC (`_utc_now_iso()`), and the shipped
/// `get_last_wake_check` parses it with `datetime.fromisoformat`, which yields a
/// NAIVE datetime; `_needs_catch_up` then takes its naive branch and compares
/// against `datetime.now()` — the machine's LOCAL wall clock. So a naive stamp
/// is read as local wall clock here too, and an aware one keeps its instant.
fn needs_catch_up(config_dir: &std::path::Path, check_interval: i64, now: jiff::Timestamp) -> bool {
    let state = xpst_state::status::effective_state(config_dir);
    let Some(raw) = state
        .get("health")
        .and_then(|health| health.get("last_wake_check"))
        .and_then(|value| value.as_str())
    else {
        return false;
    };
    let Some(stamp) = wake_instant(raw) else {
        return false;
    };
    let elapsed = now.as_second() - stamp.as_second();
    elapsed > check_interval * 2
}

/// A stored `last_wake_check` as an instant, with the shipped naive reading.
fn wake_instant(raw: &str) -> Option<jiff::Timestamp> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    let aware = text.ends_with('Z')
        || text.ends_with('z')
        || text
            .split_once('T')
            .is_some_and(|(_, tail)| tail.contains('+') || tail[1..].contains('-'));
    if aware {
        return xpst_state::status::parse_instant(text);
    }
    let civil: jiff::civil::DateTime = text.parse().ok()?;
    civil
        .to_zoned_datetime(xpst_publish::window::local_zone())
        .ok()
        .map(|zoned| zoned.timestamp())
}

/// `StateManager.update_last_wake_check()`.
fn record_wake_check(config_dir: &std::path::Path) -> Result<(), xpst_state::StateError> {
    let mut manager = xpst_state::StateManager::open(config_dir)?;
    // `_utc_now_iso()`: naive UTC, no offset — the shipped `get_last_wake_check`
    // parses it with `datetime.fromisoformat` and gets a NAIVE datetime, which
    // `_needs_catch_up` compares against the local wall clock.
    let now = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S%.6f")
        .to_string();
    manager.update_health(|health| {
        health.last_wake_check = Some(now);
    })
}

/// Download one fetched video into the download directory.
#[allow(dead_code)]
fn download_one(
    service: &SourceService,
    video: &xpst_source::service::VideoMetadata,
    downloads: &std::path::Path,
) -> Result<String, String> {
    service.download(&video.source_platform, &video.video_id, downloads)
}

/// The plain-text result of one publish (the shipped `_display_result` shape,
/// without Rich's table borders).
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

/// A uniform draw in `[-0.3, 0.3]`, the shipped `random.uniform(-0.3, 0.3)`.
fn uniform_sample() -> f64 {
    // `getrandom` is already a dependency of this crate (the dashboard token);
    // a 64-bit draw mapped onto the interval is enough for a sleep jitter.
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        return 0.0;
    }
    let value = u64::from_le_bytes(bytes) as f64 / u64::MAX as f64;
    (value * 0.6) - 0.3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_jitter_is_the_shipped_formula() {
        // No jitter: the base interval, unchanged.
        assert_eq!(jittered_interval(900.0, 0.0), 900.0);
        // +30 % and -30 %.
        assert_eq!(jittered_interval(900.0, 0.3), 1170.0);
        assert_eq!(jittered_interval(900.0, -0.3), 630.0);
        // The floor: a short interval cannot jitter below 60 s.
        assert_eq!(jittered_interval(60.0, -0.3), 60.0);
        assert_eq!(jittered_interval(30.0, 0.0), 60.0);
    }

    #[test]
    fn the_sample_stays_inside_the_shipped_band() {
        for _ in 0..64 {
            let sample = uniform_sample();
            assert!(
                (-0.3..=0.3).contains(&sample),
                "sample {sample} out of band"
            );
        }
    }

    /// The gate's already-posted set is the destinations the record still
    /// MISSES, not an empty list.
    ///
    /// The shipped `_process_video` settles `state.is_video_posted` per
    /// destination BEFORE it builds an uploader (`engine.py:726`), so an
    /// already-live destination is an `already_posted` no-op (`published`) and
    /// never reaches the anti-bot gate. The Rust loop passed `&[]`, so outside
    /// the window a live post was stamped with the gate's deferral — B44's
    /// defect, fixed for `run`/`xpst_run` and left here.
    ///
    /// The local-surface row could not see it: the shipped `watch` runs
    /// `_check_crash_recovery` before its first cycle, and on a partially-posted
    /// record that prompt consumes the cycle (the text row stripped it as a named
    /// divergence), so the row compared the banner only. That row was removed
    /// with the parity harness (M0.2); this test is the guard.
    #[test]
    fn the_gate_is_asked_with_the_destinations_the_record_still_misses() {
        let dir = std::env::temp_dir().join(format!(
            "xpst-watch-already-posted-{}-{}",
            std::process::id(),
            jiff::Timestamp::now().as_nanosecond()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        std::fs::write(
            dir.join("state.json"),
            serde_json::json!({
                "version": 2,
                "posted_videos": {
                    "111": {
                        "source_url": "",
                        "source_platform": "",
                        "caption": "",
                        "posted_to": {"youtube": {"id": "yt-1", "url": "https://youtu.be/yt-1"}},
                        "downloaded_at": "2026-12-01T00:00:00.000000",
                        "last_attempt": "2026-12-01T00:00:00.000000",
                        "content_hash": null,
                        "errors": {},
                    }
                },
                "content_hashes": {},
                "health": {"total_processed": 1, "platforms": {}},
            })
            .to_string(),
        )
        .expect("seed state.json");
        let state = xpst_state::status::effective_state(&dir);
        let targets = vec!["youtube".to_string(), "x".to_string()];
        assert_eq!(
            already_posted_for(&state, "111", &targets),
            vec!["youtube".to_string()],
            "the gate must be told youtube is already posted"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_catch_up_threshold_is_two_check_intervals() {
        // `Scheduler._needs_catch_up` compares against `check_interval * 2`, not
        // `schedule.catchup_window` (172800 s). A stamp 2 h old is a catch-up
        // under the shipped rule and NOT one under the old window rule.
        let dir = std::env::temp_dir().join(format!(
            "xpst-watch-catchup-{}-{}",
            std::process::id(),
            jiff::Timestamp::now().as_nanosecond()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        // A NAIVE stamp is read as LOCAL wall clock (the shipped
        // `datetime.fromisoformat` + `datetime.now()` pair), so the seed is
        // local too — a UTC stamp would be seven hours in the future on a
        // machine west of Greenwich and the test would pass only under TZ=UTC.
        let two_hours_ago = jiff::Timestamp::now()
            .checked_sub(jiff::Span::new().hours(2))
            .expect("two hours ago")
            .to_zoned_datetime(xpst_publish::window::local_zone())
            .strftime("%Y-%m-%dT%H:%M:%S%.6f")
            .to_string();
        std::fs::write(
            dir.join("state.json"),
            serde_json::json!({
                "version": 2,
                "posted_videos": {},
                "health": {"total_processed": 0, "last_check": null,
                           "last_wake_check": two_hours_ago, "platforms": {}},
            })
            .to_string(),
        )
        .expect("seed state.json");
        // The comparison clock is the caller's (the cycle's `XPST_NOW_MS`), so
        // the test pins it instead of racing the wall clock.
        let now = jiff::Timestamp::now();
        // 900 s * 2 = 1800 s: two hours is well past it.
        assert!(needs_catch_up(&dir, 900, now));
        // A 4-hour interval doubles to 8 h: two hours is inside it.
        assert!(!needs_catch_up(&dir, 14_400, now));
        // No stamp at all is a normal first tick.
        std::fs::write(
            dir.join("state.json"),
            serde_json::json!({"version": 2, "posted_videos": {}, "health": {}}).to_string(),
        )
        .expect("seed empty state.json");
        assert!(!needs_catch_up(&dir, 900, now));
        std::fs::remove_dir_all(&dir).ok();
    }
}
