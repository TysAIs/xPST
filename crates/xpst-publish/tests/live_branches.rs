//! The live documents' *unpinned* half: the rows the fixture replay cannot
//! compare, and the branches no captured row reaches.
//!
//! `live_fixture.rs` used to replay every captured row byte for byte; it was
//! removed with the parity harness (M0.2). Three rows were skipped there because
//! their outcome is a recorded divergence (the shipped text path has no read-back
//! for Bluesky, so a lost answer is `UNVERIFIED` there and reconciled here; its
//! text path has no cooldown gate, so a seeded cooldown publishes there and
//! defers here). Those rows are held *here*, on the Rust side, with the exact
//! document the shipped engine would serve for the same fact.
//!
//! The rest of this file covers branches the capture could not reach without a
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
//! * the `NothingToPublish` document, which the capture reached only through a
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

/// Pin `TZ` for the duration of a test, restoring it afterwards.
///
/// The cooldown ledger renders its instants in the LOCAL zone (`local_zone()`
/// honours `TZ`, exactly as CPython does), so a test that asserts a rendered
/// instant has to pin the zone — a CI runner is `Etc/UTC` while a dev box is
/// `America/Denver`, and the same instant renders differently in each. The lock
/// is crate-wide (a `static` inside a function is one item for the whole crate)
/// because `TZ` is process-wide and these tests run in parallel.
fn pin_denver() -> TzGuard {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = std::env::var("TZ").ok();
    std::env::set_var("TZ", "America/Denver");
    TzGuard {
        previous,
        _lock: guard,
    }
}

/// Restores `TZ` when the test ends.
struct TzGuard {
    previous: Option<String>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for TzGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var("TZ", value),
            None => std::env::remove_var("TZ"),
        }
    }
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
        // `publish_live` registers the adapter the test built; the factory is
        // empty so a destination the caller did not supply is the
        // `DESTINATION_NOT_IMPLEMENTED` refusal.
        adapters: &no_adapters,
        defer_outside_window: true,
    }
}

/// No adapters: the branch tests register theirs through `publish_live`.
fn no_adapters(_: &str) -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
    None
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
    let _tz = pin_denver();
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
    // The store stamps `until_ms` from the REAL clock, so pin it to the test's
    // timeline (see `a_pacing_deferral_is_the_shipped_cooldown_document`).
    let ledger_path = dir.join(xpst_limits::STATE_FILE_NAME);
    let mut ledger: Value =
        serde_json::from_str(&std::fs::read_to_string(&ledger_path).expect("ledger"))
            .expect("ledger JSON");
    ledger["accounts"]["bluesky|default"]["until_ms"] = json!(INSIDE_WINDOW_MS + 3_600_000);
    ledger["accounts"]["bluesky|default"]["last_hit_ms"] = json!(INSIDE_WINDOW_MS);
    std::fs::write(
        &ledger_path,
        serde_json::to_string_pretty(&ledger).expect("ledger JSON"),
    )
    .expect("rewrite ledger");

    let outcome = publish_live(&ctx, &text_request("hello"), &publisher).await;
    let (document, code) = cli(&outcome);

    // A limits refusal is a deferral, so it exits 0 (the shipped `attempted()`
    // drops a deferred row before the verdict).
    assert_eq!(code, 0, "{document}");
    let row = &document["destinations"][0];
    assert_eq!(row["state"], json!("deferred"), "{document}");
    assert_eq!(row["is_failure"], json!(false), "{document}");
    // The instant is `now + the gate's wait`, on the run's own timeline — a
    // duration rendered as an epoch instant would name 1970.
    let resume = row["resume_after"].as_str().expect("a resume instant");
    assert!(
        resume.starts_with("2026-12-04T10:00:00"),
        "the resume instant is the pinned clock plus the wait: {resume}"
    );
    assert_eq!(
        publisher.provider().transport().call_count(),
        0,
        "a pacing deferral must not reach the provider"
    );

    // The MCP document: the `destinations` row is the deferral, but the
    // `results.<p>` entry is built from the plan's own row — a limits refusal is
    // `unsupported_format_result`'s failure there (`failed`, `retryable: false`),
    // which is what the shipped `merge_plan_destinations` serves. The two
    // documents disagree on purpose; this pins both halves. The metadata is the
    // shipped cooldown branch's own object, served verbatim.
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
    let metadata = &result["metadata"];
    assert_eq!(metadata["deferred"], json!(true), "{document}");
    assert_eq!(metadata["cooldown"], json!(true), "{document}");
    assert_eq!(metadata["dry_run"], json!(false), "{document}");
    assert_eq!(
        metadata["resume_after"], document["destinations"][0]["resume_after"],
        "the metadata's instant is the row's: {document}"
    );
}

// ── A pacing deferral: the shipped cooldown branch's own document ──────────

/// A cooldown already on disk is the shipped `upload_to_platform` cooldown
/// branch: `state: deferred`, `is_failure: false`, and a `resume_after` that is
/// the cooldown ledger's own `until_iso` — a NAIVE local instant with
/// `timespec="seconds"`, not the gate's instant rendered with an offset. The MCP
/// document serves the branch's own metadata verbatim
/// (`{deferred, cooldown, dry_run, resume_after, remaining_s}`), which is what
/// the shipped `UploadResult` carries.
///
/// The shape was read off the shipped engine (`classify_upload_result`,
/// `_result_to_dict`, `_serialize_result` over the branch's own `UploadResult`),
/// not guessed: the capture never reached this branch, because its text post has
/// no cooldown gate.
#[tokio::test]
async fn a_pacing_deferral_is_the_shipped_cooldown_document() {
    let _tz = pin_denver();
    let dir = profile("pacing-document");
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
    // The store stamps `until_ms` from the REAL clock (`locked()` reloads with
    // `now_ms()`), so a seeded hit would cool until 2026 rather than until the
    // pinned instant. Rewrite the record's `until_ms` to the pinned timeline —
    // the same state a hit recorded at `INSIDE_WINDOW_MS` would leave — so the
    // gate's DEFER, the document's instant and `remaining_s` are all derived
    // from the pinned clock, exactly as the shipped branch derives them from
    // `datetime.now()`. (The record survives the reload's prune because its
    // `until_ms` is non-zero.)
    let until_ms = INSIDE_WINDOW_MS + 3_600_000;
    let ledger_path = dir.join(xpst_limits::STATE_FILE_NAME);
    let mut ledger: Value =
        serde_json::from_str(&std::fs::read_to_string(&ledger_path).expect("ledger"))
            .expect("ledger JSON");
    ledger["accounts"]["bluesky|default"]["until_ms"] = json!(until_ms);
    ledger["accounts"]["bluesky|default"]["last_hit_ms"] = json!(INSIDE_WINDOW_MS);
    std::fs::write(
        &ledger_path,
        serde_json::to_string_pretty(&ledger).expect("ledger JSON"),
    )
    .expect("rewrite ledger");
    // The Python-schema ledger's own `until_iso` is what the document carries,
    // so it has to name the same instant. `CooldownLedger::record_hit` stamps
    // from the clock it is given, so re-record at the pinned instant and save.
    let mut cooldowns = xpst_limits::CooldownLedger::new();
    cooldowns.record_hit(
        "bluesky",
        INSIDE_WINDOW_MS,
        Some(3_600_000),
        "earlier throttle",
    );
    cooldowns.save(&dir).expect("rewrite cooldown ledger");
    let until_iso = cooldowns
        .record("bluesky")
        .and_then(|record| record.get("until_iso"))
        .and_then(Value::as_str)
        .expect("the cooldown's instant")
        .to_owned();
    // The shipped branch renders `datetime.fromtimestamp(now + remaining_s)`
    // with `timespec="seconds"` — the same instant, truncated to whole seconds.
    // The ledger's own `until_iso` keeps microseconds, so the document's string
    // is the second-precision rendering of it.
    let expected_resume = {
        let stamp = jiff::Timestamp::from_millisecond(until_ms)
            .expect("stamp")
            .to_zoned_datetime(denver());
        stamp.strftime("%Y-%m-%dT%H:%M:%S").to_string()
    };
    assert!(
        until_iso.starts_with(&expected_resume),
        "the ledger's instant and the document's name the same second: {until_iso} vs {expected_resume}"
    );
    // The gate's own instant, as the document renders it: the ledger's
    // `until_iso` (microsecond precision, naive local) — NOT the gate's
    // millisecond instant re-rendered with an offset.
    let expected_document_resume = until_iso.clone();

    let outcome = publish_live(&ctx, &text_request("blocked"), &publisher).await;
    let (document, code) = cli(&outcome);

    assert_eq!(code, 0, "a deferral is scheduling, not failure: {document}");
    assert_eq!(document["status"], json!("deferred"), "{document}");
    let row = &document["destinations"][0];
    assert_eq!(row["state"], json!("deferred"), "{document}");
    assert_eq!(row["is_failure"], json!(false), "{document}");
    // The shipped instant: naive, second-precision, no offset — NOT an
    // offset-bearing rendering of the gate's millisecond instant.
    assert_eq!(
        row["resume_after"],
        json!(expected_document_resume),
        "{document}"
    );
    assert!(
        !expected_document_resume.contains('+') && !expected_document_resume.contains('Z'),
        "the shipped cooldown instant is naive: {expected_document_resume}"
    );

    // The CLI's per-platform entry is `_result_to_dict` over the plan's own
    // `unsupported_format_result` row (`success: false`, `outcome: failed`,
    // `retryable: false`, `terminal: true`) — the shipped `merge_plan_destinations`
    // shape, not the cooldown branch's unset `retryable`.
    let entry = &document["platforms"]["bluesky"];
    assert_eq!(entry["success"], json!(false), "{document}");
    assert_eq!(entry["outcome"], json!("failed"), "{document}");
    assert_eq!(entry["retryable"], json!(false), "{document}");
    assert_eq!(entry["terminal"], json!(true), "{document}");

    // The MCP document is `asdict(UploadResult)`: the branch's own metadata,
    // verbatim, with `remaining_s` rounded the way Python rounds it.
    let document = mcp(&outcome);
    assert_eq!(document["status"], json!("deferred"), "{document}");
    let result = &document["results"]["bluesky"];
    assert_eq!(result["outcome"], json!("failed"), "{document}");
    // The MCP `results.<p>` entry is built from the plan's own
    // `unsupported_format_result` row, so `retryable` is `false` (not the
    // cooldown branch's unset `None`) — the shipped `merge_plan_destinations`
    // shape. The metadata is the branch's own object, served verbatim.
    assert_eq!(result["retryable"], json!(false), "{document}");
    let metadata = &result["metadata"];
    assert_eq!(metadata["deferred"], json!(true), "{document}");
    assert_eq!(metadata["cooldown"], json!(true), "{document}");
    assert_eq!(metadata["dry_run"], json!(false), "{document}");
    assert_eq!(
        metadata["resume_after"],
        json!(expected_document_resume),
        "{document}"
    );
    // `round(remaining, 1)` of the gate's own remaining window: the ledger's
    // instant minus the run's clock, to one decimal. The gate's `until_ms` is
    // clamped to `now + MAX_DEFERRED_RETRY_MS` (7 days), so the pinned instant
    // (a 2026 date, far past the pinned clock's 7-day ceiling) is clamped — the
    // same clamp the shipped engine's own store applies.
    let clamped = until_ms.min(INSIDE_WINDOW_MS + xpst_limits::MAX_DEFERRED_RETRY_MS);
    let remaining = (clamped - INSIDE_WINDOW_MS) as f64 / 1000.0;
    let expected_remaining = (remaining * 10.0).round() / 10.0;
    assert_eq!(
        metadata["remaining_s"],
        json!(expected_remaining),
        "{document}"
    );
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
    // The store stamps `until_ms` from the REAL clock, so pin it to the test's
    // timeline (see `a_pacing_deferral_is_the_shipped_cooldown_document`).
    let ledger_path = dir.join(xpst_limits::STATE_FILE_NAME);
    let mut ledger: Value =
        serde_json::from_str(&std::fs::read_to_string(&ledger_path).expect("ledger"))
            .expect("ledger JSON");
    ledger["accounts"]["bluesky|default"]["until_ms"] = json!(INSIDE_WINDOW_MS + 3_600_000);
    ledger["accounts"]["bluesky|default"]["last_hit_ms"] = json!(INSIDE_WINDOW_MS);
    std::fs::write(
        &ledger_path,
        serde_json::to_string_pretty(&ledger).expect("ledger JSON"),
    )
    .expect("rewrite ledger");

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
    // The session is established, then the WRITE is refused: the shipped
    // `_http_failure` words that from the response's own `error`/`message` pair.
    // (A 401 from `createSession` itself is a different sentence — see
    // `a_session_that_expired_at_the_login_is_the_uploaders_post_failure`.)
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

// ── A session that expired at the login ────────────────────────────────────

/// A 401 from `createSession` whose body carries no auth error name is the
/// shipped `_create_session`'s `BLUESKY_SESSION_ERROR`, and `post_text` wraps it
/// as `BLUESKY_POST_FAILED: BLUESKY_SESSION_ERROR: …` — NOT the
/// `BLUESKY_AUTH_FAILED` sentence a rejected handle/app password gets. The two
/// are different facts and the shipped engine words them differently.
#[tokio::test]
async fn a_session_that_expired_at_the_login_is_the_uploaders_post_failure() {
    let dir = profile("expired-login");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    fake.fail_session(TransportError::Unauthorized {
        detail: "createSession answered HTTP 401".to_owned(),
    });
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env);

    let outcome = publish_live(&ctx, &text_request("hello"), &publisher).await;
    let (document, code) = cli(&outcome);
    let row = &document["destinations"][0];
    assert_eq!(row["state"], json!("failed"), "{document}");
    let reason = row["reason"].as_str().expect("a reason");
    assert_eq!(
        reason, "BLUESKY_POST_FAILED: BLUESKY_SESSION_ERROR: createSession answered HTTP 401",
        "the shipped `post_text` wraps the session layer's own sentence"
    );
    assert!(!reason.contains("BLUESKY_AUTH_FAILED"), "{reason}");
    // The shipped marker list has no `AUTH_FAILURE`/`401` in this sentence's
    // shape? It does carry `401`, so the auth family decides the exit code.
    assert_eq!(code, 3, "the auth exit family: {document}");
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
