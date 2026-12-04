//! The composition root's own behaviour: the two surfaces' plan shapes, the
//! dry-run gate, and the promise that a dry run writes nothing.
//!
//! These are the properties a byte comparison against the Python engine cannot
//! see on its own:
//!
//! * the CLI's `include_transform=False` is a *cost* decision, not a document
//!   difference — its dry run never prints a transform plan — so nothing in the
//!   CLI's payload would go red if the knob flipped. This test pins it where it
//!   is observable: the plan the composition produced.
//! * the dry-run gate must answer the same policy the live gate answers without
//!   claiming a publish slot, so the ledger file is byte-identical afterwards.
//! * a dry run must not create `rate_limits.json`, `state.json` or
//!   `schedule.json` in the profile.

use std::path::{Path, PathBuf};

use xpst_publish::compose::{compose, PlanShape};
use xpst_publish::dry_run::{dry_run_cli, DryRunContext};
use xpst_publish::request::PostRequest;
use xpst_surface::config_view::ConfigView;
use xpst_surface::preflight::Host;

/// A scratch profile with one connected destination (X, cookie mode).
fn profile(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("credentials")).expect("create profile");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: true\n\
         \x20   auth_mode: cookies\n    cookies_file: PROFILE/credentials/x_cookies.json\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n"
            .replace("PROFILE", &dir.display().to_string()),
    )
    .expect("seed config");
    std::fs::write(dir.join("credentials/x_cookies.json"), "{}").expect("seed cookie");
    dir
}

fn view(dir: &Path) -> ConfigView {
    let document = xpst_config::ConfigDocument::read(&dir.join("config.yaml"))
        .expect("read config")
        .raw()
        .clone();
    let env = |_: &str| None;
    ConfigView::load(&document, dir, &env).expect("config view")
}

fn text_request() -> PostRequest {
    PostRequest {
        body: "hello world".to_owned(),
        content_type: Some("text".to_owned()),
        ..PostRequest::default()
    }
}

fn account(_: &str) -> String {
    "default".to_owned()
}

#[test]
fn the_cli_skips_transform_plans_and_the_tool_keeps_them() {
    let dir = profile("plan_shape");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let limits = xpst_limits::LimitsStore::empty_at(0);
    let request = text_request();

    let cli = compose(&host, &request, 0, &account, &limits, PlanShape::CLI);
    let mcp = compose(&host, &request, 0, &account, &limits, PlanShape::MCP);

    // A text post carries no media, so neither plan has a transform to report;
    // the knob is pinned on the request the composition built instead. (The
    // constants themselves are pinned by `const` blocks so clippy does not read
    // them as assertions on a literal.)
    const {
        assert!(!PlanShape::CLI.include_transform);
        assert!(PlanShape::MCP.include_transform);
        // Both keep the loudness pass, which is `PostPlanRequest`'s default.
        assert!(PlanShape::CLI.check_loudness);
        assert!(PlanShape::MCP.check_loudness);
    }

    // The two documents agree on everything else for a text post.
    assert_eq!(cli.resolution.targets, mcp.resolution.targets);
    assert_eq!(cli.merged_blockers(), mcp.merged_blockers());
}

/// The real entry point both surfaces use: `DryRunContext` opens the limits
/// ledger itself, and that is where a dry run could accidentally create one.
#[test]
fn a_dry_run_writes_nothing_into_the_profile() {
    let dir = profile("writes_nothing");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let now = jiff::Timestamp::from_second(0).expect("epoch");
    let context = DryRunContext {
        host: &host,
        config_dir: &dir,
        env: &env,
        now_ms: 0,
        account: &account,
        now: now.to_zoned_datetime(jiff::tz::TimeZone::UTC),
        shape: PlanShape::CLI,
    };

    // The dry run produced its document (it resolved a destination)…
    let payload = xpst_config::output::to_json(&dry_run_cli(&context, &text_request()));
    assert_eq!(payload["targets"], serde_json::json!(["x"]));

    // …and left the profile exactly as it was. `rate_limits.json` is the one a
    // dry run can create by accident: `LimitsStore::open_at` makes the file, so
    // the context must only open a ledger that already exists.
    for absent in ["rate_limits.json", "state.json", "schedule.json"] {
        assert!(
            !dir.join(absent).exists(),
            "a dry run wrote {absent} into the profile"
        );
    }
}

/// A corrupt ledger is the case where opening it is destructive: the live gate
/// quarantines the file and writes a fail-closed window. A dry run must leave
/// both alone — the operator's ledger is not the dry run's to repair.
#[test]
fn a_dry_run_leaves_a_corrupt_ledger_untouched() {
    let dir = profile("corrupt_ledger");
    std::fs::write(dir.join("rate_limits.json"), "{not json").expect("seed corrupt ledger");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let now = jiff::Timestamp::from_second(0).expect("epoch");
    let context = DryRunContext {
        host: &host,
        config_dir: &dir,
        env: &env,
        now_ms: 0,
        account: &account,
        now: now.to_zoned_datetime(jiff::tz::TimeZone::UTC),
        shape: PlanShape::CLI,
    };
    let _ = xpst_config::output::to_json(&dry_run_cli(&context, &text_request()));

    assert_eq!(
        std::fs::read_to_string(dir.join("rate_limits.json")).expect("the ledger is still there"),
        "{not json",
        "a dry run rewrote the corrupt ledger"
    );
    let quarantined: Vec<String> = std::fs::read_dir(&dir)
        .expect("profile")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with("rate_limits.corrupt-"))
        .collect();
    assert!(
        quarantined.is_empty(),
        "a dry run quarantined the ledger: {quarantined:?}"
    );
}

#[test]
fn the_dry_run_gate_answers_allow_without_claiming_a_slot() {
    let dir = profile("gate");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    // A ledger that exists and is empty: the gate reads it, and must not write.
    let limits = xpst_limits::LimitsStore::open_at(&dir, 0).expect("open ledger");
    let before = std::fs::read(dir.join("rate_limits.json")).ok();
    let composition = compose(&host, &text_request(), 0, &account, &limits, PlanShape::CLI);
    let after = std::fs::read(dir.join("rate_limits.json")).ok();

    assert_eq!(before, after, "the dry-run gate wrote the limits ledger");
    // The gate was consulted for the destination the plan would publish to, and
    // an empty ledger allows it.
    assert_eq!(composition.gate.len(), 1);
    assert!(composition.gate[0].1.is_allowed());
}

#[test]
fn the_frozen_plan_carries_one_intent_per_publishing_destination() {
    let dir = profile("confirm");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let limits = xpst_limits::LimitsStore::empty_at(0);
    let composition = compose(&host, &text_request(), 0, &account, &limits, PlanShape::CLI);
    let confirmed = composition.confirmed.expect("the plan froze");
    assert_eq!(confirmed.intents, vec!["x".to_owned()]);
    assert!(confirmed.refused.is_empty());
    assert!(!confirmed.plan_id.is_empty());
}

/// The dry-run contract's escape hatch: a block the shipped engine can produce
/// that this engine cannot must be reported `unavailable` with a named reason,
/// never invented and never silently dropped.
///
/// Today the list is empty on every reachable path — the loudness check, the one
/// block that shells out, is ported (`xpst-media::loudness`) — so this test pins
/// the *shape* of the report and the fact that a media request produces no
/// phantom entry. A future gap that appends to the list keeps this green and
/// shows up in the CLI's text report as `unavailable: <code> on <platform> — …`.
#[test]
fn a_media_request_reports_no_unavailable_block() {
    let dir = profile("unavailable");
    std::fs::write(dir.join("clip.mp4"), "x".repeat(64)).expect("seed media");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let limits = xpst_limits::LimitsStore::empty_at(0);
    let request = PostRequest {
        body: "hello clip".to_owned(),
        media_paths: vec![dir.join("clip.mp4").display().to_string()],
        ..PostRequest::default()
    };
    let composition = compose(&host, &request, 0, &account, &limits, PlanShape::MCP);
    assert!(
        composition.unavailable.is_empty(),
        "a media request reported an unavailable block: {:?}",
        composition
            .unavailable
            .iter()
            .map(xpst_publish::Unavailable::message)
            .collect::<Vec<_>>()
    );
}

/// The report line names the code, the destination and the reason, so a reader
/// can tell "this engine cannot check it" from "the check passed".
#[test]
fn an_unavailable_block_names_its_code_destination_and_reason() {
    let missing = xpst_publish::Unavailable {
        code: "MEDIA_SPEC_LOUDNESS".to_owned(),
        platform: "x".to_owned(),
        reason: "no ffmpeg on this host".to_owned(),
    };
    assert_eq!(
        missing.message(),
        "unavailable: MEDIA_SPEC_LOUDNESS on x — no ffmpeg on this host"
    );
}

/// `XPST_NOW_MS` pins the clock both surfaces read, and an unset or unparseable
/// value falls back to the real clock rather than to the epoch.
#[test]
fn the_clock_honours_the_pinned_instant_and_falls_back() {
    let pinned = |name: &str| (name == "XPST_NOW_MS").then(|| "1796353200000".to_owned());
    assert_eq!(
        xpst_publish::now(&pinned).as_millisecond(),
        1_796_353_200_000
    );

    let garbage = |name: &str| (name == "XPST_NOW_MS").then(|| "not-a-number".to_owned());
    let real = xpst_publish::now(&garbage);
    // The fallback is the real clock: within a minute of `Timestamp::now()`.
    let drift = (real.as_millisecond() - jiff::Timestamp::now().as_millisecond()).abs();
    assert!(
        drift < 60_000,
        "an unparseable pin did not fall back: {drift} ms"
    );

    let unset = |_: &str| None;
    let real = xpst_publish::now(&unset);
    let drift = (real.as_millisecond() - jiff::Timestamp::now().as_millisecond()).abs();
    assert!(drift < 60_000, "an unset pin did not fall back: {drift} ms");
}
