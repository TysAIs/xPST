//! The live documents' *unpinned* half: the rows the fixture replay cannot
//! compare, and the branches no captured row reaches.
//!
//! `live_fixture.rs` replays every captured row byte for byte. Three rows are
//! skipped there because their outcome is a recorded divergence (the shipped
//! text path has no read-back for Bluesky, so a lost answer is `UNVERIFIED`
//! there and reconciled here; its text path has no cooldown gate, so a seeded
//! cooldown publishes there and defers here). Those rows are held *here*, on the
//! Rust side, with the exact document the shipped engine would serve for the
//! same fact.
//!
//! The rest of this file covers branches the capture cannot reach without a
//! live account or a second PDS behaviour:
//!
//! * a rejected app password — the shipped `BLUESKY_AUTH_FAILED` sentence, the
//!   auth exit family, and the absence of a hint (the shipped re-auth regex
//!   needs a token/session marker this sentence does not carry);
//! * a session that expired mid-post — `BLUESKY_POST_FAILED: HTTP 401`, which
//!   is the uploader's own failure and NOT the `BLUESKY_AUTH_FAILED` sentence;
//! * a 5xx from the PDS — `BLUESKY_POST_FAILED: HTTP 500 (…)`, retryable, and
//!   the retry budget's own attempt count;
//! * a pacing deferral — the gate's `Defer`, which is a `deferred` row and not
//!   the uploader's failure;
//! * the `NothingToPublish` document, which the capture reaches only through a
//!   disabled destination and which must carry the same `platforms`/`results`
//!   shape as a run that attempted something.
//!
//! Every provider response comes from `xpst-provider-bluesky`'s `FakeTransport`.
//! Nothing here opens a socket.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use xpst_provider_bluesky::fake::FakeTransport;
use xpst_provider_bluesky::{BlueskyCredentials, TransportError};
use xpst_publish::bluesky::BlueskyPublisher;
use xpst_publish::live::{publish_live, LiveContext, LiveOutcome};
use xpst_publish::report::{live_cli, live_exit_code, live_mcp};
use xpst_publish::request::PostRequest;
use xpst_surface::config_view::ConfigView;
use xpst_surface::preflight::Host;

/// 2026-12-04T16:00:00Z — 09:00 in America/Denver, INSIDE the 8–23 window.
const INSIDE_WINDOW_MS: i64 = 1_796_400_000_000;

fn profile(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("live-branches-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("credentials")).expect("create profile");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n\
         \x20 bluesky:\n    enabled: true\n    identifier: xpst-fake.example\n\
         \x20   service: https://bsky.social\n",
    )
    .expect("seed config");
    let store = xpst_auth::credentials::CredentialStore::new(&dir);
    store
        .store("bluesky_app_password", "app-password-for-tests")
        .expect("store app password");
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

fn account(_: &str) -> String {
    "default".to_owned()
}

fn denver() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get("America/Denver").expect("zone")
}

fn context<'a>(
    host: &'a Host<'a>,
    dir: &'a Path,
    env: &'a dyn Fn(&str) -> Option<String>,
) -> LiveContext<'a> {
    LiveContext {
        host,
        config_dir: dir,
        env,
        now_ms: INSIDE_WINDOW_MS,
        now: jiff::Timestamp::from_millisecond(INSIDE_WINDOW_MS)
            .expect("stamp")
            .to_zoned_datetime(denver()),
        account: &account,
        owner: "live-branches",
        shape: xpst_publish::compose::PlanShape::CLI,
    }
}

fn text_request(body: &str) -> PostRequest {
    PostRequest {
        body: body.to_owned(),
        content_type: Some("text".to_owned()),
        platforms: Some(vec!["bluesky".to_owned()]),
        ..PostRequest::default()
    }
}

fn publisher(fake: FakeTransport) -> BlueskyPublisher<FakeTransport> {
    BlueskyPublisher::with_transport(
        fake,
        BlueskyCredentials::new("xpst-fake.example", "app-password-for-tests"),
    )
}

/// The CLI document and exit code for one run.
fn cli(outcome: &LiveOutcome) -> (Value, i32) {
    let code = live_exit_code(outcome);
    (live_cli(outcome, code), code)
}

/// The MCP document for one run.
fn mcp(outcome: &LiveOutcome) -> Value {
    live_mcp(outcome)
}

// ── A rejected app password ────────────────────────────────────────────────

/// The shipped uploader's own sentence, the auth exit family, and the re-auth
/// hint — the branch a missing credential does not reach (that one never gets
/// as far as the PDS).
#[tokio::test]
async fn a_rejected_app_password_is_the_shipped_auth_failure() {
    let dir = profile("auth-rejected");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    fake.fail_session(TransportError::CredentialsRejected {
        detail: "createSession answered HTTP 400 (InvalidPassword: bad password)".to_owned(),
    });
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env);

    let outcome = publish_live(&ctx, &text_request("hello"), &publisher).await;
    let (document, code) = cli(&outcome);

    // The shipped marker list (`POST_AUTH_MARKERS`) has `AUTH_FAILURE` but not
    // `AUTH_FAILED`, and the sentence names neither a token nor a session, so
    // the shipped engine exits the general family here too. Pinned as-is: this
    // is parity, not a preference.
    assert_eq!(
        code, 1,
        "the shipped marker list does not match this sentence: {document}"
    );
    assert_eq!(document["status"], json!("failed"), "{document}");
    let row = &document["destinations"][0];
    assert_eq!(row["state"], json!("failed"), "{document}");
    assert_eq!(row["is_failure"], json!(true), "{document}");
    let reason = row["reason"].as_str().expect("a reason");
    assert!(
        reason.starts_with("BLUESKY_AUTH_FAILED: the PDS rejected this handle/app password"),
        "{reason}"
    );
    assert!(
        reason.contains("(InvalidPassword: bad password)"),
        "{reason}"
    );
    assert!(
        reason.contains("Create a fresh app password in Bluesky Settings → App Passwords"),
        "{reason}"
    );

    // The CLI's per-platform entry: a permanent failure, and NO hint — the
    // shipped `describe_remediation` re-auth regex needs a token/session marker
    // and this sentence has none, so it returns `None` rather than inventing
    // advice.
    let entry = &document["platforms"]["bluesky"];
    assert_eq!(entry["outcome"], json!("failed"), "{document}");
    assert_eq!(entry["retryable"], json!(false), "{document}");
    assert_eq!(entry["terminal"], json!(true), "{document}");
    assert_eq!(entry.get("hint"), None, "{document}");

    // The MCP document is the whole `UploadResult`: the uploader's own code.
    let document = mcp(&outcome);
    let result = &document["results"]["bluesky"];
    assert_eq!(result["outcome"], json!("failed"), "{document}");
    assert_eq!(result["metadata"]["code"], json!("rejected"), "{document}");
    assert_eq!(result["retryable"], json!(false), "{document}");
}

// ── A 5xx from the PDS ─────────────────────────────────────────────────────

/// A 5xx is the one answer that says "my state is uncertain": the PDS may have
/// written the record before it failed, so the outcome is `Unconfirmed` — a
/// `pending` row, a non-zero exit, and NO retry (a retry would double-post).
#[tokio::test]
async fn a_server_error_is_unconfirmed_and_never_retried() {
    let dir = profile("upstream");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    fake.fail_create(TransportError::Upstream {
        status: 500,
        detail: "createRecord answered HTTP 500 (InternalServerError: boom)".to_owned(),
    });
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env);

    let outcome = publish_live(&ctx, &text_request("hello"), &publisher).await;
    let (document, code) = cli(&outcome);

    assert_eq!(
        code, 1,
        "a run that may have published never exits 0: {document}"
    );
    assert_eq!(document["status"], json!("failed"), "{document}");
    let row = &document["destinations"][0];
    assert_eq!(row["state"], json!("pending"), "{document}");
    assert_eq!(row["is_failure"], json!(false), "{document}");
    let reason = row["reason"].as_str().expect("a reason");
    assert!(reason.starts_with("BLUESKY_POST_UNCONFIRMED:"), "{reason}");
    assert!(reason.contains("HTTP 500"), "{reason}");
    assert!(
        reason.contains("a retry of the same content addresses that same record"),
        "{reason}"
    );

    // Exactly one attempt: an ambiguous answer keeps the lease instead of
    // retrying blind.
    let creates = publisher
        .provider()
        .transport()
        .calls()
        .iter()
        .filter(|call| call.nsid() == "com.atproto.repo.createRecord")
        .count();
    assert_eq!(creates, 1, "an unconfirmed attempt is not retried");

    // The MCP document is the whole `UploadResult`: `pending`, no retryable
    // flag (the attempt is neither a success nor a failure), and no metadata —
    // the uploader reported none for an answer that never arrived.
    let document = mcp(&outcome);
    assert_eq!(document["status"], json!("failed"), "{document}");
    assert_eq!(
        document["destinations"][0]["state"],
        json!("pending"),
        "{document}"
    );
    let result = &document["results"]["bluesky"];
    assert_eq!(result["outcome"], json!("pending"), "{document}");
    assert_eq!(result["success"], json!(false), "{document}");
    assert_eq!(result["retryable"], Value::Null, "{document}");
    assert_eq!(result["metadata"], json!({}), "{document}");
    assert!(
        result["error"]
            .as_str()
            .is_some_and(|text| text.starts_with("BLUESKY_POST_UNCONFIRMED:")),
        "{document}"
    );
}

// ── A pacing deferral ──────────────────────────────────────────────────────

/// A limits refusal is a `deferred` row with a resume instant — not the
/// uploader's failure. This is the branch the 429 rows do NOT take, and the two
/// must not be confused: one is a wait, the other is a failure.
#[tokio::test]
async fn a_limits_refusal_is_a_deferred_row_with_its_instant() {
    let dir = profile("pacing");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env);

    // A cooldown that has not lifted yet, in BOTH ledgers: the claiming gate
    // reads the Rust one, and the Python one is what the shipped engine reads.
    let mut ledger = xpst_limits::CooldownLedger::new();
    ledger.record_hit(
        "bluesky",
        INSIDE_WINDOW_MS,
        Some(3_600_000),
        "earlier throttle",
    );
    ledger.save(&dir).expect("seed cooldown");
    let mut store = xpst_limits::LimitsStore::open_at(&dir, INSIDE_WINDOW_MS).expect("store");
    store
        .record_hit(
            xpst_limits::Platform::Bluesky,
            "default",
            INSIDE_WINDOW_MS,
            xpst_limits::PlatformResponse::Throttled {
                retry_after_ms: Some(3_600_000),
                code: None,
            },
        )
        .expect("seed rust ledger");

    let outcome = publish_live(&ctx, &text_request("hello"), &publisher).await;
    let (document, code) = cli(&outcome);

    // A limits refusal is a deferral, so it exits 0 (the shipped `attempted()`
    // drops a deferred row before the verdict).
    assert_eq!(code, 0, "{document}");
    let row = &document["destinations"][0];
    assert_eq!(row["state"], json!("deferred"), "{document}");
    assert_eq!(row["is_failure"], json!(false), "{document}");
    assert!(
        row["resume_after"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "the resume instant is reported: {document}"
    );
    assert_eq!(
        publisher.provider().transport().call_count(),
        0,
        "a pacing deferral must not reach the provider"
    );

    // The MCP document: the `destinations` row is the deferral, but the
    // `results.<p>` entry is built from the plan's own row — a limits refusal is
    // `unsupported_format_result`'s failure there (`failed`, `retryable: false`,
    // no metadata), which is what the shipped `merge_plan_destinations` serves.
    // The two documents disagree on purpose; this pins both halves.
    let document = mcp(&outcome);
    assert_eq!(document["status"], json!("deferred"), "{document}");
    assert_eq!(
        document["destinations"][0]["state"],
        json!("deferred"),
        "{document}"
    );
    let result = &document["results"]["bluesky"];
    assert_eq!(result["outcome"], json!("failed"), "{document}");
    assert_eq!(result["success"], json!(false), "{document}");
    assert_eq!(result["retryable"], json!(false), "{document}");
    assert_eq!(result["metadata"], json!({}), "{document}");
}

// ── The two recorded divergences, pinned on the Rust side ──────────────────

/// A lost answer: the shipped text path has no read-back for Bluesky, so it
/// reports `UNVERIFIED` and exits 1. This engine reconciles by the
/// content-derived key, finds the record, and reports it published — the same
/// PDS behaviour, a different recovery. The fixture skips this row because the
/// documents differ by design; this pins what this engine serves.
#[tokio::test]
async fn a_lost_answer_is_reconciled_and_reported_published() {
    let dir = profile("lost-answer");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    fake.lose_create_response(TransportError::Network {
        detail: "connection reset after the request was written".to_owned(),
    });
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env);

    let outcome = publish_live(&ctx, &text_request("lost answer"), &publisher).await;
    let (document, code) = cli(&outcome);

    // The first pass may have published, so it is `pending` and exits 1.
    assert_eq!(code, 1, "{document}");
    assert_eq!(
        document["destinations"][0]["state"],
        json!("pending"),
        "{document}"
    );
    assert_eq!(document["status"], json!("failed"), "{document}");

    // The second pass reconciles first: the record is found, so it is published
    // with readback evidence and no second createRecord.
    let outcome = publish_live(&ctx, &text_request("lost answer"), &publisher).await;
    let (document, code) = cli(&outcome);
    assert_eq!(code, 0, "{document}");
    assert_eq!(
        document["destinations"][0]["state"],
        json!("posted"),
        "{document}"
    );
    assert_eq!(document["status"], json!("posted"), "{document}");
    assert_eq!(
        publisher.provider().transport().record_count(),
        1,
        "exactly one post exists"
    );
    let creates = publisher
        .provider()
        .transport()
        .calls()
        .iter()
        .filter(|call| call.nsid() == "com.atproto.repo.createRecord")
        .count();
    assert_eq!(creates, 1, "the reconcile pass created no second record");
}

/// A seeded cooldown: the shipped text path has no cooldown gate, so it
/// publishes; this engine consults the shared ledger and defers. The fixture
/// skips this row for the same reason; this pins the deferral.
#[tokio::test]
async fn a_seeded_cooldown_defers_a_text_post() {
    let dir = profile("seeded-cooldown");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env);

    let mut ledger = xpst_limits::CooldownLedger::new();
    ledger.record_hit(
        "bluesky",
        INSIDE_WINDOW_MS,
        Some(3_600_000),
        "earlier throttle",
    );
    ledger.save(&dir).expect("seed cooldown");
    let mut store = xpst_limits::LimitsStore::open_at(&dir, INSIDE_WINDOW_MS).expect("store");
    store
        .record_hit(
            xpst_limits::Platform::Bluesky,
            "default",
            INSIDE_WINDOW_MS,
            xpst_limits::PlatformResponse::Throttled {
                retry_after_ms: Some(3_600_000),
                code: None,
            },
        )
        .expect("seed rust ledger");

    let outcome = publish_live(&ctx, &text_request("blocked"), &publisher).await;
    let (document, code) = cli(&outcome);
    assert_eq!(code, 0, "a deferral is scheduling, not failure: {document}");
    assert_eq!(
        document["destinations"][0]["state"],
        json!("deferred"),
        "{document}"
    );
    assert_eq!(document["status"], json!("deferred"), "{document}");
    assert_eq!(
        publisher.provider().transport().call_count(),
        0,
        "a cooldown must not reach the provider"
    );
}

// ── The `NothingToPublish` document ────────────────────────────────────────

/// A run that attempts nothing still serves the full document shape: the plan's
/// rows, the `platforms`/`results` maps built from them, and the skip list. The
/// capture reaches this through a disabled destination; this pins the shape on
/// both surfaces so a change to the map builders cannot silently drop it.
#[tokio::test]
async fn a_run_that_attempts_nothing_still_serves_the_full_document() {
    let dir = profile("nothing");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         accounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n\
         \x20 bluesky:\n    enabled: false\n    identifier: xpst-fake.example\n\
         \x20   service: https://bsky.social\n",
    )
    .expect("seed config");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env);

    let outcome = publish_live(&ctx, &text_request("hello"), &publisher).await;
    let LiveOutcome::NothingToPublish { .. } = outcome else {
        panic!("expected a skip");
    };
    let (document, code) = cli(&outcome);
    assert_eq!(
        code, 0,
        "an unconnected destination is not a failure: {document}"
    );
    assert_eq!(document["status"], json!("skipped"), "{document}");
    assert_eq!(
        document["skipped_unconnected"],
        json!(["bluesky"]),
        "{document}"
    );
    assert_eq!(
        document["destinations"][0]["state"],
        json!("skipped_unconnected"),
        "{document}"
    );
    // The `platforms` map is built from the same rows, so it carries the skip
    // too — a run that attempted nothing is not an empty document.
    let entry = &document["platforms"]["bluesky"];
    assert_eq!(entry["outcome"], json!("failed"), "{document}");
    assert_eq!(entry["retryable"], json!(false), "{document}");
    assert_eq!(entry["terminal"], json!(true), "{document}");
    assert_eq!(
        entry["error"], document["destinations"][0]["reason"],
        "{document}"
    );

    let document = mcp(&outcome);
    assert_eq!(document["status"], json!("skipped"), "{document}");
    assert_eq!(
        document["skipped_unconnected"],
        json!(["bluesky"]),
        "{document}"
    );
    let result = &document["results"]["bluesky"];
    assert_eq!(
        result["metadata"]["state"],
        json!("skipped_unconnected"),
        "{document}"
    );
    assert_eq!(
        result["metadata"]["skipped_unconnected"],
        json!(true),
        "{document}"
    );
    assert_eq!(
        result["metadata"]["connect_command"],
        json!("xpst connect bluesky"),
        "{document}"
    );
}

// ── A session that expired mid-post ────────────────────────────────────────

/// `Unauthorized` is a session that died between the login and the write, not a
/// rejected credential. The shipped uploader's `_http_failure` renders it
/// `BLUESKY_POST_FAILED: HTTP 401 (ExpiredToken: …)` with `rejected` metadata —
/// a different sentence from `BLUESKY_AUTH_FAILED`, and the one a user reads.
#[tokio::test]
async fn a_session_that_expired_mid_post_is_the_uploaders_post_failure() {
    let dir = profile("expired-session");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    fake.fail_create(TransportError::Unauthorized {
        detail: "createRecord answered HTTP 401 (ExpiredToken: token expired)".to_owned(),
    });
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env);

    let outcome = publish_live(&ctx, &text_request("hello"), &publisher).await;
    let (document, code) = cli(&outcome);
    assert_eq!(code, 3, "the auth exit family: {document}");
    let row = &document["destinations"][0];
    assert_eq!(row["state"], json!("failed"), "{document}");
    let reason = row["reason"].as_str().expect("a reason");
    // The shipped `_http_failure` words a 401 from the response's own
    // `error`/`message` pair, so the transport's `createRecord answered …`
    // prefix is gone and the pair is kept.
    assert!(
        reason.starts_with("BLUESKY_POST_FAILED: HTTP 401 (ExpiredToken: token expired)"),
        "the uploader's own sentence, not BLUESKY_AUTH_FAILED: {reason}"
    );
    assert!(reason.contains("ExpiredToken"), "{reason}");
    assert!(!reason.contains("BLUESKY_AUTH_FAILED"), "{reason}");

    // The CLI entry: a permanent failure, and the re-auth hint — `token
    // expired` IS one of the shipped regex's markers.
    let entry = &document["platforms"]["bluesky"];
    assert_eq!(entry["retryable"], json!(false), "{document}");
    assert_eq!(entry["terminal"], json!(true), "{document}");
    assert_eq!(
        entry["hint"],
        json!(
            "Re-authorize the platform (takes under a minute; the new token is stored \
             encrypted): xpst connect bluesky"
        ),
        "{document}"
    );

    // The MCP document carries the uploader's `rejected` code.
    let document = mcp(&outcome);
    let result = &document["results"]["bluesky"];
    assert_eq!(result["outcome"], json!("failed"), "{document}");
    assert_eq!(result["retryable"], json!(false), "{document}");
    assert_eq!(result["metadata"]["code"], json!("rejected"), "{document}");
}

// ── The hint is part of the compared document ──────────────────────────────

/// A failure whose text IS the quota family gets the shipped `_QUOTA_HINT`
/// verbatim, on both surfaces' documents — the hint is compared, so a paraphrase
/// is a divergence. (No captured row carries a hint, which is why this is pinned
/// here rather than by the replay.)
#[tokio::test]
async fn a_quota_failure_carries_the_shipped_hint_on_both_surfaces() {
    let dir = profile("quota-hint");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    fake.fail_create(TransportError::Rejected {
        status: 400,
        detail: "InvalidRequest: daily quota exceeded".to_owned(),
    });
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env);

    let outcome = publish_live(&ctx, &text_request("hello"), &publisher).await;
    let (document, _code) = cli(&outcome);
    let entry = &document["platforms"]["bluesky"];
    let hint = entry["hint"].as_str().expect("a hint");
    assert!(hint.starts_with("Daily API quota is used up."), "{hint}");
    assert!(hint.contains("100 calls/day"), "{hint}");
    assert!(
        hint.ends_with("Google's quota-increase form."),
        "the shipped sentence, verbatim: {hint}"
    );

    // The MCP document is `asdict(UploadResult)`, which carries no hint at all —
    // the hint is the CLI's own courtesy. Pinned so a future "helpful" addition
    // shows up as a document diff.
    let document = mcp(&outcome);
    assert_eq!(
        document["results"]["bluesky"].get("hint"),
        None,
        "{document}"
    );
}
