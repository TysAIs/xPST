//! The publish seam, proven against the scripted fake transport.
//!
//! Every provider response in this file comes from `xpst-provider-bluesky`'s
//! `FakeTransport` (or `AtriumTransport` over `xpst-provider`'s
//! `RecordingAdapter`), so nothing here opens a socket and nothing posts to a
//! real account. The five scenarios the card names:
//!
//! 1. a successful publish — one record, `state.json` written, the ledger row
//!    flipped;
//! 2. a 429 — deferred, and the cooldown recorded in **both** ledgers;
//! 3. a lost answer — unconfirmed, reconciled, and exactly one post exists;
//! 4. a duplicate — `skipped_duplicate`, never counted as a post;
//! 5. a delete/readback round trip.
//!
//! Plus the posting window at 03:00 and 09:00 with an injected clock, and the
//! paused deployment that queues nothing.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use xpst_provider_bluesky::fake::FakeTransport;
use xpst_provider_bluesky::{BlueskyCredentials, TransportError};
use xpst_publish::bluesky::BlueskyPublisher;
use xpst_publish::live::{publish_live, LiveContext, LiveOutcome};
use xpst_publish::request::PostRequest;
use xpst_publish::window::PostingWindow;
use xpst_surface::config_view::ConfigView;
use xpst_surface::preflight::Host;

/// A scratch profile with Bluesky enabled and an app password stored.
fn profile(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("seam-{name}"));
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

fn text_request(body: &str) -> PostRequest {
    PostRequest {
        body: body.to_owned(),
        content_type: Some("text".to_owned()),
        // The destination set is explicit: the format route would resolve every
        // enabled destination, and this profile enables only Bluesky, so naming
        // it keeps the test about the seam rather than about routing.
        platforms: Some(vec!["bluesky".to_owned()]),
        ..PostRequest::default()
    }
}

/// 2026-12-04T16:00:00Z — 09:00 in America/Denver, INSIDE the 8–23 window.
const INSIDE_WINDOW_MS: i64 = 1_796_400_000_000;
/// 2026-12-04T10:00:00Z — 03:00 in America/Denver, OUTSIDE the window.
const OUTSIDE_WINDOW_MS: i64 = 1_796_378_400_000;

/// The zone the window is evaluated in.
///
/// Pinned rather than read from the machine: the window is a property of the
/// local hour, so a test that used `TimeZone::system()` would pass at 09:00 on
/// one host and fail at 03:00 on another. `TZ` is set for the same reason — the
/// schedule store and the cooldown ledger both render local wall clock.
fn denver() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get("America/Denver").expect("zone")
}

fn context<'a>(
    host: &'a Host<'a>,
    dir: &'a Path,
    env: &'a dyn Fn(&str) -> Option<String>,
    now_ms: i64,
) -> LiveContext<'a> {
    LiveContext {
        host,
        config_dir: dir,
        env,
        now_ms,
        now: jiff::Timestamp::from_millisecond(now_ms)
            .expect("stamp")
            .to_zoned_datetime(denver()),
        account: &account,
        owner: "seam-test",
        shape: xpst_publish::compose::PlanShape::CLI,
        // The seam tests drive `publish_live`, which registers its own adapter;
        // the factory is empty so a destination the plan would publish to but
        // the caller did not supply is the `DESTINATION_NOT_IMPLEMENTED`
        // refusal, exactly as before.
        adapters: &no_adapters,
        defer_outside_window: true,
    }
}

/// No adapters: the seam tests register theirs through `publish_live`.
fn no_adapters(_: &str) -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
    None
}

fn publisher(fake: FakeTransport) -> BlueskyPublisher<FakeTransport> {
    BlueskyPublisher::with_transport(
        fake,
        BlueskyCredentials::new("xpst-fake.example", "app-password-for-tests"),
    )
}

fn state_text(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("state.json")).unwrap_or_default()
}

/// A one-line description of a live outcome, for a failure message.
fn describe(outcome: &LiveOutcome) -> String {
    match outcome {
        LiveOutcome::Paused { reason, .. } => format!("paused: {reason}"),
        LiveOutcome::Window(verdict) => format!("window: {}", verdict.to_payload()),
        LiveOutcome::Refused { blockers, .. } => format!("refused: {blockers:?}"),
        LiveOutcome::NoDestinations { code, message } => {
            format!("no destinations: {code}: {message}")
        }
        LiveOutcome::NothingToPublish { status, .. } => format!("nothing to publish: {status}"),
        LiveOutcome::Published { status, .. } => format!("published: {status}"),
        LiveOutcome::Failed { code, message } => format!("failed: {code}: {message}"),
    }
}

// ── 1. A successful publish ────────────────────────────────────────────────

#[tokio::test]
async fn a_successful_publish_writes_one_record_and_flips_the_state_row() {
    let dir = profile("success");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);

    let outcome = publish_live(&ctx, &text_request("hello from the seam"), &publisher).await;
    // The served documents first, while `outcome` is still whole.
    let document = xpst_publish::report::live_cli(&outcome, 0);
    let mcp = xpst_publish::report::live_mcp(&outcome);
    let LiveOutcome::Published {
        report,
        states,
        status,
        video_id,
        ..
    } = outcome
    else {
        panic!("expected a publish, got {document}");
    };
    assert_eq!(status, "posted", "{states:?}");
    assert_eq!(report.published(), vec!["bluesky"]);
    assert_eq!(publisher.provider().transport().record_count(), 1);

    // The served documents: the CLI's `platforms.<p>` and the MCP tool's
    // `results.<p>` both report the publish, and the MCP metadata carries the
    // record key an agent needs to delete the post.
    assert_eq!(document["status"], json!("posted"), "{document}");
    assert_eq!(
        document["destinations"][0]["state"],
        json!("posted"),
        "{document}"
    );
    assert_eq!(
        document["platforms"]["bluesky"]["success"],
        json!(true),
        "{document}"
    );
    assert_eq!(
        document["platforms"]["bluesky"]["outcome"],
        json!("published"),
        "{document}"
    );
    assert_eq!(
        document.get("exit_code"),
        None,
        "a success carries no exit_code"
    );
    assert_eq!(mcp["results"]["bluesky"]["success"], json!(true), "{mcp}");
    assert_eq!(
        mcp["results"]["bluesky"]["metadata"]["content_type"],
        json!("text"),
        "{mcp}"
    );
    assert!(
        mcp["results"]["bluesky"]["metadata"]["rkey"]
            .as_str()
            .is_some_and(|key| !key.is_empty()),
        "the record key is reported: {mcp}"
    );

    // `state.json` carries the platform's own id under the canonical key.
    let text = state_text(&dir);
    assert!(text.contains("\"posted_to\""), "{text}");
    assert!(text.contains("app.bsky.feed.post"), "{text}");
    assert!(text.contains(video_id.as_str()), "{text}");

    // The journal carries the plan, so a re-run resumes instead of re-posting.
    // (The `.lock` file beside it is the advisory lock, not a second record.)
    let plans: Vec<_> = std::fs::read_dir(dir.join("plans"))
        .expect("plans dir")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    assert_eq!(plans.len(), 1, "one plan record");

    // The limits ledger recorded the publish slot (the CLAIMING gate).
    let ledger = std::fs::read_to_string(dir.join("rate_limits.json")).expect("ledger");
    assert!(ledger.contains("bluesky|default"), "{ledger}");
}

// ── 2. A 429 ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_429_defers_and_records_the_cooldown_in_both_ledgers() {
    let dir = profile("throttled");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    fake.fail_create(TransportError::RateLimited {
        retry_after_s: Some(900),
        detail: "RateLimitExceeded: too many requests".to_owned(),
    });
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);

    let outcome = publish_live(&ctx, &text_request("throttled"), &publisher).await;
    // The shipped document for a 429: `failed`, `retryable: true`, exit 4, and
    // the uploader's own metadata — NOT a `deferred` row with a resume instant.
    let document = xpst_publish::report::live_cli(&outcome, 4);
    let row = &document["destinations"][0];
    assert_eq!(row["state"], json!("failed"), "{document}");
    assert_eq!(row["is_failure"], json!(true), "{document}");
    assert_eq!(row["resume_after"], Value::Null, "{document}");
    let entry = &document["platforms"]["bluesky"];
    assert_eq!(entry["retryable"], json!(true), "{document}");
    assert_eq!(entry["terminal"], json!(false), "{document}");
    assert_eq!(document["exit_code"], json!(4), "{document}");
    let mcp = xpst_publish::report::live_mcp(&outcome);
    assert_eq!(
        mcp["results"]["bluesky"]["metadata"],
        json!({"code": "rate_limited", "retry_after_s": 900, "status": 429}),
        "{mcp}"
    );

    let LiveOutcome::Published {
        report,
        states,
        status,
        rate_limits,
        cooldown_write_error,
        ..
    } = outcome
    else {
        panic!("expected a report");
    };
    // The pipeline records the 429 as a deferral (it is a wait for this engine),
    // but the shipped text path has no cooldown gate, so its document reports the
    // uploader's own `BLUESKY_RATE_LIMITED` failure: `failed`, `retryable: true`,
    // exit 4. The document is what a caller reads, so it says `failed`.
    assert_eq!(status, "failed", "{states:?}");
    assert_eq!(report.deferred(), vec!["bluesky"]);
    assert_eq!(report.counts().published, 0, "a deferral is not a post");
    assert_eq!(report.counts().failures(), 0, "a deferral is not a failure");
    assert_eq!(
        states[0]["state"],
        Value::String("failed".into()),
        "{states:?}"
    );
    assert_eq!(states[0]["is_failure"], Value::Bool(true), "{states:?}");
    assert_eq!(
        xpst_publish::report::live_exit_code(&LiveOutcome::Published {
            composition: Box::new(composition_for(&dir, &host, &env, &ctx)),
            report: report.clone(),
            states: states.clone(),
            status: status.clone(),
            video_id: "text-x".to_owned(),
            caption: "throttled".to_owned(),
            captions: Default::default(),
            rate_limits: Vec::new(),
            cooldown_write_error: None,
            now_ms: ctx.now_ms,
        }),
        4,
        "a provider rate limit is the rate-limit exit family"
    );

    // Both ledgers carry the strike.
    assert_eq!(rate_limits.len(), 1);
    assert_eq!(rate_limits[0].platform, "bluesky");
    assert_eq!(rate_limits[0].pause_ms, 900_000, "Retry-After wins");
    assert!(cooldown_write_error.is_none());
    let python = std::fs::read_to_string(dir.join("rate_cooldowns.json")).expect("python ledger");
    assert!(python.contains("\"strikes\": 1"), "{python}");
    assert!(python.contains("RateLimitExceeded"), "{python}");
    let rust = std::fs::read_to_string(dir.join("rate_limits.json")).expect("rust ledger");
    assert!(rust.contains("bluesky|default"), "{rust}");

    // Nothing was recorded as a post.
    let text = state_text(&dir);
    assert!(!text.contains("app.bsky.feed.post"), "{text}");
}

/// A 429 whose sentence IS the quota family carries the shipped hint on the CLI
/// document.
///
/// `_result_to_dict` adds `describe_remediation`'s hint to ANY failed row with
/// an error, and a 429 is a failed row — so the hint is part of the compared
/// document on this branch too, not only on the `Failed` arm. (A real
/// `BLUESKY_RATE_LIMITED` sentence matches none of the three families and gets
/// no hint; this pins the branch that does.)
#[tokio::test]
async fn a_rate_limit_whose_sentence_is_the_quota_family_carries_the_hint() {
    let dir = profile("throttled-quota");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    fake.fail_create(TransportError::RateLimited {
        retry_after_s: Some(900),
        detail: "RateLimitExceeded: daily quota exceeded".to_owned(),
    });
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);

    let outcome = publish_live(&ctx, &text_request("throttled"), &publisher).await;
    let document = xpst_publish::report::live_cli(&outcome, 4);
    let entry = &document["platforms"]["bluesky"];
    assert_eq!(entry["outcome"], json!("failed"), "{document}");
    assert_eq!(entry["retryable"], json!(true), "{document}");
    let hint = entry["hint"].as_str().expect("the shipped quota hint");
    assert!(hint.starts_with("Daily API quota is used up."), "{hint}");
}

// ── 3. A lost answer ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_lost_answer_is_unconfirmed_then_reconciled_to_exactly_one_post() {
    let dir = profile("lost");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    // The record is committed; the client never hears about it.
    fake.lose_create_response(TransportError::Network {
        detail: "connection reset after the request was written".to_owned(),
    });
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);

    let outcome = publish_live(&ctx, &text_request("lost answer"), &publisher).await;
    let LiveOutcome::Published {
        report,
        states,
        status,
        ..
    } = outcome
    else {
        panic!("expected a report");
    };
    assert_eq!(report.unconfirmed(), vec!["bluesky"], "{states:?}");
    assert_eq!(report.counts().published, 0, "unconfirmed is not published");
    assert_eq!(report.counts().failures(), 0, "unconfirmed is not failed");
    // The document says the same thing: a `pending` row, a `failed` run word
    // (nothing published, nothing settled), and a non-zero exit — a run that may
    // have published must never read as a success.
    assert_eq!(
        states[0]["state"],
        Value::String("pending".into()),
        "{states:?}"
    );
    assert_eq!(states[0]["is_failure"], Value::Bool(false), "{states:?}");
    assert_eq!(status, "failed", "{states:?}");
    assert_eq!(
        xpst_publish::report::live_exit_code(&LiveOutcome::Published {
            composition: Box::new(xpst_publish::compose::compose(
                &host,
                &text_request("lost answer"),
                ctx.now_ms,
                ctx.account,
                &xpst_limits::LimitsStore::empty_at(ctx.now_ms),
                xpst_publish::compose::PlanShape::CLI,
            )),
            report: report.clone(),
            states: states.clone(),
            status: status.clone(),
            video_id: "text-x".to_owned(),
            caption: "lost answer".to_owned(),
            captions: Default::default(),
            rate_limits: Vec::new(),
            cooldown_write_error: None,
            now_ms: ctx.now_ms,
        }),
        1,
        "an unconfirmed-only run exits 1, never 0"
    );
    assert_eq!(
        publisher.provider().transport().record_count(),
        1,
        "the request did land"
    );
    // Nothing was written to state.json as a post: the outcome is not a fact yet.
    assert!(!state_text(&dir).contains("app.bsky.feed.post"));

    // A second run reconciles first: the record is found, so it is published
    // with readback evidence and NO second createRecord.
    let creates_before = publisher
        .provider()
        .transport()
        .calls()
        .iter()
        .filter(|call| call.nsid() == "com.atproto.repo.createRecord")
        .count();
    let outcome = publish_live(&ctx, &text_request("lost answer"), &publisher).await;
    let LiveOutcome::Published { report, states, .. } = outcome else {
        panic!("expected a report on the reconcile pass");
    };
    assert_eq!(report.published(), vec!["bluesky"], "{states:?}");
    let creates_after = publisher
        .provider()
        .transport()
        .calls()
        .iter()
        .filter(|call| call.nsid() == "com.atproto.repo.createRecord")
        .count();
    assert_eq!(
        creates_after, creates_before,
        "the reconcile pass must not create a second record"
    );
    assert_eq!(
        publisher.provider().transport().record_count(),
        1,
        "exactly one post exists"
    );
    // And now it IS a fact.
    assert!(state_text(&dir).contains("app.bsky.feed.post"));
}

// ── 4. A duplicate ─────────────────────────────────────────────────────────

#[tokio::test]
async fn a_duplicate_is_skipped_and_never_counted_as_a_post() {
    let dir = profile("duplicate");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);

    // First run publishes.
    let first = publish_live(&ctx, &text_request("same content"), &publisher).await;
    assert!(matches!(first, LiveOutcome::Published { .. }));
    assert_eq!(publisher.provider().transport().record_count(), 1);

    // Second run: the plan is already complete, so the pipeline reports the
    // standing outcome and calls nothing. `counts()` is the STANDING state (the
    // destination is `posted` because the content is live); what proves this run
    // published nothing is `attempted_this_run` and the transport's call count.
    let second = publish_live(&ctx, &text_request("same content"), &publisher).await;
    let LiveOutcome::Published { report, states, .. } = second else {
        panic!("expected a report, got {}", describe(&second));
    };
    assert_eq!(states[0]["state"], Value::String("posted".into()));
    assert_eq!(
        report
            .entries()
            .iter()
            .filter(|entry| entry.attempted_this_run)
            .count(),
        0,
        "a completed plan is not re-attempted"
    );
    assert_eq!(
        publisher.provider().transport().record_count(),
        1,
        "the second run must not create a second record"
    );
    assert_eq!(
        publisher
            .provider()
            .transport()
            .calls()
            .iter()
            .filter(|call| call.nsid() == "com.atproto.repo.createRecord")
            .count(),
        1,
        "exactly one createRecord across both runs"
    );
}

/// A duplicate across processes: the record key is already taken, so the PDS
/// rewrites the SAME record instead of appending a second one.
///
/// This is the branch a *different process* takes when it re-posts identical
/// content: the plan is fresh (no journal), so the pipeline calls the provider,
/// and the content-derived key is what turns the second write into a no-op
/// rewrite — one record, not two. The fake counts the rewrite
/// (`duplicate_rkey_writes`), which is how this test tells "the retry happened"
/// from "the retry appended".
#[tokio::test]
async fn a_duplicate_across_processes_rewrites_one_record_and_never_appends() {
    let dir = profile("duplicate-pds");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);

    // The record already exists under the content-derived key (another process
    // wrote it), so the PDS stores the second write at the same MST path.
    //
    // The key is the one the ADAPTER derives from the delivery identity, not a
    // hand-computed one: `delivery_rkey(platform, content_hash)` over the
    // content hash `publish_live` computes for this request, which is what
    // `BlueskyPublisher::publish` supplies to the provider.
    let content_hash = xpst_publish::live::content_identity(&text_request("same content"), "text");
    let key = xpst_provider_bluesky::delivery_rkey("bluesky", &content_hash);
    let uri = format!("at://did:plc:xpstfakeaccount/app.bsky.feed.post/{key}");
    publisher.provider().transport().seed_post(&uri);

    let outcome = publish_live(&ctx, &text_request("same content"), &publisher).await;
    let LiveOutcome::Published { report, states, .. } = outcome else {
        panic!("expected a report, got {}", describe(&outcome));
    };
    // The write landed (the content is live), and it landed on the SAME record:
    // exactly one record exists and the fake saw exactly one rewrite.
    assert_eq!(report.counts().published, 1, "{states:?}");
    assert_eq!(
        states[0]["state"],
        Value::String("posted".into()),
        "{states:?}"
    );
    assert_eq!(states[0]["is_failure"], Value::Bool(false), "{states:?}");
    // `record_count()` is how many records the fake HOLDS (one), and
    // `duplicate_rkey_writes()` is how many writes addressed a key that already
    // existed (one) — so the write landed on the SAME record instead of
    // appending a second one.
    assert_eq!(
        publisher.provider().transport().record_count(),
        1,
        "the write must not append a second record"
    );
    assert_eq!(
        publisher.provider().transport().duplicate_rkey_writes(),
        1,
        "the write addressed the existing record key"
    );
    // The record the run reports is the one that already existed — the AT-URI
    // under the content-derived key, not a freshly minted one.
    let published = match report.entries()[0].outcome.as_ref() {
        Some(xpst_pipeline::outcome::DestinationOutcome::Published(published)) => published,
        other => panic!("expected a publish, got {other:?}"),
    };
    assert_eq!(published.post_id, uri, "the same record, not a second one");
}

// ── 5. Delete / readback round trip ────────────────────────────────────────

#[tokio::test]
async fn a_delete_round_trip_flips_the_readback_to_not_found() {
    let dir = profile("delete");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);

    let outcome = publish_live(&ctx, &text_request("delete me"), &publisher).await;
    let LiveOutcome::Published { report, .. } = outcome else {
        panic!("expected a publish");
    };
    let uri = match report.entries()[0].outcome.as_ref() {
        Some(xpst_pipeline::outcome::DestinationOutcome::Published(published)) => {
            published.post_id.clone()
        }
        other => panic!("expected a published outcome, got {other:?}"),
    };

    // Readback: the record is there.
    let readback = publisher.provider().readback(&uri).await;
    assert!(readback.is_verified(), "{readback:?}");

    // Delete: confirmed gone.
    let deleted = publisher.provider().delete(&uri).await;
    assert!(deleted.is_deleted(), "{deleted:?}");

    // Readback again: not found, and the fake holds nothing.
    let readback = publisher.provider().readback(&uri).await;
    assert_eq!(
        readback.state,
        xpst_provider_bluesky::ReadbackState::NotFound,
        "{readback:?}"
    );
    assert_eq!(publisher.provider().transport().record_count(), 0);
}

// ── The posting window, with an injected clock ─────────────────────────────

#[tokio::test]
async fn at_three_am_the_post_is_queued_and_nothing_is_published() {
    let dir = profile("window-3am");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, OUTSIDE_WINDOW_MS);
    assert!(
        !PostingWindow::at(&ctx.now).is_open(),
        "the clock is outside"
    );

    let outcome = publish_live(&ctx, &text_request("midnight"), &publisher).await;
    let LiveOutcome::Window(verdict) = outcome else {
        panic!("expected a deferral");
    };
    assert!(!verdict.is_refusal());
    let payload = verdict.to_payload();
    assert_eq!(payload["deferred"], Value::Bool(true));
    assert_eq!(
        payload["reason"],
        Value::String("outside_anti_bot_window".into())
    );
    assert!(payload["resume_after"]
        .as_str()
        .is_some_and(|text| text.contains("T08:00:00")));
    // The entry is in the store and fires a minute past the opening.
    let listing = xpst_state::schedule::listing(&dir);
    assert_eq!(listing.entries.len(), 1);
    assert!(listing.entries[0]["scheduled_time"]
        .as_str()
        .is_some_and(|text| text.contains("T15:01:00")));
    // Nothing reached the provider.
    assert_eq!(publisher.provider().transport().call_count(), 0);
    assert!(!dir.join("state.json").exists());
}

#[tokio::test]
async fn at_nine_am_the_post_publishes() {
    let dir = profile("window-9am");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);
    assert!(PostingWindow::at(&ctx.now).is_open(), "the clock is inside");

    let outcome = publish_live(&ctx, &text_request("morning"), &publisher).await;
    assert!(
        matches!(outcome, LiveOutcome::Published { .. }),
        "inside the window the post publishes"
    );
    assert_eq!(publisher.provider().transport().record_count(), 1);
    assert!(!dir.join("schedule.json").exists(), "nothing was queued");
}

#[tokio::test]
async fn a_paused_deployment_refuses_at_three_am_and_queues_nothing() {
    let dir = profile("window-paused");
    let config = view(&dir);
    let env = |name: &str| (name == "XPST_POSTING_PAUSED").then(|| "1".to_owned());
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, OUTSIDE_WINDOW_MS);

    let outcome = publish_live(&ctx, &text_request("paused"), &publisher).await;
    // The pause is now its own outcome, asked before the window: it used to be
    // the deferral's `Paused` verdict, which only existed outside the window.
    let LiveOutcome::Paused { reason, message } = outcome else {
        panic!("expected a pause, got {}", describe(&outcome));
    };
    assert_eq!(reason, "XPST_POSTING_PAUSED is set");
    assert!(message.contains("Posting is paused"), "{message}");
    let payload = xpst_publish::report::live_cli(
        &LiveOutcome::Paused {
            reason: reason.clone(),
            message: message.clone(),
        },
        1,
    );
    assert_eq!(payload["paused"], Value::Bool(true));
    assert_eq!(payload["deferred"], Value::Bool(false));
    assert_eq!(payload["reason"], Value::String("posting_paused".into()));
    assert_eq!(
        payload["error"]["code"],
        Value::String("POSTING_PAUSED".into())
    );
    assert!(!dir.join("schedule.json").exists(), "the store was written");
    assert_eq!(publisher.provider().transport().call_count(), 0);
}

/// A paused deployment publishes nothing, and it refuses BEFORE the window.
///
/// The defect this pins: the pause used to be consulted inside the manual
/// deferral, behind `window.is_open()`, so inside 08:00-23:00 the window
/// answered "publish" and the pause was never reached. The clock here is INSIDE
/// the window, so a pause that is still asked second would publish.
#[tokio::test]
async fn a_paused_deployment_refuses_inside_the_window_and_never_reaches_the_provider() {
    let dir = profile("window-paused-inside");
    let config = view(&dir);
    let env = |name: &str| (name == "XPST_POSTING_PAUSED").then(|| "1".to_owned());
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);
    assert!(PostingWindow::at(&ctx.now).is_open(), "the clock is inside");

    let outcome = publish_live(&ctx, &text_request("paused inside"), &publisher).await;
    let LiveOutcome::Paused { reason, message } = outcome else {
        panic!("expected a pause, got {}", describe(&outcome));
    };
    assert_eq!(reason, "XPST_POSTING_PAUSED is set");
    assert!(message.contains("Posting is paused"), "{message}");
    assert_eq!(publisher.provider().transport().call_count(), 0);
    assert!(!dir.join("schedule.json").exists(), "the store was written");
    assert!(!dir.join("state.json").exists(), "state.json was written");
}

/// The pause is asked before the destination set: a paused deployment with NO
/// destination still reports the pause, not a routing refusal.
#[tokio::test]
async fn the_pause_is_asked_before_the_destination_set() {
    let dir = profile("window-paused-empty");
    let config = view(&dir);
    let env = |name: &str| (name == "XPST_POSTING_PAUSED").then(|| "1".to_owned());
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);
    // A destination this profile does not have: without the pause this is the
    // resolver's `NO_DESTINATIONS` refusal.
    let request = PostRequest {
        body: "nowhere".to_owned(),
        content_type: Some("text".to_owned()),
        platforms: Some(vec!["threads".to_owned()]),
        ..PostRequest::default()
    };
    let outcome = publish_live(&ctx, &request, &publisher).await;
    assert!(
        matches!(outcome, LiveOutcome::Paused { .. }),
        "expected a pause, got {}",
        describe(&outcome)
    );
}

// ── The safety order ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_limits_refusal_short_circuits_the_provider() {
    let dir = profile("limits-refuse");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);

    // A cooldown already on disk: the claiming gate must refuse, and the
    // provider must never be called.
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
    // pinned instant. Rewrite it to the pinned timeline — the same state a hit
    // recorded at `INSIDE_WINDOW_MS` would leave — so the gate's REFUSE and the
    // document's instant are both derived from the pinned clock. (The record
    // survives the reload's prune because its `until_ms` is non-zero.)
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
    let LiveOutcome::Published { report, states, .. } = outcome else {
        panic!("expected a report");
    };
    assert_eq!(report.counts().published, 0, "{states:?}");
    // A limits refusal is a cooldown, not a format problem: the shipped engine
    // reports it `deferred` with the instant it lifts, and so does this.
    assert_eq!(
        states[0]["state"],
        Value::String("deferred".into()),
        "{states:?}"
    );
    assert_eq!(states[0]["is_failure"], Value::Bool(false), "{states:?}");
    assert!(
        states[0]["resume_after"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "the resume instant is reported: {states:?}"
    );
    // The instant is `now + the gate's wait`, not the wait rendered as an epoch
    // instant: a duration is not a timestamp, and rendering it as one names 1970.
    let resume = states[0]["resume_after"]
        .as_str()
        .expect("a resume instant");
    assert!(
        resume.starts_with("2026-12-04T"),
        "the resume instant is on the run's own timeline: {resume}"
    );
    assert_eq!(
        publisher.provider().transport().call_count(),
        0,
        "a limits refusal must not reach the provider"
    );
}

#[tokio::test]
async fn a_video_request_is_refused_before_any_upload() {
    let dir = profile("video");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);

    let request = PostRequest {
        media_paths: vec![dir.join("clip.mp4").display().to_string()],
        body: "a clip".to_owned(),
        content_type: Some("video".to_owned()),
        platforms: Some(vec!["bluesky".to_owned()]),
        ..PostRequest::default()
    };
    std::fs::write(dir.join("clip.mp4"), b"not really a video").expect("seed media");
    let outcome = publish_live(&ctx, &request, &publisher).await;
    // Bluesky does not implement video, so the content contract refuses it
    // before the pipeline is even built.
    match outcome {
        LiveOutcome::Refused { blockers, .. } => {
            assert!(!blockers.is_empty(), "a refusal names its reason");
        }
        LiveOutcome::Published { report, states, .. } => {
            assert_eq!(report.counts().published, 0, "{states:?}");
        }
        other => panic!(
            "expected a refusal or a zero-publish report, got {}",
            match other {
                LiveOutcome::Window(_) => "window",
                LiveOutcome::NoDestinations { .. } => "no destinations",
                LiveOutcome::NothingToPublish { .. } => "nothing to publish",
                LiveOutcome::Failed { .. } => "failed",
                _ => "?",
            }
        ),
    }
    assert_eq!(
        publisher.provider().transport().call_count(),
        0,
        "a refused video must not reach the PDS"
    );
}

// ── The window's precondition: would anything publish? ─────────────────────

#[tokio::test]
async fn at_three_am_a_video_nothing_could_publish_is_refused_not_queued() {
    let dir = profile("window-video");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let fake = FakeTransport::new();
    let publisher = publisher(fake);
    let ctx = context(&host, &dir, &env, OUTSIDE_WINDOW_MS);

    let request = PostRequest {
        media_paths: vec![dir.join("clip.mp4").display().to_string()],
        body: "a clip".to_owned(),
        content_type: Some("video".to_owned()),
        platforms: Some(vec!["bluesky".to_owned()]),
        ..PostRequest::default()
    };
    std::fs::write(dir.join("clip.mp4"), b"not really a video").expect("seed media");
    let outcome = publish_live(&ctx, &request, &publisher).await;
    // The content contract refuses a video to a text-only destination before the
    // window is asked, so nothing is queued — a queue entry that can only fail
    // when it fires is worse than a refusal.
    assert!(
        matches!(outcome, LiveOutcome::Refused { .. }),
        "expected a refusal, got {}",
        describe(&outcome)
    );
    assert!(
        !dir.join("schedule.json").exists(),
        "a post nothing could publish was queued"
    );
    assert_eq!(publisher.provider().transport().call_count(), 0);
}

#[tokio::test]
async fn at_three_am_an_unconnected_destination_is_skipped_not_queued() {
    let dir = profile("window-unconnected");
    // Bluesky disabled: the plan says `skipped_unconnected`, so there is nothing
    // to defer and nothing to publish.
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
    let ctx = context(&host, &dir, &env, OUTSIDE_WINDOW_MS);

    let outcome = publish_live(&ctx, &text_request("hello"), &publisher).await;
    let LiveOutcome::NothingToPublish { states, status, .. } = outcome else {
        panic!("expected a skip, got {}", describe(&outcome));
    };
    assert_eq!(status, "skipped", "{states:?}");
    assert_eq!(
        states[0]["state"],
        Value::String("skipped_unconnected".into())
    );
    assert!(
        !dir.join("schedule.json").exists(),
        "an unconnected destination was queued"
    );
    assert_eq!(publisher.provider().transport().call_count(), 0);
}

// ── A missing credential is a per-destination auth failure ─────────────────

#[tokio::test]
async fn a_missing_credential_is_one_failed_row_and_exit_three() {
    let dir = profile("no-credential");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let ctx = context(&host, &dir, &env, INSIDE_WINDOW_MS);

    // The adapter cannot be built: the shipped uploader's own sentence, reported
    // per destination, and the auth exit family. The factory answers `None` for
    // Bluesky, which the composition root turns into the uploader's own
    // `BLUESKY_NOT_CONFIGURED` failure.
    let ctx = LiveContext {
        adapters: &no_adapters,
        defer_outside_window: true,
        ..ctx
    };
    let outcome = xpst_publish::live::publish_live_with(&ctx, &text_request("hello")).await;
    let LiveOutcome::Published { states, status, .. } = outcome else {
        panic!("expected a report");
    };
    assert_eq!(status, "failed", "{states:?}");
    assert_eq!(states[0]["state"], Value::String("failed".into()));
    assert_eq!(states[0]["is_failure"], Value::Bool(true));
    assert!(states[0]["reason"]
        .as_str()
        .is_some_and(|text| text.contains("BLUESKY_NOT_CONFIGURED")));
    assert_eq!(
        xpst_publish::report::live_exit_code(&LiveOutcome::Published {
            composition: Box::new(composition_for(&dir, &host, &env, &ctx)),
            report: Box::new(xpst_pipeline::pipeline::PlanReport::credential_failure(
                "plan",
                [(
                    "bluesky".to_owned(),
                    xpst_publish::live::NOT_CONFIGURED.to_owned(),
                )],
                "hello",
                false,
            )),
            states: states.clone(),
            status: status.clone(),
            video_id: "text-x".to_owned(),
            caption: "hello".to_owned(),
            captions: Default::default(),
            rate_limits: Vec::new(),
            cooldown_write_error: None,
            now_ms: ctx.now_ms,
        }),
        3,
        "a missing credential is the auth family"
    );
}

/// A composition for a caller that needs one to build an outcome by hand.
fn composition_for(
    dir: &Path,
    host: &Host<'_>,
    env: &dyn Fn(&str) -> Option<String>,
    ctx: &LiveContext<'_>,
) -> xpst_publish::Composition {
    let _ = (dir, host, env, ctx);
    xpst_publish::compose::compose(
        host,
        &text_request("hello"),
        ctx.now_ms,
        ctx.account,
        &xpst_limits::LimitsStore::empty_at(ctx.now_ms),
        xpst_publish::compose::PlanShape::CLI,
    )
}
