//! `schedule run`'s fire loop, driven with a SCRIPTED adapter factory.
//!
//! The local-surface rows used to prove the command end to end against the real
//! credential store (a missing credential is the uploader's own failure); they
//! were removed with the parity harness (M0.2). This file proves the other half
//! the card asks for: the CLI wiring — selection →
//! claim → one `publish_live_with` per entry → `mark_complete`/`requeue` — runs
//! against a fake factory, with no credential, no socket and no clock.
//!
//! Why a library test and not a binary test: the factory is a parameter of
//! [`fire_claimed`] precisely so a test can hand it a scripted publisher. A
//! subprocess cannot inject one, and a subprocess test would have to reach a
//! real provider to observe a publish.
//!
//! What is asserted, in the order the shipped `cli.py::schedule_run` does it:
//!
//! 1. every claimed entry fires exactly once, in claim order;
//! 2. a published entry is `completed` with the uploader's own `post_results`;
//! 3. a failed entry is `failed` with the `; `-joined per-destination sentence;
//! 4. an all-deferred entry is REQUEUED (G11), never marked failed;
//! 5. the batch verdict is the shipped `_aggregate_post_exit_code`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use xpst_cli::commands::schedule_run::{fire_claimed, FireContext};
use xpst_pipeline::fake::FakePublisher;
use xpst_pipeline::intent::{DeliveryKey, DestinationIntent};
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome, ReconcileOutcome};
use xpst_surface::config_view::ConfigView;
use xpst_surface::preflight::Host;

/// One scripted publisher shared by every factory call.
///
/// The pipeline asks the factory once per destination and takes ownership of the
/// box, so a test that wants to count calls shares one [`FakePublisher`] behind
/// an `Arc` instead of building a fresh one per call.
struct Shared(Arc<FakePublisher>);

#[async_trait]
impl DestinationPublisher for Shared {
    fn platform(&self) -> &str {
        self.0.platform()
    }

    async fn publish(&self, intent: &DestinationIntent) -> ProviderOutcome {
        self.0.publish(intent).await
    }

    async fn reconcile(&self, key: &DeliveryKey) -> ReconcileOutcome {
        self.0.reconcile(key).await
    }
}

/// A scratch profile, removed on drop.
struct Profile {
    dir: PathBuf,
}

impl Profile {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("schedule-fire-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the profile");
        Self { dir }
    }

    fn write(&self, relative: &str, body: &str) {
        let path = self.dir.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the parent");
        }
        std::fs::write(&path, body).expect("write the seed");
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// One connected destination (X, api_v2 mode) and nothing else.
const ONE_DESTINATION_CONFIG: &str = "version: 4\naccounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: true\n    auth_mode: api_v2\n  instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n";

/// X and Bluesky: two TEXT destinations, so a two-entry batch is not paced.
const TWO_DESTINATION_CONFIG: &str = "version: 4\naccounts:\n  youtube:\n    enabled: false\n  x:\n    enabled: true\n    auth_mode: api_v2\n  instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n  bluesky:\n    enabled: true\n    identifier: xpst-fake.example\n";

/// YouTube only: a VIDEO-only destination, so a text entry is a content
/// refusal rather than a credential failure.
const YOUTUBE_ONLY_CONFIG: &str = "version: 4\naccounts:\n  youtube:\n    enabled: true\n  x:\n    enabled: false\n  instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n";

/// 2026-12-04T16:00:00Z — 09:00 in America/Denver, INSIDE the 8–23 window.
const INSIDE_WINDOW_MS: i64 = 1_796_400_000_000;

/// 2026-12-04T09:00:00Z — 02:00 in America/Denver, OUTSIDE the 8–23 window.
///
/// The anti-bot gate only answers outside the window, so the two tests that
/// pin the gate's per-destination rows (B61, B62) use this clock.
const OUTSIDE_WINDOW_MS: i64 = 1_796_374_800_000;

fn view(dir: &Path) -> ConfigView {
    let document = xpst_config::ConfigDocument::read(&dir.join("config.yaml"))
        .expect("read config")
        .raw()
        .clone();
    let env = |_: &str| None;
    ConfigView::load(&document, dir, &env).expect("config view")
}

/// A due TEXT entry: no media file, so the fire path never probes one.
fn text_entry(id: &str) -> Value {
    json!({
        "id": id,
        "scheduled_time": "2020-01-01T00:00:00+00:00",
        "status": "processing",
        "video_path": "",
        "caption": format!("caption for {id}"),
        "content_type": "text",
        "platforms": ["x"],
    })
}

/// The store's entries, as the fire path left them.
fn store(dir: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(dir.join("schedule.json")).expect("the store");
    serde_json::from_str::<Value>(&text)
        .expect("the store parses")
        .as_array()
        .expect("an array")
        .clone()
}

fn entry_by_id(dir: &Path, id: &str) -> Value {
    store(dir)
        .into_iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
        .unwrap_or_else(|| panic!("entry {id} survives"))
}

/// Drive the fire loop with `adapters` and the pinned in-window clock.
///
/// The entries are seeded into `schedule.json` in the state `claim_due` leaves
/// them in (`processing`): the fire loop's `mark_complete`/`requeue` re-read the
/// store, so a test that only passed the array would observe no transition.
fn fire(
    profile: &Profile,
    entries: &[Value],
    adapters: &dyn Fn(&str) -> Option<Box<dyn DestinationPublisher>>,
) -> (i32, String) {
    fire_at(profile, entries, adapters, INSIDE_WINDOW_MS)
}

/// [`fire`] with the comparison clock pinned to `now_ms`.
///
/// The posting window is a property of the clock, so a test that needs the
/// anti-bot gate to answer (B61/B62) pins an instant OUTSIDE 08:00–23:00 local.
fn fire_at(
    profile: &Profile,
    entries: &[Value],
    adapters: &dyn Fn(&str) -> Option<Box<dyn DestinationPublisher>>,
    now_ms: i64,
) -> (i32, String) {
    profile.write(
        "schedule.json",
        &xpst_config::output::python_pretty_json(&Value::Array(entries.to_vec())),
    );
    let config = view(&profile.dir);
    let env = move |name: &str| match name {
        "XPST_NOW_MS" => Some(now_ms.to_string()),
        _ => None,
    };
    let host = Host::new(&config, &profile.dir, &env);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let now = xpst_publish::now(&env);
    let context = FireContext {
        view: &config,
        config_dir: &profile.dir,
        env: &env,
        host: &host,
        runtime: &runtime,
        now,
        adapters,
    };
    let mut out: Vec<u8> = Vec::new();
    let batch = fire_claimed(&context, entries, true, false, &mut out);
    (
        batch.exit_code(),
        String::from_utf8_lossy(&out).into_owned(),
    )
}

#[test]
fn a_published_entry_is_completed_with_the_uploaders_own_document() {
    let profile = Profile::new("published");
    profile.write("config.yaml", ONE_DESTINATION_CONFIG);
    let publisher = Arc::new(FakePublisher::publishing("x"));
    let shared = Arc::clone(&publisher);
    let adapters = move |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "x")
            .then(|| Box::new(Shared(Arc::clone(&shared))) as Box<dyn DestinationPublisher>)
    };

    let (code, _) = fire(&profile, &[text_entry("e-ok")], &adapters);
    assert_eq!(code, 0, "a published entry is a successful batch");
    assert_eq!(publisher.publish_calls(), 1, "exactly one publish");

    let entry = entry_by_id(&profile.dir, "e-ok");
    assert_eq!(entry["status"], json!("completed"));
    assert_eq!(entry["error"], Value::Null);
    // The shipped `post_results` is `{platform: upload_result.to_dict()}`.
    assert_eq!(entry["post_results"]["x"]["success"], json!(true));
    assert_eq!(entry["post_results"]["x"]["post_id"], json!("x-post-1"));
}

#[test]
fn a_failed_entry_is_marked_failed_with_the_per_destination_sentence() {
    let profile = Profile::new("failed");
    profile.write("config.yaml", ONE_DESTINATION_CONFIG);
    let publisher = Arc::new(
        FakePublisher::scripted("x").then(ProviderOutcome::permanent(
            "X_API_V2_NOT_CONFIGURED",
            "X API credentials are not configured",
        )),
    );
    let shared = Arc::clone(&publisher);
    let adapters = move |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "x")
            .then(|| Box::new(Shared(Arc::clone(&shared))) as Box<dyn DestinationPublisher>)
    };

    let (code, _) = fire(&profile, &[text_entry("e-bad")], &adapters);
    assert_ne!(code, 0, "a failed entry is a failed batch");

    let entry = entry_by_id(&profile.dir, "e-bad");
    assert_eq!(entry["status"], json!("failed"));
    let error = entry["error"].as_str().expect("an error sentence");
    assert!(
        error.starts_with("x: "),
        "the shipped error_msg names the platform: {error}"
    );
    assert!(
        error.contains("X API credentials are not configured"),
        "the uploader's own sentence is carried: {error}"
    );
    assert_eq!(
        entry["post_results"]["x"]["error"],
        json!("X API credentials are not configured"),
        "the row carries the uploader's sentence, not the batch summary"
    );
    assert_eq!(entry["post_results"]["x"]["success"], json!(false));
}

#[test]
fn an_all_deferred_entry_is_requeued_not_failed() {
    // G11: the anti-bot gate's row is `success=False, outcome="failed"` with a
    // `deferred` marker, and the shipped branch requeues it with the window's
    // own resume instant. Marking it failed loses the entry.
    let profile = Profile::new("deferred");
    profile.write("config.yaml", ONE_DESTINATION_CONFIG);
    let resume_ms = INSIDE_WINDOW_MS + 3_600_000;
    let publisher = Arc::new(
        FakePublisher::scripted("x").then(ProviderOutcome::Deferred {
            resume_after_ms: resume_ms,
            detail: "Outside posting hours (8am-11pm), deferred".to_owned(),
        }),
    );
    let shared = Arc::clone(&publisher);
    let adapters = move |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "x")
            .then(|| Box::new(Shared(Arc::clone(&shared))) as Box<dyn DestinationPublisher>)
    };

    let (code, _) = fire(&profile, &[text_entry("e-later")], &adapters);
    assert_eq!(code, 0, "a deferral is scheduling, not failure");

    let entry = entry_by_id(&profile.dir, "e-later");
    assert_eq!(
        entry["status"],
        json!("pending"),
        "the entry is back in the queue"
    );
    assert_eq!(
        entry["error"],
        json!("deferred: outside posting window"),
        "the requeue records why"
    );
    assert!(
        entry.get("claimed_at").is_none(),
        "the lease is released: {entry}"
    );
}

#[test]
fn every_claimed_entry_fires_once_in_claim_order() {
    // Two destinations, so the pacing gate cannot turn the second entry into a
    // deferral (two posts to ONE platform inside the same instant is a real
    // deferral, which is a different test). The shared call log is what pins the
    // ORDER: the fire loop walks the claimed set in claim order.
    let profile = Profile::new("order");
    profile.write("config.yaml", TWO_DESTINATION_CONFIG);
    let log = xpst_pipeline::fake::CallLog::new();
    let x = Arc::new(FakePublisher::publishing("x").logging_on(log.clone()));
    let bluesky = Arc::new(FakePublisher::publishing("bluesky").logging_on(log.clone()));
    let (x_shared, bsky_shared) = (Arc::clone(&x), Arc::clone(&bluesky));
    let adapters = move |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        match platform {
            "x" => Some(Box::new(Shared(Arc::clone(&x_shared)))),
            "bluesky" => Some(Box::new(Shared(Arc::clone(&bsky_shared)))),
            _ => None,
        }
    };

    let mut first = text_entry("e-first");
    first["platforms"] = json!(["x"]);
    let mut second = text_entry("e-second");
    second["platforms"] = json!(["bluesky"]);
    let (code, _) = fire(&profile, &[first, second], &adapters);
    assert_eq!(code, 0);
    assert_eq!(
        log.entries(),
        vec!["publish:x", "publish:bluesky"],
        "one publish per claimed entry, in claim order, never a re-run"
    );
    assert_eq!(x.publish_calls(), 1);
    assert_eq!(bluesky.publish_calls(), 1);
    for id in ["e-first", "e-second"] {
        assert_eq!(entry_by_id(&profile.dir, id)["status"], json!("completed"));
    }
}

#[test]
fn a_missing_adapter_is_the_uploaders_own_failure_not_a_preflight_refusal() {
    // The card's constraint: the factory is the SAME one `post` and `xpst_post`
    // build, so a destination with no credential is that destination's own
    // failed row — never a whole-batch refusal that skips the other entries.
    let profile = Profile::new("no-adapter");
    profile.write("config.yaml", ONE_DESTINATION_CONFIG);
    // No adapter for `x` at all: the composition root settles it as the
    // uploader's own failure (`credential_message_for`), one failed row.
    let adapters = |_: &str| -> Option<Box<dyn DestinationPublisher>> { None };

    let (code, _) = fire(&profile, &[text_entry("e-nocred")], &adapters);
    assert_ne!(code, 0, "the entry failed");

    let entry = entry_by_id(&profile.dir, "e-nocred");
    assert_eq!(entry["status"], json!("failed"));
    let error = entry["error"].as_str().expect("an error sentence");
    assert!(
        error.contains("X_API_V2_NOT_CONFIGURED"),
        "the shipped missing-credential sentence, not a preflight refusal: {error}"
    );
}

// ── B61/B62/B63: route, unconnected, verdict ───────────────────────────────
//
// These three are the schedule-fire defects the tranche-7 review found. Each
// one is a different question about the SAME fire, so each gets its own test
// rather than a shared fixture.

/// B61 — the content refusal is asked with the ENTRY's own route.
///
/// The shipped `post_text` asks `_content_refusal(platform, "text")` and
/// `post_manual_image` asks `"image"`. Asking about video for every route found
/// nothing to refuse, so a text entry to a video-only destination reported no
/// row at all: the entry was `failed` with an empty `error` and
/// `post_results: {}`, exit 1. The shipped engine refuses it with the format
/// sentence and exits 10.
#[test]
fn a_text_entry_to_a_video_only_destination_is_a_format_refusal() {
    let profile = Profile::new("text-to-video-only");
    profile.write("config.yaml", YOUTUBE_ONLY_CONFIG);
    // No adapter is ever asked: `_content_refusal` settles before
    // `upload_to_platform`, so a factory that answers nothing is the honest
    // one — if the refusal were missed, the missing adapter would be the row
    // and the sentence would be a credential error instead.
    let adapters = |_: &str| -> Option<Box<dyn DestinationPublisher>> { None };

    let mut entry = text_entry("e-text-video");
    entry["platforms"] = json!(["youtube"]);
    // Outside the window: the gate is the thing that would otherwise stamp a
    // deferral, so this is where the route decides which row comes out.
    let (code, _) = fire_at(&profile, &[entry], &adapters, OUTSIDE_WINDOW_MS);

    assert_eq!(code, 10, "a content refusal is EXIT_PLATFORM_UNAVAILABLE");
    let entry = entry_by_id(&profile.dir, "e-text-video");
    assert_eq!(entry["status"], json!("failed"));
    let error = entry["error"].as_str().expect("an error sentence");
    assert!(
        error.contains("UNSUPPORTED_FORMAT: youtube cannot publish text posts"),
        "the refusal names the TEXT format, not video: {error}"
    );
    assert_eq!(
        entry["post_results"]["youtube"]["success"],
        json!(false),
        "the refused destination is a row: {entry}"
    );
}

/// B62 — a requested-but-unconnected destination is a FAILED fire, not a
/// requeue — and the batch still exits 0.
///
/// The shipped `post_manual` records `skipped_unconnected_result` and never
/// reaches the gate, so the entry is a failed fire (`all_success` is
/// `all(is_published)` over every row, the skip included) while the batch exits
/// 0 because nothing was attempted and nothing failed. The Rust engine passed
/// the REQUESTED set as the connected set, stamped the gate's deferral on the
/// entry and REQUEUED it.
///
/// This is also the case that separates `all_success` from the exit code: a
/// verdict read from the exit code makes this a `completed` entry with no error.
#[test]
fn an_unconnected_destination_is_a_failed_fire_not_a_requeue() {
    let profile = Profile::new("unconnected");
    profile.write("config.yaml", ONE_DESTINATION_CONFIG);
    // No adapter is asked: the destination is not connected, so the shipped
    // `post_manual` settles it as a skip before any uploader is built.
    let adapters = |_: &str| -> Option<Box<dyn DestinationPublisher>> { None };

    let mut entry = text_entry("e-unconnected");
    entry["platforms"] = json!(["threads"]);
    // Outside the window, where the Rust engine passed the REQUESTED set as the
    // connected set, stamped the gate's deferral on the entry and requeued it.
    let (code, _) = fire_at(&profile, &[entry], &adapters, OUTSIDE_WINDOW_MS);

    assert_eq!(
        code, 0,
        "nothing was attempted at threads and nothing failed, so the batch exits 0"
    );
    let entry = entry_by_id(&profile.dir, "e-unconnected");
    assert_eq!(
        entry["status"],
        json!("failed"),
        "an unconnected row is not published, so the entry is a failed fire: {entry}"
    );
    assert!(
        entry.get("claimed_at").is_none(),
        "a failed fire is not left claimed: {entry}"
    );
    let error = entry["error"].as_str().expect("an error sentence");
    assert!(
        error.contains("threads: SKIPPED_UNCONNECTED"),
        "the skip's own sentence names the destination: {error}"
    );
    assert_eq!(
        entry["post_results"]["threads"]["metadata"]["state"],
        json!("skipped_unconnected"),
        "the unconnected destination is the skip, not the gate's deferral: {entry}"
    );
}

/// B63 — `all_success` is read from the ROWS, not from the batch exit code.
///
/// A partial fire (one published, one failed) is a failed entry whose `error`
/// names only the destination that failed — the shipped `error_msg` is
/// `"; ".join(f"{p}: {ur.error}" for p, ur in result.results.items() if not
/// ur.success)`. Reading the exit code instead made a partial fire a
/// `completed` entry with no error.
#[test]
fn a_partial_fire_is_a_failed_entry_naming_only_the_failed_row() {
    let profile = Profile::new("partial");
    profile.write("config.yaml", TWO_DESTINATION_CONFIG);
    let x = Arc::new(FakePublisher::publishing("x"));
    let bluesky = Arc::new(
        FakePublisher::scripted("bluesky").then(ProviderOutcome::permanent(
            "BLUESKY_PUBLISH_FAILED",
            "bluesky rejected the post",
        )),
    );
    let (x_shared, bsky_shared) = (Arc::clone(&x), Arc::clone(&bluesky));
    let adapters = move |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        match platform {
            "x" => Some(Box::new(Shared(Arc::clone(&x_shared)))),
            "bluesky" => Some(Box::new(Shared(Arc::clone(&bsky_shared)))),
            _ => None,
        }
    };

    let mut entry = text_entry("e-partial");
    entry["platforms"] = json!(["x", "bluesky"]);
    let (code, _) = fire(&profile, &[entry], &adapters);

    assert_ne!(code, 0, "a partial fire is a failed batch");
    let entry = entry_by_id(&profile.dir, "e-partial");
    assert_eq!(entry["status"], json!("failed"));
    let error = entry["error"].as_str().expect("an error sentence");
    assert!(
        error.contains("bluesky: bluesky rejected the post"),
        "the failing row is named: {error}"
    );
    assert!(
        !error.contains("x: "),
        "the published row is not named as a failure: {error}"
    );
    assert_eq!(entry["post_results"]["x"]["success"], json!(true));
    assert_eq!(entry["post_results"]["bluesky"]["success"], json!(false));
}
