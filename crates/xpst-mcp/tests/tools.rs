//! Behaviour of the ported read-only tools, driven from fixture stores.
//!
//! Each test writes the same JSON/YAML shape the Python engine writes and
//! asserts the payload the tool returns. Nothing here touches the network or a
//! real profile directory.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use xpst_mcp::registry::registry;
use xpst_mcp::{StorePaths, ToolContext};

fn profile(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create fixture profile");
    dir
}

fn ctx(dir: &Path) -> ToolContext {
    ToolContext::new(StorePaths::at(dir))
}

fn call(ctx: &ToolContext, tool: &str, args: Value) -> Value {
    registry()
        .dispatch(ctx, tool, &args)
        .unwrap_or_else(|err| panic!("{tool} failed: {err}"))
}

/// [`call`] for a tool that answers an ERROR result carrying its own document.
///
/// The per-destination failure rule serves the handler's document as the error
/// body, so a test that wants to assert the document reads it from the error's
/// text rather than from an `Ok` payload.
fn call_error_document(ctx: &ToolContext, tool: &str, args: &Value) -> Value {
    match registry().dispatch(ctx, tool, args) {
        Ok(payload) => panic!("{tool} answered a success payload instead of an error: {payload}"),
        Err(err) => {
            let text = err.to_string();
            serde_json::from_str(&text)
                .unwrap_or_else(|parse| panic!("{tool} error body is not JSON ({parse}): {text}"))
        }
    }
}

/// [`call_error_document`] with the clock pinned through `XPST_NOW_MS`.
fn call_error_document_at(ctx: &ToolContext, tool: &str, args: &Value, now_ms: i64) -> Value {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = std::env::var("XPST_NOW_MS").ok();
    std::env::set_var("XPST_NOW_MS", now_ms.to_string());
    let result = registry().dispatch(ctx, tool, args);
    match previous {
        Some(value) => std::env::set_var("XPST_NOW_MS", value),
        None => std::env::remove_var("XPST_NOW_MS"),
    }
    match result {
        Ok(payload) => panic!("{tool} answered a success payload instead of an error: {payload}"),
        Err(err) => {
            let text = err.to_string();
            serde_json::from_str(&text)
                .unwrap_or_else(|parse| panic!("{tool} error body is not JSON ({parse}): {text}"))
        }
    }
}

/// An instant that is 02:00 in the PROCESS's own zone, so the posting window is
/// closed whatever zone the runner is in.
///
/// A hardcoded epoch is a zone-dependent test: `1_796_808_000_000` is 02:20 in
/// `America/Denver` (closed) but 09:20 in `UTC` (OPEN), which is how the
/// per-candidate gate test went red on a UTC CI runner while passing locally.
fn outside_instant() -> i64 {
    let zone = xpst_publish::window::local_zone();
    jiff::civil::date(2026, 12, 9)
        .at(2, 0, 0, 0)
        .to_zoned_datetime(zone)
        .expect("02:00 exists on 2026-12-09 in every zone this test runs in")
        .timestamp()
        .as_millisecond()
}

/// [`call`] with the clock pinned through `XPST_NOW_MS`.
///
/// The live path reads the clock from the environment (the posting window, the
/// limits ledger and the pipeline all take one instant), so a test that needs a
/// specific hour sets it for the duration of the call. The variable is
/// process-wide, so the guard serialises the tests that use it.
///
/// Kept alongside [`call_error_document_at`]: a test that expects a SUCCESS
/// document at a pinned instant needs this one.
#[allow(dead_code)]
fn call_at(ctx: &ToolContext, tool: &str, args: &Value, now_ms: i64) -> Value {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = std::env::var("XPST_NOW_MS").ok();
    std::env::set_var("XPST_NOW_MS", now_ms.to_string());
    let result = registry().dispatch(ctx, tool, args);
    match previous {
        Some(value) => std::env::set_var("XPST_NOW_MS", value),
        None => std::env::remove_var("XPST_NOW_MS"),
    }
    result.unwrap_or_else(|err| panic!("{tool} failed: {err}"))
}

/// Run `body` with `XPST_YTDLP_PATH` pointing at `path`, restoring the previous
/// value.
///
/// The variable is process-wide, so the guard serialises the tests that set it.
/// Without it two tests that each seed their own scripted `yt-dlp` raced, and
/// the loser dialled the real TikTok (`Unable to extract secondary user ID`).
fn with_ytdlp<T>(path: &Path, body: impl FnOnce() -> T) -> T {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = std::env::var("XPST_YTDLP_PATH").ok();
    std::env::set_var("XPST_YTDLP_PATH", path);
    let result = body();
    match previous {
        Some(value) => std::env::set_var("XPST_YTDLP_PATH", value),
        None => std::env::remove_var("XPST_YTDLP_PATH"),
    }
    result
}

/// Run `body` with `XPST_ALLOW_LIVE_PUBLISH=1` set, restoring the previous value.
///
/// The batch tools refuse a live publish unless the switch is on (a bare
/// `xpst run` posted to a real channel during tranche 7's review). The variable
/// is process-wide, so the guard serialises the tests that use it.
fn with_live_publish_allowed<T>(body: impl FnOnce() -> T) -> T {
    with_live_publish_switch(Some("1"), body)
}

/// Run `body` with `XPST_ALLOW_LIVE_PUBLISH` UNSET, restoring the previous value.
///
/// A test that asserts the switch's ABSENCE must take the same lock as the tests
/// that set it: the variable is process-wide, so without the lock a sibling test
/// holding the switch on makes the refusal test publish for real. (Measured: the
/// first version of `an_unpaused_xpst_post_without_the_switch_refuses` raced
/// `with_live_publish_allowed` and reached the uploader.)
fn with_live_publish_disallowed<T>(body: impl FnOnce() -> T) -> T {
    with_live_publish_switch(None, body)
}

fn with_live_publish_switch<T>(value: Option<&str>, body: impl FnOnce() -> T) -> T {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = std::env::var("XPST_ALLOW_LIVE_PUBLISH").ok();
    match value {
        Some(value) => std::env::set_var("XPST_ALLOW_LIVE_PUBLISH", value),
        None => std::env::remove_var("XPST_ALLOW_LIVE_PUBLISH"),
    }
    let result = body();
    match previous {
        Some(value) => std::env::set_var("XPST_ALLOW_LIVE_PUBLISH", value),
        None => std::env::remove_var("XPST_ALLOW_LIVE_PUBLISH"),
    }
    result
}

#[test]
fn config_show_masks_secrets_and_keeps_the_python_projection() {
    let dir = profile("config_show");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n    username: alice\n    client_secrets: /home/someone/secrets.json\n\
         \x20 x:\n    cookies_file: /home/someone/cookies.json\n\
         video:\n  download_dir: /tmp/videos\n  cleanup_after_post: true\n\
         monitoring:\n  log_level: DEBUG\n  dashboard_password_hash: hunter2\n\
         schedule:\n  check_interval: 120\n\
         unrelated_section:\n  secret_key: also-hidden\n",
    )
    .expect("write config");

    let payload = call(&ctx(&dir), "xpst_config_show", json!({}));

    // The file's values win where it has them...
    assert_eq!(payload["accounts"]["youtube"]["enabled"], json!(false));
    assert_eq!(payload["accounts"]["youtube"]["username"], json!("alice"));
    assert_eq!(payload["video"]["download_dir"], json!("/tmp/videos"));
    assert_eq!(payload["video"]["cleanup_after_post"], json!(true));
    assert_eq!(payload["monitoring"]["log_level"], json!("DEBUG"));
    assert_eq!(payload["schedule"]["check_interval"], json!(120));
    // ...and the model's defaults fill the rest, which is what Python serves.
    assert_eq!(payload["accounts"]["youtube"]["video_mode"], json!("auto"));
    assert_eq!(payload["accounts"]["tiktok"]["provider"], json!("local"));
    assert_eq!(payload["monitoring"]["healthcheck_port"], json!(8080));
    // Secrets are masked, empty strings stay empty.
    assert_eq!(
        payload["accounts"]["youtube"]["client_secrets"],
        json!("***")
    );
    assert_eq!(payload["accounts"]["x"]["cookies_file"], json!("***"));
    assert_eq!(
        payload["monitoring"]["dashboard_password_hash"],
        json!("***")
    );
    assert_eq!(payload["accounts"]["youtube"]["channel_id"], json!(""));
    // Nested dataclasses render as Python `repr()` strings.
    assert!(
        payload["video"]["encoding_youtube"]
            .as_str()
            .unwrap_or_default()
            .starts_with("EncodingConfig(resolution="),
        "{}",
        payload["video"]["encoding_youtube"]
    );
    assert!(
        payload["accounts"]["tiktok"]["aggregator"]
            .as_str()
            .unwrap_or_default()
            .starts_with("TikTokAggregatorConfig("),
        "{}",
        payload["accounts"]["tiktok"]["aggregator"]
    );
    assert!(
        payload.get("unrelated_section").is_none(),
        "the projection must not leak sections Python does not return"
    );

    let rendered = serde_json::to_string(&payload).expect("serialise");
    assert!(!rendered.contains("hunter2"));
    assert!(!rendered.contains("also-hidden"));
}

#[test]
fn config_show_answers_the_model_defaults_when_the_profile_is_fresh() {
    // `XPSTConfig.load()` materializes the defaults, so the shipped tool
    // answers a full projection on a profile that has never been used. A
    // file-only projection would report `accounts.youtube.enabled` as absent
    // while the engine actually runs with `true`.
    let dir = profile("config_show_missing");
    let payload = call(&ctx(&dir), "xpst_config_show", json!({}));
    assert_eq!(payload["accounts"]["youtube"]["enabled"], json!(true));
    assert_eq!(payload["accounts"]["threads"]["enabled"], json!(false));
    assert_eq!(payload["monitoring"]["log_level"], json!("INFO"));
    assert_eq!(payload["schedule"]["check_interval"], json!(900));
    // The profile owns the shipped `~/.xpst` paths: `XPSTConfig.load()` rebases
    // them onto the active config directory, so a sandboxed profile is told its
    // own log file and download directory rather than the operator's.
    assert_eq!(
        payload["monitoring"]["log_file"],
        json!(format!("{}/logs/xpst.log", dir.display()))
    );
    assert_eq!(
        payload["video"]["download_dir"],
        json!(format!("{}/downloads", dir.display()))
    );
}

#[test]
fn status_counts_match_the_python_statistics_contract() {
    let dir = profile("status");
    std::fs::write(
        dir.join("state.json"),
        serde_json::to_string_pretty(&json!({
            "version": 2,
            "posted_videos": {
                "a": {"posted_to": {"youtube": {}, "x": {}}},
                "b": {"posted_to": {"youtube": {}}},
                "c": {"posted_to": {"bluesky": {}}},
                "d": {"errors": {"tiktok": {"error": "boom"}, "x": {"error": "nope"}}}
            },
            "health": {
                "total_processed": 7,
                "last_check": "2026-11-16T10:00:00",
                "last_wake_check": null,
                "platforms": {
                    "youtube": {"status": "healthy", "last_success": "2026-11-16T09:59:00", "failures": 0}
                }
            }
        }))
        .expect("serialise state"),
    )
    .expect("write state");

    let payload = call(&ctx(&dir), "xpst_status", json!({}));

    assert_eq!(payload["total_videos_tracked"], json!(4));
    assert_eq!(payload["total_processed"], json!(7));
    assert_eq!(payload["cross_posted_count"], json!(4));
    assert_eq!(payload["by_platform"]["youtube"], json!(2));
    assert_eq!(payload["by_platform"]["x"], json!(1));
    assert_eq!(payload["by_platform"]["threads"], json!(0));
    assert_eq!(payload["dead_letter_count"], json!(2));
    assert_eq!(
        payload["platform_health"]["youtube"]["historical"],
        json!(true)
    );
    assert_eq!(
        payload["platform_health"]["youtube"]["source"],
        json!("state_history")
    );
    assert!(payload["platform_health_note"]
        .as_str()
        .expect("note")
        .contains("not a live check"));
}

#[test]
fn status_of_a_fresh_install_is_the_empty_ledger_not_an_error() {
    let dir = profile("status_empty");
    let payload = call(&ctx(&dir), "xpst_status", json!({}));
    assert_eq!(payload["total_videos_tracked"], json!(0));
    assert_eq!(payload["by_platform"]["youtube"], json!(0));
    assert!(payload["platform_health"]
        .as_object()
        .expect("object")
        .is_empty());
}

#[test]
fn rate_limit_status_reports_active_cooldowns_and_idle_ones() {
    let dir = profile("rate_limit");
    std::fs::write(
        dir.join("rate_cooldowns.json"),
        serde_json::to_string(&json!({
            "instagram": {
                "strikes": 2,
                "until_iso": "2026-11-17T12:03:20+00:00",
                "last_hit_iso": "2026-11-17T12:00:00+00:00",
                "last_reason": "429",
                "clean_publishes_since_hit": 0
            },
            "x": {
                "strikes": 1,
                "until_iso": "2026-11-17T09:00:00+00:00",
                "last_hit_iso": "2026-11-17T08:00:00+00:00",
                "last_reason": "old",
                "clean_publishes_since_hit": 3
            },
            "tiktok": {"strikes": 0, "until_iso": "", "last_hit_iso": "", "last_reason": "", "clean_publishes_since_hit": 0}
        }))
        .expect("serialise"),
    )
    .expect("write cooldowns");

    let path = dir.join("rate_cooldowns.json");
    let now: jiff::Timestamp = "2026-11-17T12:00:00+00:00".parse().expect("instant");
    let payload = xpst_mcp::tools::rate_limit::report(&path, now).expect("report");

    assert_eq!(payload["state"], json!("cooling"));
    assert_eq!(payload["active"], json!(["instagram"]));
    assert_eq!(
        payload["cooldowns"]["instagram"]["remaining_s"],
        json!(200.0)
    );
    assert_eq!(
        payload["cooldowns"]["instagram"]["remaining_human"],
        json!("3m 20s")
    );
    assert_eq!(payload["file_present"], json!(true));
    assert!(
        payload["cooldowns"].get("tiktok").is_none(),
        "idle records are omitted"
    );
    assert!(payload["note"]
        .as_str()
        .expect("note")
        .contains("does not fail them"));
}

#[test]
fn rate_limit_status_is_idle_with_no_file() {
    let dir = profile("rate_limit_empty");
    let payload = call(&ctx(&dir), "xpst_rate_limit_status", json!({}));
    assert_eq!(payload["state"], json!("idle"));
    assert_eq!(payload["file_present"], json!(false));
    assert!(payload["active"].as_array().expect("array").is_empty());
}

#[test]
fn schedule_list_sorts_entries_and_reports_the_pause_marker() {
    let dir = profile("schedule");
    std::fs::write(
        dir.join("schedule.json"),
        serde_json::to_string(&json!([
            {"id": "later", "status": "pending", "scheduled_time": "2026-12-01T15:00:00+00:00", "caption": "b"},
            {"id": "sooner", "status": "pending", "scheduled_time": "2026-11-20T09:00:00+00:00", "caption": "a"}
        ]))
        .expect("serialise"),
    )
    .expect("write schedule");
    std::fs::write(
        dir.join("schedule.paused.json"),
        serde_json::to_string(&json!({"paused_at": "2026-11-17T08:00:00", "reason": "travel"}))
            .expect("serialise"),
    )
    .expect("write pause marker");
    std::fs::write(
        dir.join("schedule.json.paused-20261101-120000"),
        serde_json::to_string(&json!([{"id": "parked"}, {"id": "parked2"}])).expect("serialise"),
    )
    .expect("write snapshot");

    let payload = call(&ctx(&dir), "xpst_schedule_list", json!({}));

    let schedules = payload["schedules"].as_array().expect("array");
    assert_eq!(schedules.len(), 2);
    assert_eq!(schedules[0]["id"], json!("sooner"));
    assert!(schedules[0]["scheduled_time_local"].is_string());
    assert_eq!(payload["paused"]["paused"], json!(true));
    assert_eq!(payload["paused"]["reason"], json!("travel"));
    let snapshots = payload["paused_snapshots"].as_array().expect("snapshots");
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0]["entries"], json!(2));
    assert!(payload["note"].as_str().expect("note").contains("PAUSED"));
}

#[test]
fn an_unreadable_pause_marker_fails_closed() {
    let dir = profile("schedule_bad_marker");
    std::fs::write(dir.join("schedule.paused.json"), "{not json").expect("write marker");
    let payload = call(&ctx(&dir), "xpst_schedule_list", json!({}));
    assert_eq!(payload["paused"]["paused"], json!(true));
    assert_eq!(
        payload["paused"]["reason"],
        json!("unreadable pause marker")
    );
    assert!(payload.get("paused_snapshots").is_none());
}

#[test]
fn a_corrupt_schedule_entry_is_listed_verbatim_with_a_null_local_time() {
    let dir = profile("schedule_corrupt_entry");
    std::fs::write(
        dir.join("schedule.json"),
        serde_json::to_string(&json!([{"id": "bad", "scheduled_time": "not-a-time"}]))
            .expect("serialise"),
    )
    .expect("write schedule");
    let payload = call(&ctx(&dir), "xpst_schedule_list", json!({}));
    let entry = &payload["schedules"][0];
    assert_eq!(entry["scheduled_time"], json!("not-a-time"));
    assert_eq!(entry["scheduled_time_local"], Value::Null);
}

#[test]
fn providers_serves_the_captured_catalog_verbatim() {
    let dir = profile("providers");
    let payload = call(&ctx(&dir), "xpst_providers", json!({}));
    let expected: Value = serde_json::from_str(
        &std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/python_providers.json"),
        )
        .expect("fixture"),
    )
    .expect("fixture json");
    assert_eq!(payload, expected);
    assert!(payload["sources"]
        .as_array()
        .expect("sources")
        .iter()
        .any(|item| item["name"] == json!("tiktok")));
    assert!(payload["destinations"]
        .as_array()
        .expect("destinations")
        .iter()
        .any(|item| item["name"] == json!("youtube")));
}

#[test]
fn readiness_serves_the_report_and_mirrors_its_verdict() {
    let dir = profile("readiness");
    let payload = call(&ctx(&dir), "xpst_readiness", json!({}));

    assert_eq!(payload["contract_version"], json!(1));
    // `ok` is the report's own verdict, never a constant: a pristine profile is
    // not ready, so an agent gating on `ok` must not proceed.
    assert_eq!(payload["ok"], json!(false));
    assert_eq!(payload["readiness"]["ready"], json!(false));
    let checks = payload["readiness"]["checks"]
        .as_array()
        .expect("checks array");
    assert!(
        checks.len() >= 5,
        "the report must carry the setup checks, got {}",
        checks.len()
    );
    let ids: Vec<&str> = checks
        .iter()
        .map(|check| check["id"].as_str().unwrap_or_default())
        .collect();
    for expected in [
        "python",
        "directories",
        "ffmpeg",
        "yt_dlp",
        "source",
        "destinations",
    ] {
        assert!(ids.contains(&expected), "missing check {expected}: {ids:?}");
    }
    // The first-run config is materialized, exactly as `XPSTConfig.load` does.
    assert!(dir.join("config.yaml").exists());
}

#[test]
fn security_audit_serves_the_tool_document_not_the_cli_one() {
    let dir = profile("security");
    let payload = call(&ctx(&dir), "xpst_security_audit", json!({}));

    assert!(payload["overall_status"].is_string());
    let checks = payload["checks"].as_array().expect("checks array");
    assert!(checks.len() >= 5, "got {} checks", checks.len());
    // `cli.py:7906` adds `check_count` on top of `run_security_checks`; the MCP
    // tool serves the raw document, so the field must NOT be here.
    assert!(
        payload.get("check_count").is_none(),
        "the MCP tool must serve run_security_checks verbatim"
    );
    let names: Vec<&str> = checks
        .iter()
        .map(|check| check["check"].as_str().unwrap_or_default())
        .collect();
    for expected in [
        "dashboard_localhost",
        "mcp_readonly",
        "provider_mode",
        "ffmpeg_available",
        "encrypted_storage",
    ] {
        assert!(
            names.contains(&expected),
            "missing check {expected}: {names:?}"
        );
    }
    // A CLI process never binds the dashboard, so the row is honest about it.
    let dashboard = checks
        .iter()
        .find(|check| check["check"] == json!("dashboard_localhost"))
        .expect("dashboard row");
    assert_eq!(dashboard["status"], json!("unobserved"));
}

#[test]
fn best_time_is_empty_without_a_ledger_and_shapes_both_forms() {
    let dir = profile("best_time");
    let all = call(&ctx(&dir), "xpst_best_time", json!({}));
    assert_eq!(all, json!({"best_times": {}}));

    let one = call(&ctx(&dir), "xpst_best_time", json!({"platform": "youtube"}));
    assert_eq!(one, json!({"platform": "youtube", "best_time": null}));
}

/// `xpst_activity`: one row per (video, platform) failure, `retry` only when the
/// uploader classified the failure as retryable, newest first.
///
/// The `instagram` entry is a bare string on purpose — the handler skips a
/// non-dict result, and `get_statistics` raises on one, so this branch could not
/// be carried by the shared protocol fixture (removed with the parity harness in
/// M0.2).
#[test]
fn activity_flattens_failures_and_skips_a_non_dict_entry() {
    let dir = profile("activity");
    std::fs::write(
        dir.join("state.json"),
        r#"{
          "version": 2,
          "posted_videos": {
            "vid-a": {
              "source_url": "https://example.invalid/a",
              "last_attempt": "2026-11-20T10:00:00+00:00",
              "errors": {
                "youtube": {"error": "quota exceeded", "retryable": true, "timestamp": "2026-11-20T10:00:00+00:00"},
                "x": {"error": "rate limited", "retryable": false, "timestamp": "2026-11-19T09:00:00+00:00"},
                "instagram": "not a dict"
              }
            },
            "vid-b": {
              "source_url": "https://example.invalid/b",
              "errors": {"youtube": {"error": "", "retryable": null}}
            }
          },
          "health": {"total_processed": 2, "platforms": {}}
        }"#,
    )
    .expect("write state");

    let payload = call(&ctx(&dir), "xpst_activity", json!({}));

    assert_eq!(payload["count"], json!(3), "the non-dict entry is skipped");
    let rows = payload["failures"].as_array().expect("failures");
    assert_eq!(rows.len(), 3);
    // Newest first: vid-a/youtube, vid-a/x, then the undated vid-b row.
    assert_eq!(rows[0]["video_id"], json!("vid-a"));
    assert_eq!(rows[0]["platform"], json!("youtube"));
    assert_eq!(rows[0]["action"], json!("retry"));
    assert_eq!(rows[0]["retryable"], json!(true));
    assert_eq!(rows[1]["action"], json!("review"));
    assert_eq!(rows[1]["retryable"], json!(false));
    // `error or "Unknown error"`, and a missing timestamp stays null.
    assert_eq!(rows[2]["error"], json!("Unknown error"));
    assert_eq!(rows[2]["last_attempt"], Value::Null);
    assert_eq!(rows[2]["action"], json!("review"));
    assert_eq!(rows[2]["post_id"], Value::Null);
    assert_eq!(rows[2]["post_url"], Value::Null);
}

/// `xpst_followers`: per-platform count, growth over the last seven snapshots,
/// and the history oldest-first.
#[test]
fn followers_reports_counts_growth_and_history() {
    let dir = profile("followers");
    let store = xpst_store::Store::open(dir.join("analytics.db")).expect("open ledger");
    for (platform, count, captured_at) in [
        ("youtube", 1200, "2026-11-01T00:00:00+00:00"),
        ("youtube", 1240, "2026-11-08T00:00:00+00:00"),
        ("youtube", 1310, "2026-11-15T00:00:00+00:00"),
        ("x", 480, "2026-11-15T00:00:00+00:00"),
    ] {
        store
            .record_followers(platform, count, captured_at)
            .expect("seed follower");
    }

    let payload = call(&ctx(&dir), "xpst_followers", json!({}));

    assert_eq!(payload["total_followers"], json!(1790));
    assert_eq!(payload["platform_count"], json!(2));
    let platforms = payload["platforms"].as_array().expect("platforms");
    // `sorted(latest.items())` — x before youtube.
    assert_eq!(platforms[0]["platform"], json!("x"));
    assert_eq!(platforms[0]["count"], json!(480));
    assert_eq!(
        platforms[0]["growth"],
        json!(0),
        "one snapshot is no growth"
    );
    assert_eq!(platforms[1]["platform"], json!("youtube"));
    assert_eq!(platforms[1]["count"], json!(1310));
    assert_eq!(platforms[1]["growth"], json!(110));
    assert_eq!(
        platforms[1]["history"],
        json!([
            {"count": 1200, "captured_at": "2026-11-01T00:00:00+00:00"},
            {"count": 1240, "captured_at": "2026-11-08T00:00:00+00:00"},
            {"count": 1310, "captured_at": "2026-11-15T00:00:00+00:00"},
        ]),
        "history is oldest first"
    );
}

/// `xpst_followers` on a fresh profile: `AnalyticsStore.__init__` creates the
/// ledger, so the answer is zeroes, not an error.
#[test]
fn followers_on_a_fresh_profile_is_zeroes() {
    let dir = profile("followers-fresh");
    let payload = call(&ctx(&dir), "xpst_followers", json!({}));
    assert_eq!(payload["total_followers"], json!(0));
    assert_eq!(payload["platform_count"], json!(0));
    assert_eq!(payload["platforms"], json!([]));
    assert!(dir.join("analytics.db").exists(), "the ledger is created");
}

/// `xpst_capabilities`: the offline catalog projection plus the content
/// contract, with every live-derived fact `null`.
#[test]
fn capabilities_serves_the_offline_catalog_and_the_content_contract() {
    let dir = profile("capabilities");
    // Disable YouTube explicitly: `state` otherwise depends on whether the
    // machine's real `~/.xpst/youtube_token.json` exists, which would make this
    // assertion a property of the developer's profile.
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\naccounts:\n  youtube:\n    enabled: false\n",
    )
    .expect("write config");
    let payload = call(&ctx(&dir), "xpst_capabilities", json!({}));

    assert_eq!(payload["ok"], json!(true));
    assert_eq!(payload["contract_version"], json!(1));
    assert_eq!(
        payload["roles"],
        json!(["source", "video_destination", "messaging", "analytics"])
    );
    let providers = payload["providers"].as_array().expect("providers");
    assert_eq!(providers.len(), 10, "every SUPPORTED_PROVIDERS entry");
    let youtube = providers
        .iter()
        .find(|row| row["name"] == json!("youtube"))
        .expect("youtube");
    assert_eq!(
        youtube.as_object().expect("row").keys().collect::<Vec<_>>(),
        vec![
            "name",
            "display_name",
            "roles",
            "capabilities",
            "state",
            "docs_url"
        ],
        "the tool's projection is six fields, not the CLI's whole catalog entry"
    );
    assert_eq!(youtube["state"], json!("disabled"));
    assert_eq!(
        youtube["roles"],
        json!(["source", "video_destination", "analytics"])
    );
    assert!(youtube["capabilities"]
        .as_array()
        .is_some_and(|caps| caps.contains(&json!("upload"))));
    // The content contract rides along verbatim.
    assert_eq!(payload["content"]["contract_version"], json!(2));
    assert!(payload["content"]["platforms"]["youtube"].is_object());
}

// ── the three tools this tranche added ──────────────────────────────────────

/// `xpst_byo_app` reads the registry's `store_id_key`/`store_secret_key`, not a
/// config field: a store write must flip the status to `encrypted-store`, and a
/// clear must flip it back. A wrong store key would read as "no app configured"
/// forever, which is why this round trip exists.
#[test]
fn byo_app_round_trips_through_the_encrypted_store() {
    let dir = profile("byo_app");
    let context = ctx(&dir);

    let before = call(&context, "xpst_byo_app", json!({"platform": "instagram"}));
    assert_eq!(before["action"], json!("status"));
    assert_eq!(before["platform_status"]["configured"], json!(false));
    assert_eq!(before["platform_status"]["source"], json!(""));

    let stored = call(
        &context,
        "xpst_byo_app",
        json!({
            "platform": "instagram",
            "app_id": "1234567890",
            "app_secret": "parity-secret-1",
        }),
    );
    assert_eq!(stored["action"], json!("stored"));
    assert_eq!(stored["configured"], json!(true));
    assert_eq!(stored["source"], json!("encrypted-store"));
    // Never the identifier in full.
    assert_eq!(stored["app_id_masked"], json!("…7890"));

    // `instagram` and `threads` share one Meta app, so the second platform sees
    // the same credential — the registry's shared store keys, not a per-platform
    // config field.
    let threads = call(&context, "xpst_byo_app", json!({"platform": "threads"}));
    assert_eq!(threads["platform_status"]["configured"], json!(true));
    assert_eq!(
        threads["platform_status"]["source"],
        json!("encrypted-store")
    );

    let cleared = call(
        &context,
        "xpst_byo_app",
        json!({"platform": "instagram", "clear": true}),
    );
    assert_eq!(cleared["action"], json!("clear"));
    assert_eq!(
        cleared["removed"],
        json!(["byo_meta_app_id", "byo_meta_app_secret"])
    );

    let after = call(&context, "xpst_byo_app", json!({"platform": "instagram"}));
    assert_eq!(after["platform_status"]["configured"], json!(false));
}

/// A platform that keeps its app credential in its own connect flow refuses a
/// store call with a bare sentence, and the status read still works.
#[test]
fn byo_app_refuses_a_store_on_a_read_only_platform() {
    let dir = profile("byo_app_readonly");
    let context = ctx(&dir);
    let error = registry()
        .dispatch(
            &context,
            "xpst_byo_app",
            &json!({"platform": "messenger", "app_id": "1234567890"}),
        )
        .expect_err("refused");
    assert_eq!(error.code(), "reported_error");
    assert!(
        error
            .to_string()
            .starts_with("Messenger keeps its app credential in its own connect flow"),
        "{error}"
    );
}

/// `xpst_analytics`'s `live: true` half runs a real collection against every
/// platform API, so it answers a typed `not_implemented` rather than an empty
/// report — "not collected" and "collected nothing" are different answers.
#[test]
fn analytics_refuses_the_live_half() {
    let dir = profile("analytics_live");
    let error = registry()
        .dispatch(&ctx(&dir), "xpst_analytics", &json!({"live": true}))
        .expect_err("the network half is not ported");
    assert_eq!(error.code(), "not_implemented");
    assert!(error.to_string().contains("xpst_analytics"));
}

/// A fresh profile has no ledger and no state: the report is the honest empty
/// document — five platform rows, `totals: null` everywhere, `snapshot_count: 0`
/// — and the store is created rather than reported missing.
#[test]
fn analytics_answers_an_empty_report_on_a_fresh_profile() {
    let dir = profile("analytics_empty");
    let payload = call(&ctx(&dir), "xpst_analytics", json!({}));
    assert_eq!(payload["live"], json!(false));
    assert_eq!(payload["snapshot_count"], json!(0));
    assert_eq!(payload["platforms"], json!({}));
    assert_eq!(payload["posts"], json!([]));
    let report = &payload["outcome_report"];
    assert_eq!(report["live"], json!(false));
    assert_eq!(report["data_source"], Value::Null);
    let platforms = report["platforms"].as_object().expect("platforms");
    assert_eq!(
        platforms.len(),
        5,
        "every platform renders, even with nothing"
    );
    for name in ["youtube", "x", "instagram", "tiktok", "threads"] {
        assert_eq!(platforms[name]["totals"], Value::Null, "{name} totals");
        assert_eq!(platforms[name]["has_data"], json!(false), "{name} has_data");
        assert_eq!(
            platforms[name]["note"],
            json!("No posts recorded for this platform"),
            "{name} note"
        );
        assert_eq!(
            platforms[name]["collection_status"],
            json!("unknown"),
            "{name} status is unknown, never ok"
        );
    }
    assert_eq!(
        report["diagnostics"]["unknown_collection_status_platforms"],
        json!(["youtube", "x", "instagram", "tiktok", "threads"])
    );
}

/// A row recorded during a FAILED collection stays visible but out of the
/// totals, and the platform's aggregate keeps the `null`-not-zero contract.
#[test]
fn analytics_excludes_a_failed_collection_from_the_totals() {
    let dir = profile("analytics_failed_row");
    std::fs::write(
        dir.join("state.json"),
        r#"{"posted_videos": {"vid-1": {"posted_to": {"x": {"id": "x-1", "timestamp": "2026-11-10T01:00:00+00:00"}}}}}"#,
    )
    .expect("seed state");
    let store = xpst_store::Store::open(dir.join("analytics.db")).expect("open ledger");
    store
        .record_snapshots(&[
            xpst_store::NewSnapshot::new("x", "x-1", "2026-11-20T00:00:00+00:00")
                .metrics(xpst_store::Metrics {
                    views: Some(100),
                    likes: Some(10),
                    ..xpst_store::Metrics::default()
                })
                .status(xpst_store::CollectionStatus::Failed),
        ])
        .expect("seed snapshot");

    let payload = call(&ctx(&dir), "xpst_analytics", json!({}));
    let x = &payload["outcome_report"]["platforms"]["x"];
    assert_eq!(x["totals"], Value::Null, "a failed capture is not a total");
    assert_eq!(x["has_data"], json!(false));
    let outcomes = x["outcomes"].as_array().expect("outcomes");
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["metrics"]["views"], json!(100), "still visible");
    assert_eq!(outcomes[0]["counted_in_totals"], json!(false));
    assert_eq!(outcomes[0]["collection_status"], json!("failed"));
    // The aggregate keeps the missing metric missing rather than inventing 0.
    assert_eq!(payload["platforms"]["x"]["views"], json!(100));
    assert_eq!(payload["platforms"]["x"]["comments"], Value::Null);
}

/// `xpst_post`'s LIVE half is ported: without `"dry_run": true` the tool drives
/// the same composition root the CLI's `post` uses. This test pins the one
/// branch a protocol capture cannot record (the shipped handler would attempt a
/// real upload): a profile with no Bluesky credential answers the shipped
/// engine's per-destination auth failure — one failed row, `isError: false`,
/// exit family 3 — and nothing is published.
///
/// The behaviour proof against a scripted transport lives in
/// `crates/xpst-publish/tests/publish_seam.rs` and
/// `crates/xpst-publish/tests/live_branches.rs`; this is the surface wiring.
#[test]
fn post_live_half_reports_a_missing_credential_per_destination() {
    let dir = profile("post_live");
    // Bluesky enabled with no stored app password: the shipped engine's
    // per-destination auth failure, not a preflight refusal.
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n\
         \x20 bluesky:\n    enabled: true\n    identifier: xpst-fake.example\n\
         \x20   service: https://pds.example\n",
    )
    .expect("write config");
    // The clock is pinned inside the posting window: outside it the window would
    // queue the post before the adapter is ever built, which is correct but not
    // what this test is about. The live switch is held for the same reason — the
    // manual tool is a live surface, so without it the guard refuses before the
    // adapter is built at all.
    //
    // The document is an ERROR result: the only destination failed, so an agent
    // that only checks `isError` must not read it as a post that landed.
    let payload = with_live_publish_allowed(|| {
        call_error_document_at(
            &ctx(&dir),
            "xpst_post",
            &json!({"text": "hello world", "platforms": ["bluesky"]}),
            1_796_400_000_000,
        )
    });
    let row = &payload["results"]["bluesky"];
    assert_eq!(row["success"], json!(false));
    assert_eq!(row["outcome"], json!("failed"));
    assert_eq!(row["metadata"]["code"], json!("auth"));
    let sentence = row["error"].as_str().expect("an error sentence");
    assert!(
        sentence.contains("BLUESKY_NOT_CONFIGURED"),
        "the shipped uploader's own sentence: {sentence}"
    );
    assert_eq!(payload["status"], json!("failed"));
    // Nothing was published — and, because this is a TEXT post, nothing is
    // recorded either: the shipped `upload_text_to_platform` writes no
    // `mark_video_failed` and no `update_platform_health` on failure, while
    // `CrossPostEngine.post_text` still ends with `self.state.save()`. So the
    // document is materialised with the facts it already had — an empty
    // `posted_videos` and an all-`ok` platform table — and carries no
    // dead-letter record. (The MEDIA path does record the failure; see
    // `crates/xpst-publish/tests/batch_candidates.rs`.)
    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("state.json")).expect("the document is materialised"),
    )
    .expect("state.json is JSON");
    assert_eq!(
        state["posted_videos"],
        json!({}),
        "a failed TEXT post records no dead-letter entry"
    );
    assert_eq!(
        state["health"]["platforms"]["bluesky"],
        Value::Null,
        "a failed TEXT post does not add a platform-health row"
    );
    assert_eq!(
        state["health"]["total_processed"],
        json!(0),
        "a failed TEXT post does not count as processed"
    );
    assert!(
        !dir.join("schedule.json").exists(),
        "a refused live post queued nothing"
    );
}

/// The dry-run half answers the tool's own document — not the CLI's — and
/// writes nothing: no `rate_limits.json`, no `state.json`, no `schedule.json`.
#[test]
fn post_dry_run_serves_the_tool_document_and_writes_nothing() {
    let dir = profile("post_dry_run");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: true\n\
         \x20   auth_mode: cookies\n    cookies_file: PROFILE/credentials/x_cookies.json\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n"
            .replace("PROFILE", &dir.display().to_string()),
    )
    .expect("seed config");
    let payload = call(
        &ctx(&dir),
        "xpst_post",
        json!({"dry_run": true, "text": "hello world"}),
    );
    assert_eq!(payload["dry_run"], json!(true));
    assert_eq!(payload["network_calls"], json!(false));
    assert_eq!(payload["targets"], json!(["x"]));
    // The tool's document, not the CLI's: a `plan` and an `error` object, and
    // none of the CLI's `items`/`target_source`/`visibility`/`video_mode`.
    assert!(payload.get("plan").is_some(), "{payload}");
    assert!(payload.get("error").is_some(), "{payload}");
    for cli_only in ["items", "target_source", "visibility", "video_mode"] {
        assert!(
            payload.get(cli_only).is_none(),
            "the tool's document must not carry the CLI's `{cli_only}`: {payload}"
        );
    }
    // Nothing was written: the limits ledger, the state document and the queue
    // are all absent.
    for absent in ["rate_limits.json", "state.json", "schedule.json"] {
        assert!(
            !dir.join(absent).exists(),
            "a dry run wrote {absent} into the profile"
        );
    }
}

/// `xpst_backfill` asks the anti-bot gate with each candidate's OWN `missing`
/// set, not with the requested target set.
///
/// The shipped `engine.backfill` → `post_manual(missing_platforms)` asks the
/// gate per candidate (`engine.py:1370-1371`), so a record already posted to one
/// requested destination is not stamped with a gate failure for it. The tool
/// asked the gate ONCE with the requested set, which turned a half-posted record
/// into a failed row for a destination it already carried.
///
/// The clock is pinned OUTSIDE the posting window, so the gate answers for every
/// candidate that reaches it: the half-posted record must report exactly ONE
/// failed destination (`x`), never two.
#[test]
fn backfill_asks_the_gate_with_each_candidates_own_missing_set() {
    let dir = profile("backfill_missing_set");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: true\n\
         \x20 x:\n    enabled: true\n    auth_mode: cookies\n\
         \x20   cookies_file: PROFILE/credentials/x_cookies.json\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n\
         video:\n  download_dir: PROFILE/downloads\n"
            .replace("PROFILE", &dir.display().to_string()),
    )
    .expect("seed config");
    // A record already posted to youtube and still missing x, with its file on
    // disk so it is a candidate at all.
    std::fs::write(
        dir.join("state.json"),
        serde_json::to_string(&json!({
            "version": 2,
            "posted_videos": {
                "half": {
                    "source_url": "",
                    "source_platform": "tiktok",
                    "caption": "half",
                    "posted_to": {"youtube": {"id": "abc", "url": "https://example.invalid/abc"}},
                    "downloaded_at": "2026-12-01T00:00:00.000000",
                    "last_attempt": "2026-12-01T00:00:00.000000",
                    "content_hash": null
                }
            },
            "health": {"total_processed": 1, "platforms": {}, "sources": {}},
            "content_hashes": {}
        }))
        .expect("serialize state"),
    )
    .expect("seed state");
    std::fs::create_dir_all(dir.join("downloads")).expect("downloads dir");
    std::fs::write(dir.join("downloads/half.mp4"), vec![0u8; 64]).expect("seed media");

    // 02:00 in the PROCESS's own zone: outside 08:00-23:00 whatever zone the
    // runner is in. A hardcoded epoch is a zone-dependent test — `1_796_808_000_000`
    // is 02:20 in `America/Denver` (closed) but 09:20 in `UTC` (OPEN), which is
    // how this test went red on a UTC CI runner while passing locally.
    // The live-publish guard is a per-process switch, so it is set for the
    // duration of the call and restored afterwards. The one candidate's only
    // destination is deferred by the gate, so nothing published and the document
    // is an ERROR result.
    let payload = with_live_publish_allowed(|| {
        call_error_document_at(
            &ctx(&dir),
            "xpst_backfill",
            &json!({"platforms": ["youtube", "x"]}),
            outside_instant(),
        )
    });
    let results = payload["results"]
        .as_array()
        .unwrap_or_else(|| panic!("the batch document carries results: {payload}"));
    assert_eq!(results.len(), 1, "one candidate: {payload}");
    let platforms = results[0]["results"]
        .as_object()
        .unwrap_or_else(|| panic!("the row carries its destinations: {payload}"));
    assert_eq!(
        platforms.keys().collect::<Vec<_>>(),
        vec!["x"],
        "the gate was asked with the record's own missing set, not the requested one: {payload}"
    );
    assert!(
        platforms["x"]["error"]
            .as_str()
            .is_some_and(|sentence| sentence.contains("Outside posting hours")),
        "the gate's own sentence: {payload}"
    );
}

/// `xpst_run` refuses only when NO uploader initialised, as `_handle_run` does.
///
/// The shipped handler asks `_engine_uploaders(engine)` — the map of uploaders
/// the engine actually built — and refuses only when it is EMPTY. A Bluesky-only
/// profile initialises the Bluesky uploader, so the shipped run PROCEEDS,
/// fetches, and reports the destination's own failure. The Rust tool refused
/// whenever the VIDEO route resolved to nothing, which is a different condition
/// and answered a refusal document for a run the shipped handler performs.
#[test]
fn run_proceeds_on_a_profile_whose_only_destination_cannot_publish_video() {
    let dir = profile("run_bluesky_only");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n\
         \x20 x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n\
         \x20 tiktok:\n    enabled: false\n    username: someone\n\
         \x20 bluesky:\n    enabled: true\n\
         video:\n  download_dir: PROFILE/downloads\n"
            .replace("PROFILE", &dir.display().to_string()),
    )
    .expect("seed config");
    std::fs::create_dir_all(dir.join("bin")).expect("bin dir");
    // A scripted source that lists one entry and writes the file on download,
    // so the run reaches the destination instead of stopping at the fetch.
    let ytdlp = dir.join("bin/yt-dlp");
    std::fs::write(
        &ytdlp,
        "#!/bin/sh\n\
         for arg in \"$@\"; do\n  if [ \"$arg\" = \"--dump-json\" ]; then LIST=1; fi\ndone\n\
         if [ -n \"$LIST\" ]; then\n\
         \x20 echo '{\"id\":\"111\",\"description\":\"first clip\",\"duration\":12.5,\"uploader\":\"someone\",\"url\":\"https://www.tiktok.com/@someone/video/111\"}'\n\
         \x20 exit 0\nfi\n\
         prev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"-o\" ]; then OUT=\"$arg\"; fi\n  prev=\"$arg\"\ndone\n\
         if [ -n \"$OUT\" ]; then\n  i=0\n  while [ $i -lt 2048 ]; do printf x; i=$((i+1)); done > \"$OUT\"\n  exit 0\nfi\nexit 0\n",
    )
    .expect("seed yt-dlp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755))
            .expect("chmod yt-dlp");
    }

    // `XPST_YTDLP_PATH` is process-wide, so the guard serialises the tests that
    // set it: two tests that each point it at their own stub raced, and the
    // loser dialled the real TikTok.
    // Every destination failed, so the document is an ERROR result.
    let payload = with_ytdlp(&ytdlp, || {
        with_live_publish_allowed(|| {
            call_error_document_at(&ctx(&dir), "xpst_run", &json!({}), inside_instant())
        })
    });

    assert_ne!(
        payload["status"], "refused",
        "a Bluesky-only profile is a run the shipped handler performs: {payload}"
    );
    assert_eq!(payload["attempted"], json!(1), "one candidate: {payload}");
    let row = &payload["results"][0]["results"]["bluesky"];
    assert_eq!(
        row["success"],
        json!(false),
        "the destination failed: {payload}"
    );
    // The shipped `_process_video` has no content refusal: it hands the
    // destination to `upload_to_platform`, which asks the gate and then encodes.
    // Inside the window the encoder has no profile for bluesky, so the sentence
    // is the encoder's — not `UNSUPPORTED_FORMAT`.
    assert_eq!(
        row["error"],
        json!("Encoding failed: Unknown platform: bluesky"),
        "the shipped sentence for a text-only destination on the run path: {payload}"
    );
}

/// An instant that is 12:00 in the PROCESS's own zone, so the posting window is
/// open whatever zone the runner is in.
fn inside_instant() -> i64 {
    let zone = xpst_publish::window::local_zone();
    jiff::civil::date(2026, 12, 9)
        .at(12, 0, 0, 0)
        .to_zoned_datetime(zone)
        .expect("12:00 exists on 2026-12-09 in every zone this test runs in")
        .timestamp()
        .as_millisecond()
}

/// `xpst_run`'s destination set is the CONNECTED set, not the video route.
///
/// The shipped `check_and_post` iterates `engine._platforms` — every initialised
/// uploader — and `_process_video` has no `_content_refusal`, so a text-only
/// destination beside a video one is an ATTEMPT that fails in the encoder
/// (`Encoding failed: Unknown platform: <p>`). The tool served the video route,
/// so Bluesky was missing from the wire document entirely.
#[test]
fn run_attempts_a_text_only_destination_beside_a_video_one() {
    let dir = profile("run_video_and_text");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: true\n\
         \x20 x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n\
         \x20 tiktok:\n    enabled: false\n    username: someone\n\
         \x20 bluesky:\n    enabled: true\n\
         video:\n  download_dir: PROFILE/downloads\n"
            .replace("PROFILE", &dir.display().to_string()),
    )
    .expect("seed config");
    std::fs::create_dir_all(dir.join("bin")).expect("bin dir");
    let ytdlp = dir.join("bin/yt-dlp");
    std::fs::write(
        &ytdlp,
        "#!/bin/sh\n\
         for arg in \"$@\"; do\n  if [ \"$arg\" = \"--dump-json\" ]; then LIST=1; fi\ndone\n\
         if [ -n \"$LIST\" ]; then\n\
         \x20 echo '{\"id\":\"111\",\"description\":\"first clip\",\"duration\":12.5,\"uploader\":\"someone\",\"url\":\"https://www.tiktok.com/@someone/video/111\"}'\n\
         \x20 exit 0\nfi\n\
         prev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"-o\" ]; then OUT=\"$arg\"; fi\n  prev=\"$arg\"\ndone\n\
         if [ -n \"$OUT\" ]; then\n  i=0\n  while [ $i -lt 2048 ]; do printf x; i=$((i+1)); done > \"$OUT\"\n  exit 0\nfi\nexit 0\n",
    )
    .expect("seed yt-dlp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755))
            .expect("chmod yt-dlp");
    }

    // `XPST_YTDLP_PATH` is process-wide, so the guard serialises the tests that
    // set it: two tests that each point it at their own stub raced, and the
    // loser dialled the real TikTok.
    // Every destination failed, so the document is an ERROR result.
    let payload = with_ytdlp(&ytdlp, || {
        with_live_publish_allowed(|| {
            call_error_document_at(&ctx(&dir), "xpst_run", &json!({}), inside_instant())
        })
    });

    let rows = payload["results"][0]["results"]
        .as_object()
        .unwrap_or_else(|| panic!("the row carries its destinations: {payload}"));
    assert_eq!(
        rows.keys().collect::<Vec<_>>(),
        vec!["youtube", "bluesky"],
        "the connected set, not the video route: {payload}"
    );
    assert_eq!(
        rows["bluesky"]["error"],
        json!("Encoding failed: Unknown platform: bluesky"),
        "the encoder's own sentence for a text-only destination: {payload}"
    );
    assert_eq!(
        payload["exit_code"],
        json!(1),
        "a failed destination is a failed run: {payload}"
    );
}
// ── The pause is absolute, on the agent surface too ────────────────────────
//
// The Dec 14 audit found the pause was not: `xpst_post` never asked the live
// guard at all, and the pause itself was consulted behind the posting-window
// check, so a paused deployment published all day. These rows drive the real
// registry, so they pin the tool-level behaviour.

/// A profile whose `config.yaml` says `schedule.posting_paused: true`, with
/// Bluesky enabled and no credential: a post that got past the guard would
/// reach the uploader and report its own auth failure, so "refused" is a real
/// assertion rather than a tautology.
fn paused_profile(name: &str) -> PathBuf {
    let dir = profile(name);
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n\
         \x20 bluesky:\n    enabled: true\n    identifier: xpst-fake.example\n\
         \x20   service: https://pds.example\n\
         schedule:\n  posting_paused: true\n",
    )
    .expect("write config");
    dir
}

/// Run `body` with the clock pinned through `XPST_NOW_MS`, restoring the
/// previous value. The variable is process-wide, so the guard serialises the
/// tests that use it.
fn with_now_ms<T>(now_ms: i64, body: impl FnOnce() -> T) -> T {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = std::env::var("XPST_NOW_MS").ok();
    std::env::set_var("XPST_NOW_MS", now_ms.to_string());
    let result = body();
    match previous {
        Some(value) => std::env::set_var("XPST_NOW_MS", value),
        None => std::env::remove_var("XPST_NOW_MS"),
    }
    result
}

/// Dispatch a tool that is expected to REFUSE, returning its error text.
fn call_err(ctx: &ToolContext, tool: &str, args: &Value) -> String {
    match registry().dispatch(ctx, tool, args) {
        Ok(payload) => panic!("{tool} answered a payload instead of refusing: {payload}"),
        Err(err) => err.to_string(),
    }
}

#[test]
fn a_paused_deployment_refuses_xpst_post_even_with_the_switch() {
    let dir = paused_profile("post_paused");
    let before = std::fs::read_dir(&dir)
        .map(|entries| entries.count())
        .unwrap_or(0);
    let message = with_live_publish_allowed(|| {
        call_err(
            &ctx(&dir),
            "xpst_post",
            &json!({"text": "hello world", "platforms": ["bluesky"]}),
        )
    });
    assert!(
        message.contains("POSTING_PAUSED"),
        "the refusal names its code: {message}"
    );
    assert!(
        message.contains("posting is paused"),
        "the refusal says why: {message}"
    );
    // Nothing was written: no state document, no queue, no ledger.
    for absent in ["state.json", "schedule.json", "rate_limits.json"] {
        assert!(
            !dir.join(absent).exists(),
            "a refused post wrote {absent} into the profile"
        );
    }
    let after = std::fs::read_dir(&dir)
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(before, after, "a refused post added a file to the profile");
}

#[test]
fn a_paused_deployment_refuses_xpst_post_inside_the_window() {
    // The clock is pinned INSIDE 08:00-23:00 local. Before the fix the window
    // check ran first and returned "publish", so the pause was never consulted.
    let dir = paused_profile("post_paused_inside");
    let message = with_live_publish_allowed(|| {
        with_now_ms(1_796_400_000_000, || {
            call_err(
                &ctx(&dir),
                "xpst_post",
                &json!({"text": "hello world", "platforms": ["bluesky"]}),
            )
        })
    });
    assert!(
        message.contains("POSTING_PAUSED"),
        "the refusal names its code: {message}"
    );
    assert!(
        !dir.join("state.json").exists(),
        "a paused post inside the window wrote state.json"
    );
}

#[test]
fn an_unpaused_xpst_post_without_the_switch_refuses() {
    // Gate L: the manual tool is a live surface like every other one.
    let dir = profile("post_no_switch");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n\
         \x20 bluesky:\n    enabled: true\n    identifier: xpst-fake.example\n\
         \x20   service: https://pds.example\n",
    )
    .expect("write config");
    let message = with_live_publish_disallowed(|| {
        call_err(
            &ctx(&dir),
            "xpst_post",
            &json!({"text": "hello world", "platforms": ["bluesky"]}),
        )
    });
    assert!(
        message.contains("LIVE_PUBLISH_DISABLED"),
        "the refusal names its code: {message}"
    );
    assert!(
        message.contains("XPST_ALLOW_LIVE_PUBLISH=1"),
        "the refusal names the switch: {message}"
    );
    assert!(
        !dir.join("state.json").exists(),
        "a refused post wrote state.json"
    );
}

#[test]
fn a_paused_deployment_refuses_xpst_run_even_with_the_switch() {
    let dir = paused_profile("run_paused");
    // The refusal is an ERROR result carrying the handler's document, so an
    // agent that only checks `isError` cannot read a paused run as a cycle.
    let payload = with_live_publish_allowed(|| {
        call_error_document(&ctx(&dir), "xpst_run", &json!({"dry_run": false}))
    });
    assert_eq!(
        payload["error"]["code"],
        json!("POSTING_PAUSED"),
        "{payload}"
    );
    assert_eq!(payload["exit_code"], json!(1), "{payload}");
}

#[test]
fn a_paused_deployment_refuses_xpst_delete_even_with_the_switch() {
    let dir = paused_profile("delete_paused");
    std::fs::write(
        dir.join("state.json"),
        r#"{"version": 2, "posted_videos": {"tiktok:111": {"caption": "one", "posted_to": {"bluesky": {"id": "at://x"}}}}, "health": {"total_processed": 1, "platforms": {}}}"#,
    )
    .expect("seed state");
    let before = std::fs::read_to_string(dir.join("state.json")).expect("state");
    let message = with_live_publish_allowed(|| {
        call_err(
            &ctx(&dir),
            "xpst_delete",
            &json!({"video_id": "tiktok:111"}),
        )
    });
    assert!(
        message.contains("POSTING_PAUSED"),
        "the refusal names its code: {message}"
    );
    let after = std::fs::read_to_string(dir.join("state.json")).expect("state");
    assert_eq!(before, after, "a refused delete rewrote state.json");
}

#[test]
fn an_unpaused_xpst_delete_with_the_switch_and_confirmation_reports_no_credential() {
    let dir = profile("delete_live");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n\
         \x20 bluesky:\n    enabled: true\n    identifier: xpst-fake.example\n\
         \x20   service: https://pds.example\n",
    )
    .expect("write config");
    std::fs::write(
        dir.join("state.json"),
        r#"{"version": 2, "posted_videos": {"tiktok:111": {"caption": "one", "posted_to": {"bluesky": {"id": "at://x"}}}}, "health": {"total_processed": 1, "platforms": {}}}"#,
    )
    .expect("seed state");
    let payload = with_live_publish_allowed(|| {
        call_error_document(
            &ctx(&dir),
            "xpst_delete",
            &json!({"video_id": "tiktok:111", "confirm": true}),
        )
    });
    assert_eq!(payload["ok"], json!(false), "{payload}");
    assert_eq!(payload["unsupported"], json!(["bluesky"]), "{payload}");
    assert_eq!(
        payload["destinations"][0]["code"],
        json!("DELETE_NOT_CONFIGURED"),
        "{payload}"
    );
}

#[test]
fn xpst_delete_dry_run_needs_no_switch_and_contacts_nothing() {
    let dir = profile("delete_dry");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n\
         \x20 bluesky:\n    enabled: true\n    identifier: xpst-fake.example\n\
         \x20   service: https://pds.example\n",
    )
    .expect("write config");
    std::fs::write(
        dir.join("state.json"),
        r#"{"version": 2, "posted_videos": {"tiktok:111": {"caption": "one", "posted_to": {"bluesky": {"id": "at://x"}}}}, "health": {"total_processed": 1, "platforms": {}}}"#,
    )
    .expect("seed state");
    let payload = call(
        &ctx(&dir),
        "xpst_delete",
        json!({"video_id": "tiktok:111", "dry_run": true}),
    );
    assert_eq!(payload["dry_run"], json!(true), "{payload}");
    assert_eq!(payload["network_calls"], json!(false), "{payload}");
    assert_eq!(payload["destinations"][0]["platform"], json!("bluesky"));
}

/// `C-16`: `xpst_post`'s LIVE half is guarded, and the refusal is a REPORTED
/// error so an agent that only checks `isError` cannot mistake it for success.
///
/// The tool used to be exempt from the live-publish guard on the theory that a
/// human had already said "publish this now" — but this is precisely the surface
/// with NO human in the loop, so an agent that decided to "test the pipeline"
/// posted to the operator's real accounts.
///
/// `with_live_publish_disallowed` takes the same process-wide lock the tests that
/// SET the switch take. A function-local lock here would not serialise against
/// them, and a sibling holding the switch on makes this test publish for real —
/// measured on CI, where it reached the uploader and answered
/// `X_POST_TEXT_ERROR` instead of the guard's refusal.
#[test]
fn post_live_half_is_refused_without_the_switch() {
    let dir = profile("post_guard");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: true\n\
         \x20   auth_mode: cookies\n    cookies_file: PROFILE/credentials/x_cookies.json\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n",
    )
    .expect("seed config");

    let error = with_live_publish_disallowed(|| {
        registry()
            .dispatch(
                &ctx(&dir),
                "xpst_post",
                &json!({"text": "hello world", "platforms": ["x"]}),
            )
            .expect_err("a live post must be refused without the switch")
    });
    let rendered = error.to_string();
    assert!(
        rendered.contains("LIVE_PUBLISH_DISABLED"),
        "the refusal names its code: {rendered}"
    );
    assert!(
        rendered.contains("XPST_ALLOW_LIVE_PUBLISH=1"),
        "the refusal names the switch: {rendered}"
    );
    assert!(
        rendered.contains("--dry-run"),
        "the refusal names the dry run: {rendered}"
    );

    // Nothing was written: no state, no queue, no limits ledger.
    for absent in ["state.json", "schedule.json", "rate_limits.json"] {
        assert!(
            !dir.join(absent).exists(),
            "a refused live post wrote {absent} into the profile"
        );
    }
}

/// The dry-run half of `xpst_post` needs no switch, because it writes nothing.
#[test]
fn post_dry_run_half_needs_no_switch() {
    let dir = profile("post_guard_dry");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: true\n\
         \x20   auth_mode: cookies\n    cookies_file: PROFILE/credentials/x_cookies.json\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n",
    )
    .expect("seed config");

    let payload = with_live_publish_disallowed(|| {
        registry()
            .dispatch(
                &ctx(&dir),
                "xpst_post",
                &json!({"dry_run": true, "text": "hello world"}),
            )
            .expect("a dry run is always allowed")
    });
    assert_eq!(payload["dry_run"], json!(true));
    assert!(
        payload.get("error").is_none()
            || payload["error"]["code"] != json!("LIVE_PUBLISH_DISABLED"),
        "the guard must not fire on a dry run: {payload}"
    );
}
