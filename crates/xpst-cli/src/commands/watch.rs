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
//! * **The catch-up.** A tick whose `last_wake_check` is older than the catch-up
//!   window fetches 20 videos instead of 5, so a laptop that slept through
//!   several cycles does not silently drop them.
//!
//! **The guard is the same pidfile `run` takes**, held for the whole loop: a
//! watch that overlapped a cron `run` would double-post.
//!
//! **Divergence, recorded in the ledger note:** the shipped loop prints Rich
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
    let interval =
        leaf.and_then(|matches| crate::clickargs::leaf_integer(Some(matches), "opt:interval"));

    let view = match config_view::resolve(global) {
        Ok(view) => view,
        Err(error) => return crate::commands::bootstrap::report(out, err, &error),
    };
    let config_dir = view.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();

    // A watch loop with no destination can never publish anything: refuse at
    // startup instead of looping forever on an empty run.
    let targets = match resolve_run_targets(&view, &config_dir, &env) {
        Ok(targets) => targets,
        Err(reason) => {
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
        let catch_up = needs_catch_up(&config_dir, &view);
        let max_count = if catch_up { 20 } else { 5 };
        let sources: Vec<String> = if bidirectional {
            service.enabled_source_names()
        } else {
            vec![source.clone()]
        };

        let mut fetched = Vec::new();
        for name in &sources {
            match service.fetch(name, max_count) {
                FetchOutcome::Fetched(videos) => fetched.extend(videos),
                FetchOutcome::Failed { source, error } => {
                    if !quiet {
                        let _ =
                            write_text(out, &format!("Error: {source} source failed: {error}\n"));
                    }
                }
                FetchOutcome::Unconfigured { source, reason } => {
                    if !quiet {
                        let _ = write_text(out, &format!("{source}: {reason}\n"));
                    }
                }
            }
        }

        let state = xpst_state::status::effective_state(&config_dir);
        let new_videos = SourceService::filter_new(fetched, &state, &targets);
        for video in &new_videos {
            // The loop publishes through the SAME composition root `run` uses:
            // download the candidate, compose the request, call
            // `publish_live_with`. A download failure is reported and the loop
            // continues to the next candidate rather than dying.
            let run = xpst_publish::candidates::publish_candidate(
                &batch, &service, video, &targets, &downloads,
            );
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

        // `update_last_check_time` + `save`: the shipped `Scheduler._run_check`
        // stamps the cycle's clock after `check_and_post` returns, so a cycle
        // that failed every upload still records that it ran. `xpst status`
        // renders it as `last_check`.
        if let Ok(mut manager) = xpst_state::StateManager::open(&config_dir) {
            let _ = manager.update_last_check_time();
        }

        // `update_last_wake_check` + `save`: the catch-up heuristic's clock.
        let _ = record_wake_check(&config_dir);

        let sleep_s = if bidirectional {
            jittered_interval(check_interval as f64, uniform_sample())
        } else {
            check_interval as f64
        };
        if !quiet {
            let _ = write_text(out, &format!("Next check in {sleep_s:.0}s...\n"));
        }
        std::thread::sleep(std::time::Duration::from_secs_f64(sleep_s.max(1.0)));
    }
}

/// `Scheduler._needs_catch_up()`: has the machine been asleep past the window?
///
/// The shipped heuristic compares `last_wake_check` with the catch-up window
/// (`schedule.catchup_window`, 172800 s by default). A missing or unparseable
/// stamp is "no catch-up" — the first tick of a fresh profile is a normal one.
fn needs_catch_up(config_dir: &std::path::Path, view: &config_view::ConfigView) -> bool {
    let window = view
        .document()
        .get("schedule")
        .and_then(|section| section.get("catchup_window"))
        .and_then(xpst_config::Value::as_i64)
        .unwrap_or(172_800);
    let state = xpst_state::status::effective_state(config_dir);
    let Some(stamp) = state
        .get("health")
        .and_then(|health| health.get("last_wake_check"))
        .and_then(|value| value.as_str())
        .and_then(xpst_state::status::parse_instant)
    else {
        return false;
    };
    let elapsed = jiff::Timestamp::now().as_second() - stamp.as_second();
    elapsed > window
}

/// `StateManager.update_last_wake_check()`.
fn record_wake_check(config_dir: &std::path::Path) -> Result<(), xpst_state::StateError> {
    let mut manager = xpst_state::StateManager::open(config_dir)?;
    let now = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S%.6f%:z")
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
}
