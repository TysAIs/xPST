//! The three batch tools — `xpst_run`, `xpst_backfill`, `xpst_failures_retry` —
//! driven end to end through the REAL publish path with a scripted source and a
//! scripted adapter factory.
//!
//! **Why this file exists.** The wire fixture (`crates/xpst-cli/tests/mcp_stdio.rs`)
//! byte-compares the documents the shipped Python server serves, which is the
//! right oracle for the *shape* — but every one of its batch rows reaches the
//! destination with no credential, so the publish fails in the adapter factory
//! before a provider is ever asked. That proves the refusal document and nothing
//! about the success path: a tool that dropped the candidate, published to the
//! wrong destination, or never called `publish_live_with` at all would keep those
//! rows green.
//!
//! So these tests inject the adapter factory (`ToolContext::with_adapters`) and
//! assert the tool actually drove `publish_live_with` — the same composition root
//! `xpst_post` uses — with a fake transport that records its calls. No socket, no
//! credential, no real account, and `~/.xpst` is never touched: every profile is
//! a scratch directory under `CARGO_TARGET_TMPDIR`.
//!
//! The failure paths are here too, because "structured error, not a panic and not
//! a silent empty success" is the card's own acceptance clause: a source that
//! cannot be asked answers `SOURCE_FAILED` with the source and the reason, and an
//! unresolvable retry target answers the shipped `VIDEO_NOT_FOUND` /
//! `NO_RECORDED_FAILURE` / `NO_LOCAL_FILE` document with `isError: true`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use xpst_mcp::registry::registry;
use xpst_mcp::{Adapters, StorePaths, ToolContext, ToolError};
use xpst_pipeline::fake::FakePublisher;
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome};

/// A scripted `yt-dlp`: `--dump-json` lists one entry, `-o <path>` writes a file.
const YTDLP_STUB: &str = "#!/bin/sh\n\
for arg in \"$@\"; do\n  if [ \"$arg\" = \"--dump-json\" ]; then LIST=1; fi\ndone\n\
if [ -n \"$LIST\" ]; then\n\
\x20 echo '{\"id\":\"111\",\"description\":\"first clip\",\"duration\":12.5,\"uploader\":\"someone\",\"url\":\"https://www.tiktok.com/@someone/video/111\"}'\n\
\x20 exit 0\nfi\n\
prev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"-o\" ]; then OUT=\"$arg\"; fi\n  prev=\"$arg\"\ndone\n\
if [ -n \"$OUT\" ]; then\n  i=0\n  while [ $i -lt 2048 ]; do printf x; i=$((i+1)); done > \"$OUT\"\n  exit 0\nfi\nexit 0\n";

/// A `yt-dlp` that cannot be asked: a non-zero exit and nothing on stdout.
const YTDLP_BROKEN: &str =
    "#!/bin/sh\necho 'ERROR: Unable to extract secondary user ID' >&2\nexit 1\n";

/// The `ffprobe` stub the route planner measures a video with.
const FFPROBE_STUB: &str = "#!/bin/sh\ncat <<'JSON'\n\
{\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"h264\",\"pix_fmt\":\"yuv420p\",\"width\":1080,\"height\":1920,\"avg_frame_rate\":\"30/1\",\"r_frame_rate\":\"30/1\",\"bit_rate\":\"2000000\",\"disposition\":{\"attached_pic\":0}},{\"codec_type\":\"audio\",\"codec_name\":\"aac\",\"sample_rate\":\"44100\"}],\"format\":{\"duration\":\"12.5\",\"bit_rate\":\"2100000\",\"format_name\":\"mov,mp4,m4a,3gp,3g2,mj2\"}}\n\
JSON\n";

/// A scratch profile with YouTube connected and a scripted TikTok source.
fn profile(name: &str, ytdlp: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("batch-tools-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("bin")).expect("bin dir");
    std::fs::create_dir_all(dir.join("downloads")).expect("downloads dir");
    std::fs::write(
        dir.join("config.yaml"),
        "version: 4\n\
         video:\n  download_dir: PROFILE/downloads\n\
         accounts:\n  youtube:\n    enabled: true\n\
         \x20 x:\n    enabled: false\n\
         \x20 instagram:\n    enabled: false\n\
         \x20 tiktok:\n    enabled: false\n    username: someone\n"
            .replace("PROFILE", &dir.display().to_string()),
    )
    .expect("seed config");
    for (name, body) in [("yt-dlp", ytdlp), ("ffprobe", FFPROBE_STUB)] {
        let path = dir.join("bin").join(name);
        std::fs::write(&path, body).expect("seed helper");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod helper");
        }
    }
    dir
}

/// An instant that is 12:00 in the PROCESS's own zone, so the posting window is
/// open whatever zone the runner is in.
///
/// A hardcoded epoch is a zone-dependent test: `1_796_400_000_000` is 12:00 in
/// `America/Denver` (open) but 19:00 in `UTC` (also open) and 04:00 in
/// `Pacific/Kiritimati` (closed), which is how the batch rows went red on a
/// runner in a third zone.
fn inside_instant() -> i64 {
    let zone = xpst_publish::window::local_zone();
    jiff::civil::date(2026, 12, 9)
        .at(12, 0, 0, 0)
        .to_zoned_datetime(zone)
        .expect("12:00 exists on 2026-12-09 in every zone this test runs in")
        .timestamp()
        .as_millisecond()
}

/// The process-wide environment the batch tools read, pinned for one call.
///
/// `XPST_YTDLP_PATH`, `XPST_FFPROBE_PATH`, `XPST_ALLOW_LIVE_PUBLISH` and
/// `XPST_NOW_MS` are all process-wide and the workspace forbids `unsafe`, so
/// `std::env::set_var` is the only way to pin them — and the mutex is what keeps
/// two tests from seeing each other's values. The guard restores every variable
/// on drop, so a panic cannot leak a pin into the next test.
struct EnvPin {
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl EnvPin {
    fn new(dir: &Path) -> Self {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pins = [
            (
                "XPST_YTDLP_PATH",
                dir.join("bin").join("yt-dlp").display().to_string(),
            ),
            (
                "XPST_FFPROBE_PATH",
                dir.join("bin").join("ffprobe").display().to_string(),
            ),
            ("XPST_ALLOW_LIVE_PUBLISH", "1".to_string()),
            ("XPST_NOW_MS", inside_instant().to_string()),
        ];
        let previous = pins
            .iter()
            .map(|(name, value)| {
                let previous = std::env::var_os(name);
                std::env::set_var(name, value);
                (*name, previous)
            })
            .collect();
        Self {
            previous,
            _lock: lock,
        }
    }
}

impl Drop for EnvPin {
    fn drop(&mut self) {
        for (name, previous) in self.previous.drain(..) {
            match previous {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

/// A context whose adapter factory answers `platform` with `publisher`.
///
/// The factory is asked once per destination the plan would publish to, and its
/// answer is what the composition root publishes through — so this drives the
/// real `publish_live_with` path with a fake transport.
fn ctx_with(dir: &Path, publisher: Arc<FakePublisher>) -> ToolContext {
    let adapters: Adapters = Box::new(move |platform: &str| {
        if platform == DestinationPublisher::platform(publisher.as_ref()) {
            Some(Box::new(SharedPublisher(publisher.clone()))
                as Box<dyn xpst_pipeline::provider::DestinationPublisher>)
        } else {
            None
        }
    });
    ToolContext::new(StorePaths::at(dir)).with_adapters(adapters)
}

/// A `DestinationPublisher` that forwards to a shared [`FakePublisher`].
///
/// `FakePublisher` is not `Clone` (its script is a `Mutex<VecDeque>`), and the
/// factory hands out a fresh box per call, so the test keeps one instance behind
/// an `Arc` and forwards — which is also what lets the test read the call count
/// afterwards.
struct SharedPublisher(Arc<FakePublisher>);

#[async_trait::async_trait]
impl xpst_pipeline::provider::DestinationPublisher for SharedPublisher {
    fn platform(&self) -> &str {
        self.0.platform()
    }

    async fn publish(&self, intent: &xpst_pipeline::intent::DestinationIntent) -> ProviderOutcome {
        self.0.publish(intent).await
    }

    async fn reconcile(
        &self,
        key: &xpst_pipeline::intent::DeliveryKey,
    ) -> xpst_pipeline::provider::ReconcileOutcome {
        self.0.reconcile(key).await
    }
}

/// A publisher that acknowledges every publish.
fn acknowledging(platform: &str) -> Arc<FakePublisher> {
    Arc::new(FakePublisher::publishing(platform))
}

fn call(ctx: &ToolContext, tool: &str, args: Value) -> Result<Value, ToolError> {
    registry().dispatch(ctx, tool, &args)
}

// ── The success path: the tool really publishes ─────────────────────────────

/// `xpst_run` fetches a candidate, downloads it, and publishes it through the
/// injected factory — the same `publish_live_with` `xpst_post` drives.
///
/// The assertion that matters is `publisher.publish_calls() == 1`: a tool that
/// returned a plausible `published: 1` without reaching the composition root
/// would pass every payload assertion and fail this one.
#[test]
fn run_publishes_a_fetched_candidate_through_the_injected_factory() {
    let dir = profile("run_success", YTDLP_STUB);
    let publisher = acknowledging("youtube");
    let ctx = ctx_with(&dir, publisher.clone());
    let _env = EnvPin::new(&dir);

    let payload = call(&ctx, "xpst_run", json!({})).expect("the run answers");

    assert_eq!(payload["attempted"], json!(1), "one candidate: {payload}");
    assert_eq!(payload["published"], json!(1), "one upload: {payload}");
    assert_eq!(
        payload["ok"],
        json!(true),
        "every upload published: {payload}"
    );
    assert_eq!(payload["batch_status"], json!("published"), "{payload}");
    assert_eq!(payload["exit_code"], json!(0), "{payload}");
    let row = &payload["results"][0]["results"]["youtube"];
    assert_eq!(
        row["success"],
        json!(true),
        "the destination published: {payload}"
    );
    assert_eq!(
        publisher.publish_calls(),
        1,
        "the tool must drive the composition root, not synthesise a payload"
    );
    // The download landed where the shipped engine puts it, and the record is
    // keyed on the SOURCE's own id — the key `filter_new` asks about next cycle.
    assert!(
        dir.join("downloads/111.mp4").exists(),
        "the source's download must land in the profile"
    );
    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("state.json")).expect("the run writes state.json"),
    )
    .expect("state.json is JSON");
    assert!(
        state["posted_videos"]["111"]["posted_to"]["youtube"].is_object(),
        "the publish is recorded under the source id: {state}"
    );
}

/// `xpst_backfill` publishes a record's missing destination through the injected
/// factory, and reports the batch verdict.
#[test]
fn backfill_publishes_a_candidate_through_the_injected_factory() {
    let dir = profile("backfill_success", YTDLP_STUB);
    std::fs::write(
        dir.join("state.json"),
        serde_json::to_string(&json!({
            "version": 2,
            "posted_videos": {
                "half": {
                    "source_url": "",
                    "source_platform": "tiktok",
                    "caption": "half",
                    "posted_to": {},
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
    std::fs::write(dir.join("downloads/half.mp4"), vec![0u8; 64]).expect("seed media");

    let publisher = acknowledging("youtube");
    let ctx = ctx_with(&dir, publisher.clone());
    let _env = EnvPin::new(&dir);

    let payload = call(&ctx, "xpst_backfill", json!({})).expect("the backfill answers");

    assert_eq!(payload["attempted"], json!(1), "one candidate: {payload}");
    assert_eq!(payload["successful"], json!(1), "{payload}");
    assert_eq!(payload["batch_status"], json!("published"), "{payload}");
    assert_eq!(
        publisher.publish_calls(),
        1,
        "the tool must drive the composition root: {payload}"
    );
}

/// `xpst_failures_retry` re-posts a recorded failure through the injected
/// factory and reports `posted: true` only because the destination accepted it.
#[test]
fn failures_retry_publishes_through_the_injected_factory() {
    let dir = profile("retry_success", YTDLP_STUB);
    std::fs::write(
        dir.join("state.json"),
        serde_json::to_string(&json!({
            "version": 2,
            "posted_videos": {
                "tiktok:111": {
                    "source_url": "",
                    "source_platform": "tiktok",
                    "caption": "retry me",
                    "posted_to": {},
                    "errors": {"youtube": {"error": "boom", "retryable": true}},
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
    std::fs::write(dir.join("downloads/tiktok_111.mp4"), vec![0u8; 64]).expect("seed media");

    let publisher = acknowledging("youtube");
    let ctx = ctx_with(&dir, publisher.clone());
    let _env = EnvPin::new(&dir);

    let payload = call(
        &ctx,
        "xpst_failures_retry",
        json!({"video_id": "tiktok:111", "platform": "youtube"}),
    )
    .expect("the retry answers");

    assert_eq!(payload["ok"], json!(true), "{payload}");
    assert_eq!(payload["posted"], json!(true), "{payload}");
    assert_eq!(payload["attempted"], json!(true), "{payload}");
    assert_eq!(
        publisher.publish_calls(),
        1,
        "the retry must drive the composition root: {payload}"
    );
}

// ── The failure paths: structured errors, never a silent success ────────────

/// A source that cannot be ASKED is a structured `SOURCE_FAILED`, not an empty
/// cycle.
///
/// The shipped `fetch_new_videos` swallows the exception and returns `[]`, so a
/// dead source used to look like "nothing new" (issue #296). The tool reports it
/// — and the discriminant survives the wire, so an agent can branch on it.
#[test]
fn run_reports_a_source_failure_as_a_structured_error() {
    let dir = profile("run_source_failed", YTDLP_BROKEN);
    let publisher = acknowledging("youtube");
    let ctx = ctx_with(&dir, publisher.clone());
    let _env = EnvPin::new(&dir);

    let error = call(&ctx, "xpst_run", json!({})).expect_err("a dead source is an error");

    assert_eq!(error.code(), "SOURCE_FAILED", "{error}");
    assert_eq!(
        error.to_payload()["error"],
        json!("SOURCE_FAILED"),
        "the discriminant is machine-readable: {}",
        error.to_payload()
    );
    // The wire body is the document itself, so a caller that only reads text
    // still gets the code, the source and the reason.
    let body: Value = serde_json::from_str(&error.to_string())
        .unwrap_or_else(|_| panic!("the body is a JSON document: {error}"));
    assert_eq!(body["ok"], json!(false), "{body}");
    assert_eq!(body["status"], json!("source_failed"), "{body}");
    assert_eq!(body["error"]["code"], json!("SOURCE_FAILED"), "{body}");
    assert_eq!(body["error"]["source"], json!("tiktok"), "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("tiktok source failed")),
        "the sentence names the source: {body}"
    );
    assert_eq!(
        publisher.publish_calls(),
        0,
        "a source that could not be asked must publish nothing"
    );
}

/// An unresolvable retry target answers the shipped document with `isError`, and
/// never reaches a provider.
#[test]
fn failures_retry_reports_an_unresolvable_target_as_a_structured_error() {
    let dir = profile("retry_unresolvable", YTDLP_STUB);
    std::fs::write(
        dir.join("state.json"),
        serde_json::to_string(&json!({
            "version": 2,
            "posted_videos": {},
            "health": {"total_processed": 0, "platforms": {}, "sources": {}},
            "content_hashes": {}
        }))
        .expect("serialize state"),
    )
    .expect("seed state");

    let publisher = acknowledging("youtube");
    let ctx = ctx_with(&dir, publisher.clone());
    let _env = EnvPin::new(&dir);

    let error = call(
        &ctx,
        "xpst_failures_retry",
        json!({"video_id": "tiktok:999", "platform": "youtube"}),
    )
    .expect_err("an unknown video id is an error");

    assert_eq!(error.code(), "reported_error", "{error}");
    let body: Value = serde_json::from_str(&error.to_string())
        .unwrap_or_else(|_| panic!("the body is the shipped document: {error}"));
    assert_eq!(body["ok"], json!(false), "{body}");
    assert_eq!(body["operation"], json!("failure_retry"), "{body}");
    assert_eq!(body["error"]["code"], json!("VIDEO_NOT_FOUND"), "{body}");
    assert_eq!(body["video_id"], json!("tiktok:999"), "{body}");
    assert_eq!(
        publisher.publish_calls(),
        0,
        "an unresolvable target must publish nothing"
    );
}

/// A record that exists but has no failure on the requested platform is
/// `NO_RECORDED_FAILURE`, not a silent success.
#[test]
fn failures_retry_reports_a_record_without_a_failure() {
    let dir = profile("retry_no_failure", YTDLP_STUB);
    std::fs::write(
        dir.join("state.json"),
        serde_json::to_string(&json!({
            "version": 2,
            "posted_videos": {
                "tiktok:222": {
                    "source_url": "",
                    "source_platform": "tiktok",
                    "caption": "fine",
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

    let publisher = acknowledging("youtube");
    let ctx = ctx_with(&dir, publisher.clone());
    let _env = EnvPin::new(&dir);

    let error = call(
        &ctx,
        "xpst_failures_retry",
        json!({"video_id": "tiktok:222", "platform": "youtube"}),
    )
    .expect_err("no recorded failure is an error");

    let body: Value = serde_json::from_str(&error.to_string())
        .unwrap_or_else(|_| panic!("the body is the shipped document: {error}"));
    assert_eq!(
        body["error"]["code"],
        json!("NO_RECORDED_FAILURE"),
        "{body}"
    );
    assert_eq!(publisher.publish_calls(), 0, "{body}");
}

// ── Registration: the schemas are the Python registry's ─────────────────────

/// The three tools are registered, ported, and carry the Python input schemas.
///
/// The names and schemas are captured from the shipped registry
/// (`tests/fixtures/python_tool_registry.json`), so this asserts the Rust surface
/// serves the same contract an agent already knows — the arguments the CLI
/// exposes, with the same enums and defaults.
#[test]
fn the_three_batch_tools_are_registered_with_the_python_schemas() {
    let reg = registry();

    // Discoverable: `tools/list` serves `Registry::tools()`, so the three names
    // must be in THAT list — a row the registry knows but never advertises is a
    // tool an agent cannot find.
    let advertised: Vec<String> = reg
        .tools()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();
    for name in ["xpst_run", "xpst_backfill", "xpst_failures_retry"] {
        assert!(
            advertised.iter().any(|advertised| advertised == name),
            "{name} must be in the tools/list surface: {advertised:?}"
        );
    }

    for name in ["xpst_run", "xpst_backfill", "xpst_failures_retry"] {
        let entry = reg
            .get(name)
            .unwrap_or_else(|| panic!("{name} is part of the surface"));
        assert!(entry.is_ported(), "{name} must be ported, not a stub");
        assert!(
            !entry.is_read_only(),
            "{name} publishes, so it is a mutating tool"
        );
        assert_eq!(entry.spec().name, name);
    }

    // `xpst_run`: the CLI's own arguments, with the source enum pinned.
    let run = reg.get("xpst_run").expect("xpst_run").spec();
    let properties = run.input_schema["properties"]
        .as_object()
        .expect("an object schema");
    for argument in ["dry_run", "max_posts", "source", "catch_up", "confirm"] {
        assert!(
            properties.contains_key(argument),
            "xpst_run declares {argument}: {properties:?}"
        );
    }
    assert_eq!(
        run.input_schema["properties"]["source"]["enum"],
        json!(["instagram", "local", "tiktok", "x", "youtube"]),
        "the source enum is the Python registry's"
    );
    assert_eq!(
        run.input_schema["properties"]["max_posts"]["maximum"],
        json!(50)
    );

    // `xpst_backfill`: `platforms` is an array of the destination enum.
    let backfill = reg.get("xpst_backfill").expect("xpst_backfill").spec();
    assert_eq!(
        backfill.input_schema["properties"]["platforms"]["items"]["enum"],
        json!([
            "bluesky",
            "facebook",
            "instagram",
            "rumble",
            "threads",
            "tiktok",
            "x",
            "youtube"
        ])
    );
    assert_eq!(
        backfill.input_schema["properties"]["max_count"]["default"],
        json!(10)
    );

    // `xpst_failures_retry`: both target arguments are required.
    let retry = reg
        .get("xpst_failures_retry")
        .expect("xpst_failures_retry")
        .spec();
    assert_eq!(
        retry.input_schema["required"],
        json!(["video_id", "platform"]),
        "a retry names exactly one target"
    );
    assert_eq!(
        retry.input_schema["properties"]["platform"]["enum"],
        json!([
            "bluesky",
            "facebook",
            "instagram",
            "rumble",
            "threads",
            "tiktok",
            "x",
            "youtube"
        ])
    );
}
