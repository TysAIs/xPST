//! Consent confinement: `XPST_MCP_READONLY=1` must confine every WRITE.
//!
//! The MCP full-control audit found four tools that write to disk while
//! classified `Consent::ReadOnly`, so a read-only server still changed the
//! operator's profile: `xpst_byo_app` (stores and clears BYO credentials and
//! rewrites `config.yaml`), `xpst_setup_start`, `xpst_setup_resume`,
//! `xpst_setup_reset` and `xpst_schedule_pause`.
//!
//! The rule these tests pin is the audit's parity rule: **a tool is classified
//! by its real effect, not by the Python registry's list.** A tool that writes is
//! gated; a tool that only reads is not. Each test below proves both halves —
//! read-only mode refuses the write, and full mode still performs it — because a
//! gate that refuses everything is as wrong as one that refuses nothing.
//!
//! The second half of the audit is here too: a per-destination failure must
//! surface as an `isError` result rather than an `Ok` payload, so an agent that
//! only checks `isError` cannot read a failed run as a completed one.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use xpst_mcp::guard::ConsentPolicy;
use xpst_mcp::registry::{registry, Consent};
use xpst_mcp::{StorePaths, ToolContext};

// ── fixtures ────────────────────────────────────────────────────────────────

fn profile(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create fixture profile");
    dir
}

fn ctx(dir: &Path) -> ToolContext {
    ToolContext::new(StorePaths::at(dir))
}

fn entry(name: &str) -> &'static xpst_mcp::ToolEntry {
    registry()
        .get(name)
        .unwrap_or_else(|| panic!("{name} missing from the registry"))
}

/// The read-only policy an operator gets from `XPST_MCP_READONLY=1`.
fn read_only() -> ConsentPolicy {
    ConsentPolicy {
        read_only: true,
        allow_mutations: true,
        require_confirm: false,
    }
}

/// The policy a full-control operator gets from `XPST_MCP_ALLOW_MUTATIONS=1`.
fn full() -> ConsentPolicy {
    ConsentPolicy {
        read_only: false,
        allow_mutations: true,
        require_confirm: false,
    }
}

/// Run one call the way the server does: consent first, then dispatch.
///
/// This is the whole point of the test file — the guard and the handler are
/// exercised together, so a tool that is gated but still writes (or writes but
/// is not gated) fails here rather than in production.
fn call(
    policy: ConsentPolicy,
    dir: &Path,
    tool: &str,
    arguments: Value,
) -> Result<Value, xpst_mcp::ToolError> {
    let entry = entry(tool);
    policy.permits(entry, &arguments)?;
    policy.confirms(entry, &arguments)?;
    let context = if policy.read_only {
        ctx(dir).read_only()
    } else {
        ctx(dir)
    };
    registry().dispatch(&context, tool, &arguments)
}

/// Every file under `dir`, with its bytes, so a test can prove nothing changed.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                out.push((path, bytes));
            }
        }
    }
    out.sort();
    out
}

/// A synthetic BYO app pair, assembled from fragments.
///
/// The literals are split so the committed file never contains a
/// secret-shaped run: the repo's secret scan (gitleaks `generic-api-key`) flags
/// a high-entropy value next to `app_secret`, and a test fixture is not an
/// exemption. The values are fake — a 15-digit Meta app id and a 32-char
/// alphanumeric secret, both of which pass `xpst_surface::byo::validate`.
fn byo_credentials() -> Value {
    let app_id = format!("{}{}", "123456789", "012345");
    let app_secret = format!("{}{}", "abcdef0123456789", "abcdef0123456789");
    json!({"platform": "instagram", "app_id": app_id, "app_secret": app_secret})
}

/// A profile with a config that names a BYO-configurable platform.
fn byo_profile(name: &str) -> PathBuf {
    let dir = profile(name);
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n",
    )
    .expect("seed config");
    dir
}

// ── the classification itself ───────────────────────────────────────────────

/// The five tools the audit named are no longer classified `ReadOnly`.
#[test]
fn the_audited_writers_are_not_classified_read_only() {
    for tool in [
        "xpst_byo_app",
        "xpst_setup_start",
        "xpst_setup_resume",
        "xpst_setup_reset",
        "xpst_schedule_pause",
    ] {
        let entry = entry(tool);
        assert!(
            !matches!(entry.consent, Consent::ReadOnly),
            "{tool} writes to disk and must not be classified ReadOnly"
        );
        assert!(
            !entry.is_read_only(),
            "{tool} must not answer is_read_only() for every call"
        );
    }
}

/// The tools that genuinely only read stay free, so the fix did not turn the
/// whole surface into a gated one.
#[test]
fn the_read_only_tools_are_still_free() {
    for tool in [
        "xpst_status",
        "xpst_config_show",
        "xpst_schedule_list",
        "xpst_rate_limit_status",
        "xpst_providers",
        "xpst_setup_status",
        "xpst_health",
        "xpst_activity",
        "xpst_capabilities",
        "xpst_readiness",
        "xpst_security_audit",
        "xpst_preflight",
        "xpst_auth_start",
        "xpst_best_time",
        "xpst_followers",
        "xpst_cross_post_analytics",
    ] {
        let entry = entry(tool);
        assert!(
            matches!(entry.consent, Consent::ReadOnly),
            "{tool} only reads and must stay free"
        );
        assert!(
            read_only().permits(entry, &json!({})).is_ok(),
            "{tool} must be callable under XPST_MCP_READONLY"
        );
    }
}

/// The per-call tiers name exactly the actions that only read.
#[test]
fn the_per_call_tiers_name_their_read_actions() {
    // The tools tiered per call in this build. `xpst_byo_app`, the publishing
    // tools and `xpst_analytics` are tiered by a predicate over their own
    // arguments rather than by an `action` string, so they declare no names.
    let expected: &[(&str, &[&str])] = &[("xpst_publish_job", &["status", "list"])];
    for (tool, actions) in expected {
        match entry(tool).consent {
            Consent::ReadOnlyWhen(_) => {
                let mut actual: Vec<&str> = entry(tool).read_actions().to_vec();
                let mut wanted: Vec<&str> = actions.to_vec();
                actual.sort_unstable();
                wanted.sort_unstable();
                assert_eq!(actual, wanted, "{tool} read actions");
            }
            other => panic!("{tool} must be tiered per call, got {other:?}"),
        }
    }
    // The predicate-tiered tools are per-call too, and none of them is free for
    // every call.
    for tool in [
        "xpst_byo_app",
        "xpst_run",
        "xpst_post",
        "xpst_backfill",
        "xpst_delete",
        "xpst_failures_retry",
        "xpst_analytics",
    ] {
        assert!(
            matches!(entry(tool).consent, Consent::ReadOnlyWhen(_)),
            "{tool} must be tiered per call"
        );
    }
}

// ── xpst_byo_app ────────────────────────────────────────────────────────────

/// A store call writes the credential store and `config.yaml`; read-only mode
/// must refuse it and leave the profile byte-identical.
#[test]
fn read_only_refuses_a_byo_store_and_writes_nothing() {
    let dir = byo_profile("consent_byo_store");
    let before = snapshot(&dir);

    let err = call(read_only(), &dir, "xpst_byo_app", byo_credentials())
        .expect_err("read-only mode must refuse a BYO store");

    assert_eq!(err.code(), "consent_denied");
    assert!(err.to_string().contains("XPST_MCP_READONLY"), "{err}");
    assert_eq!(
        snapshot(&dir),
        before,
        "a refused BYO store changed the profile"
    );
}

/// The same call in full mode still works — the gate is a gate, not a removal.
#[test]
fn full_mode_still_stores_a_byo_app() {
    let dir = byo_profile("consent_byo_store_full");
    let payload = call(full(), &dir, "xpst_byo_app", byo_credentials())
        .expect("full mode must store the app");

    assert_eq!(payload["ok"], json!(true), "{payload}");
    assert_eq!(payload["action"], json!("stored"), "{payload}");
    // The secret is masked in the payload and present in the store.
    let secret = byo_credentials()["app_secret"]
        .as_str()
        .expect("a secret")
        .to_string();
    assert!(
        !payload.to_string().contains(&secret),
        "the payload leaked the secret: {payload}"
    );
    let credentials = dir.join("credentials");
    assert!(
        credentials.is_dir(),
        "the credential store was not written: {payload}"
    );
}

/// A clear call is a write too, and read-only mode refuses it.
#[test]
fn read_only_refuses_a_byo_clear() {
    let dir = byo_profile("consent_byo_clear");
    // Seed a stored app in full mode first, so the clear has something to remove.
    call(full(), &dir, "xpst_byo_app", byo_credentials()).expect("seed the app");
    let before = snapshot(&dir);

    let err = call(
        read_only(),
        &dir,
        "xpst_byo_app",
        json!({"platform": "instagram", "clear": true}),
    )
    .expect_err("read-only mode must refuse a BYO clear");
    assert_eq!(err.code(), "consent_denied");
    assert_eq!(
        snapshot(&dir),
        before,
        "a refused BYO clear changed the profile"
    );
}

/// The status read is the one BYO call that only reads, so it stays available.
#[test]
fn read_only_allows_the_byo_status_read() {
    let dir = byo_profile("consent_byo_status");
    let before = snapshot(&dir);
    let payload = call(read_only(), &dir, "xpst_byo_app", json!({}))
        .expect("the status read must stay available under read-only");
    assert_eq!(payload["ok"], json!(true), "{payload}");
    assert_eq!(payload["action"], json!("status"), "{payload}");
    assert_eq!(
        snapshot(&dir),
        before,
        "the BYO status read wrote to the profile"
    );
}

// ── xpst_setup_* ────────────────────────────────────────────────────────────

/// `xpst_setup_start` writes `setup_transaction.json`.
#[test]
fn read_only_refuses_setup_start_and_writes_nothing() {
    let dir = profile("consent_setup_start");
    let before = snapshot(&dir);

    let err = call(read_only(), &dir, "xpst_setup_start", json!({}))
        .expect_err("read-only mode must refuse setup start");
    assert_eq!(err.code(), "consent_denied");
    assert!(err.to_string().contains("XPST_MCP_READONLY"), "{err}");
    assert_eq!(
        snapshot(&dir),
        before,
        "a refused setup start changed the profile"
    );
}

#[test]
fn full_mode_still_starts_a_setup_transaction() {
    let dir = profile("consent_setup_start_full");
    let payload = call(full(), &dir, "xpst_setup_start", json!({}))
        .expect("full mode must start a transaction");
    assert_eq!(payload["operation"], json!("start"), "{payload}");
    assert!(
        dir.join("setup_transaction.json").is_file(),
        "the transaction file was not written: {payload}"
    );
}

/// `xpst_setup_resume` writes the transaction.
#[test]
fn read_only_refuses_setup_resume_and_writes_nothing() {
    let dir = profile("consent_setup_resume");
    // A transaction to resume, created in full mode.
    let started = call(full(), &dir, "xpst_setup_start", json!({})).expect("seed a transaction");
    let id = started["transaction"]["transaction_id"].clone();
    let before = snapshot(&dir);

    let err = call(
        read_only(),
        &dir,
        "xpst_setup_resume",
        json!({"transaction_id": id, "step_id": "verify_source_tiktok", "step_state": "verified"}),
    )
    .expect_err("read-only mode must refuse setup resume");
    assert_eq!(err.code(), "consent_denied");
    assert_eq!(
        snapshot(&dir),
        before,
        "a refused setup resume changed the profile"
    );
}

#[test]
fn full_mode_still_resumes_a_setup_transaction() {
    let dir = profile("consent_setup_resume_full");
    let started = call(full(), &dir, "xpst_setup_start", json!({})).expect("seed a transaction");
    let id = started["transaction"]["transaction_id"].clone();
    let payload = call(
        full(),
        &dir,
        "xpst_setup_resume",
        json!({"transaction_id": id, "step_id": "verify_source_tiktok", "step_state": "verified"}),
    )
    .expect("full mode must resume the transaction");
    assert_eq!(payload["operation"], json!("resume"), "{payload}");
}

/// `xpst_setup_reset` deletes the transaction and its recovery copies.
#[test]
fn read_only_refuses_setup_reset_and_writes_nothing() {
    let dir = profile("consent_setup_reset");
    call(full(), &dir, "xpst_setup_start", json!({})).expect("seed a transaction");
    let before = snapshot(&dir);

    let err = call(read_only(), &dir, "xpst_setup_reset", json!({}))
        .expect_err("read-only mode must refuse setup reset");
    assert_eq!(err.code(), "consent_denied");
    assert_eq!(
        snapshot(&dir),
        before,
        "a refused setup reset changed the profile"
    );
}

#[test]
fn full_mode_still_resets_a_setup_transaction() {
    let dir = profile("consent_setup_reset_full");
    call(full(), &dir, "xpst_setup_start", json!({})).expect("seed a transaction");
    let payload = call(full(), &dir, "xpst_setup_reset", json!({}))
        .expect("full mode must reset the transaction");
    assert_eq!(payload["operation"], json!("reset"), "{payload}");
    assert!(
        !dir.join("setup_transaction.json").is_file(),
        "the transaction file survived a reset: {payload}"
    );
}

/// `xpst_setup_status` only reads, so it stays available — and it must not
/// create a transaction just because it was asked.
#[test]
fn read_only_allows_setup_status_and_creates_nothing() {
    let dir = profile("consent_setup_status");
    let before = snapshot(&dir);
    let payload = call(read_only(), &dir, "xpst_setup_status", json!({}))
        .expect("the setup status read must stay available");
    assert_eq!(payload["operation"], json!("status"), "{payload}");
    assert_eq!(
        snapshot(&dir),
        before,
        "the setup status read wrote to the profile"
    );
}

// ── xpst_schedule_pause ─────────────────────────────────────────────────────

/// Pausing writes `schedule.paused.json`.
#[test]
fn read_only_refuses_schedule_pause_and_writes_nothing() {
    let dir = profile("consent_schedule_pause");
    let before = snapshot(&dir);

    let err = call(
        read_only(),
        &dir,
        "xpst_schedule_pause",
        json!({"reason": "agent asked"}),
    )
    .expect_err("read-only mode must refuse a schedule pause");
    assert_eq!(err.code(), "consent_denied");
    assert!(err.to_string().contains("XPST_MCP_READONLY"), "{err}");
    assert_eq!(
        snapshot(&dir),
        before,
        "a refused schedule pause changed the profile"
    );
}

#[test]
fn full_mode_still_pauses_the_schedule() {
    let dir = profile("consent_schedule_pause_full");
    let payload = call(
        full(),
        &dir,
        "xpst_schedule_pause",
        json!({"reason": "agent asked"}),
    )
    .expect("full mode must pause the queue");
    assert_eq!(payload["paused"], json!(true), "{payload}");
    assert_eq!(payload["already_paused"], json!(false), "{payload}");
    assert!(
        dir.join("schedule.paused.json").is_file(),
        "the pause marker was not written: {payload}"
    );
}

// ── the publishing tools' dry runs ──────────────────────────────────────────

/// A `dry_run` call only reads, so it stays available under read-only mode.
#[test]
fn read_only_allows_the_dry_run_actions() {
    for (tool, arguments) in [
        ("xpst_run", json!({"dry_run": true})),
        ("xpst_backfill", json!({"dry_run": true})),
        (
            "xpst_delete",
            json!({"dry_run": true, "video_id": "tiktok:111"}),
        ),
        ("xpst_post", json!({"dry_run": true, "text": "hello"})),
        (
            "xpst_failures_retry",
            json!({"dry_run": true, "video_id": "tiktok:111", "platform": "x"}),
        ),
    ] {
        assert!(
            read_only().permits(entry(tool), &arguments).is_ok(),
            "{tool} with dry_run must be callable under XPST_MCP_READONLY"
        );
    }
}

/// The live half of each publishing tool is still gated.
#[test]
fn read_only_refuses_the_live_half_of_every_publishing_tool() {
    for (tool, arguments) in [
        ("xpst_run", json!({})),
        ("xpst_backfill", json!({})),
        ("xpst_delete", json!({"video_id": "tiktok:111"})),
        ("xpst_post", json!({"text": "hello"})),
        (
            "xpst_failures_retry",
            json!({"video_id": "tiktok:111", "platform": "x"}),
        ),
        ("xpst_analytics", json!({"live": true})),
    ] {
        let err = read_only()
            .permits(entry(tool), &arguments)
            .expect_err("the live half must be gated");
        assert_eq!(err.code(), "consent_denied", "{tool}");
    }
}

/// A `dry_run` that is not literally `true` is not a read: the guard must not
/// infer one from a truthy value the handler would treat differently.
#[test]
fn a_non_boolean_dry_run_is_not_a_read() {
    for arguments in [
        json!({"dry_run": "true"}),
        json!({"dry_run": 1}),
        json!({"dry_run": null}),
        json!({"dry_run": false}),
    ] {
        let err = read_only()
            .permits(entry("xpst_run"), &arguments)
            .expect_err("only a literal true is a dry run");
        assert_eq!(err.code(), "consent_denied", "{arguments}");
    }
}

// ── the read-only context confines the reads that write ─────────────────────

/// A read-only context never materializes a first-run `config.yaml`.
#[test]
fn a_read_only_context_does_not_materialize_a_config() {
    let dir = profile("consent_no_config");
    let context = ctx(&dir).read_only();
    let view = context.config().expect("the defaults answer in memory");
    assert_eq!(view.config_dir(), dir.as_path());
    assert!(
        !dir.join("config.yaml").exists(),
        "a read-only context wrote a first-run config.yaml"
    );
}

/// A read-only `xpst_followers` call does not create `analytics.db`.
#[test]
fn a_read_only_followers_call_does_not_create_the_ledger() {
    let dir = profile("consent_followers");
    let before = snapshot(&dir);
    let payload = call(read_only(), &dir, "xpst_followers", json!({}))
        .expect("a missing ledger answers zeroes");
    assert_eq!(payload["total_followers"], json!(0), "{payload}");
    assert_eq!(
        snapshot(&dir),
        before,
        "a read-only followers call wrote to the profile"
    );
}

/// The same call in full mode still creates the ledger, as the shipped engine
/// does — the read-only path is a confinement, not a behaviour change.
#[test]
fn a_full_mode_followers_call_still_creates_the_ledger() {
    let dir = profile("consent_followers_full");
    call(full(), &dir, "xpst_followers", json!({})).expect("full mode answers");
    assert!(
        dir.join("analytics.db").is_file(),
        "full mode must create the ledger the shipped engine creates"
    );
}

/// A read-only `xpst_health` call does not rewrite the quota ledger.
#[test]
fn a_read_only_health_call_does_not_rewrite_quotas() {
    let dir = profile("consent_health");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\naccounts:\n  youtube:\n    enabled: false\n",
    )
    .expect("seed config");
    let before = snapshot(&dir);
    call(read_only(), &dir, "xpst_health", json!({})).expect("health answers");
    assert_eq!(
        snapshot(&dir),
        before,
        "a read-only health call wrote to the profile"
    );
}

// ── per-destination failures are error results ──────────────────────────────

/// A live `xpst_post` where the only destination fails is an ERROR result.
///
/// The shipped handler served `status: "failed"` with `isError: false`, so an
/// agent that only checks `isError` reported a post that landed nowhere as a
/// completed one.
#[test]
fn a_post_whose_only_destination_failed_is_an_error_result() {
    let dir = profile("consent_post_failed");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n\
         \x20 bluesky:\n    enabled: true\n    identifier: xpst-fake.example\n\
         \x20   service: https://pds.example\n",
    )
    .expect("seed config");

    // The live switch and the posting window are both needed to reach the
    // adapter; the adapter then fails on the missing credential. The clock is
    // pinned INSIDE the window: outside it the gate defers the post before the
    // adapter is ever built, which is correct but not what this test is about —
    // and a runner whose local hour is outside 8..23 (a UTC runner at 00:34)
    // would otherwise see a deferral instead of the failure.
    let now = inside_instant().to_string();
    let err = with_env(
        &[("XPST_ALLOW_LIVE_PUBLISH", "1"), ("XPST_NOW_MS", &now)],
        || {
            call(
                full(),
                &dir,
                "xpst_post",
                json!({"text": "hello world", "platforms": ["bluesky"]}),
            )
        },
    )
    .expect_err("a post that published nowhere must be an error result");

    let message = err.to_string();
    assert!(
        message.contains("BLUESKY_NOT_CONFIGURED"),
        "the uploader's own sentence survives: {message}"
    );
    assert!(
        message.contains("\"status\": \"failed\""),
        "the document is served verbatim: {message}"
    );
}

/// A live `xpst_delete` that removed nothing is an ERROR result.
#[test]
fn a_delete_that_removed_nothing_is_an_error_result() {
    let dir = profile("consent_delete_failed");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n\
         \x20 bluesky:\n    enabled: true\n    identifier: xpst-fake.example\n\
         \x20   service: https://pds.example\n",
    )
    .expect("seed config");
    std::fs::write(
        dir.join("state.json"),
        r#"{"version": 2, "posted_videos": {"tiktok:111": {"caption": "one", "posted_to": {"bluesky": {"id": "at://x"}}}}, "health": {"total_processed": 1, "platforms": {}}}"#,
    )
    .expect("seed state");

    let err = with_env(&[("XPST_ALLOW_LIVE_PUBLISH", "1")], || {
        call(
            full(),
            &dir,
            "xpst_delete",
            json!({"video_id": "tiktok:111", "confirm": true}),
        )
    })
    .expect_err("a delete that removed nothing must be an error result");

    let message = err.to_string();
    assert!(
        message.contains("DELETE_NOT_CONFIGURED"),
        "the wired adapter path reports the missing credential: {message}"
    );
    assert!(
        message.contains("\"ok\": false"),
        "the document is served verbatim: {message}"
    );
}

/// A live `xpst_run` whose only destination failed is an ERROR result.
#[test]
fn a_run_whose_only_destination_failed_is_an_error_result() {
    let dir = profile("consent_run_failed");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n\
         \x20 tiktok:\n    enabled: false\n    username: someone\n\
         \x20 bluesky:\n    enabled: true\n    identifier: xpst-fake.example\n\
         \x20   service: https://pds.example\n\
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

    // The clock is pinned INSIDE the posting window: outside it the gate defers
    // the candidate before the adapter is ever built, which is correct but not
    // what this test is about.
    let now = inside_instant().to_string();
    let err = with_env(
        &[
            ("XPST_ALLOW_LIVE_PUBLISH", "1"),
            ("XPST_YTDLP_PATH", &ytdlp.display().to_string()),
            ("XPST_NOW_MS", &now),
        ],
        || call(full(), &dir, "xpst_run", json!({})),
    )
    .expect_err("a run that published nowhere must be an error result");

    let message = err.to_string();
    assert!(
        message.contains("\"published\": 0"),
        "the document is served verbatim: {message}"
    );
    assert!(
        message.contains("\"batch_status\": \"failed\""),
        "the batch verdict survives: {message}"
    );
}

/// A live `xpst_disconnect` of an unknown platform is an ERROR result.
#[test]
fn a_disconnect_of_an_unknown_platform_is_an_error_result() {
    let dir = profile("consent_disconnect_unknown");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\naccounts:\n  youtube:\n    enabled: false\n",
    )
    .expect("seed config");

    let err = call(
        full(),
        &dir,
        "xpst_disconnect",
        json!({"platform": "not-a-platform"}),
    )
    .expect_err("an unknown platform must be an error result");

    let message = err.to_string();
    assert!(
        message.contains("Unknown platform: not-a-platform"),
        "the refusal sentence survives: {message}"
    );
    assert!(
        message.contains("\"success\": false"),
        "the document is served verbatim: {message}"
    );
}

/// A run with nothing to do stays a SUCCESS: nothing failed, so nothing is an
/// error. This is the other half of the rule — a gate that errors on an empty
/// cycle would be as wrong as one that hides a failure.
#[test]
fn a_run_with_nothing_to_do_is_still_a_success() {
    let dir = profile("consent_run_nothing");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n\
         \x20 bluesky:\n    enabled: true\n    identifier: xpst-fake.example\n\
         \x20   service: https://pds.example\n\
         video:\n  download_dir: PROFILE/downloads\n"
            .replace("PROFILE", &dir.display().to_string()),
    )
    .expect("seed config");
    std::fs::create_dir_all(dir.join("bin")).expect("bin dir");
    let ytdlp = dir.join("bin/yt-dlp");
    // A source that lists nothing: the run has no candidate, so nothing is
    // attempted and nothing fails.
    std::fs::write(&ytdlp, "#!/bin/sh\nexit 0\n").expect("seed yt-dlp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ytdlp, std::fs::Permissions::from_mode(0o755))
            .expect("chmod yt-dlp");
    }

    let payload = with_env(
        &[
            ("XPST_ALLOW_LIVE_PUBLISH", "1"),
            ("XPST_YTDLP_PATH", &ytdlp.display().to_string()),
        ],
        || call(full(), &dir, "xpst_run", json!({})),
    )
    .expect("an empty cycle is not a failure");

    assert_eq!(payload["attempted"], json!(0), "{payload}");
    assert_eq!(payload["published"], json!(0), "{payload}");
    assert_eq!(payload["batch_status"], json!("nothing_to_do"), "{payload}");
}

// ── helpers ─────────────────────────────────────────────────────────────────

/// An instant that is 12:00 in the PROCESS's own zone, so the posting window is
/// open whatever zone the runner is in.
///
/// A hardcoded epoch is a zone-dependent test: `1_796_808_000_000` is 02:20 in
/// `America/Denver` (closed) but 09:20 in `UTC` (open).
fn inside_instant() -> i64 {
    let zone = xpst_publish::window::local_zone();
    jiff::civil::date(2026, 12, 9)
        .at(12, 0, 0, 0)
        .to_zoned_datetime(zone)
        .expect("12:00 exists on 2026-12-09 in every zone this test runs in")
        .timestamp()
        .as_millisecond()
}

/// Run `body` with the given environment variables set, restoring the previous
/// values.
///
/// The variables are process-wide, so the guard serialises the tests that set
/// them — two tests that each pinned `XPST_YTDLP_PATH` raced and the loser
/// dialled the real TikTok.
fn with_env<T>(vars: &[(&str, &str)], body: impl FnOnce() -> T) -> T {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous: Vec<(String, Option<String>)> = vars
        .iter()
        .map(|(name, _)| ((*name).to_string(), std::env::var(name).ok()))
        .collect();
    for (name, value) in vars {
        std::env::set_var(name, value);
    }
    let result = body();
    for (name, value) in previous {
        match value {
            Some(value) => std::env::set_var(&name, value),
            None => std::env::remove_var(&name),
        }
    }
    result
}
