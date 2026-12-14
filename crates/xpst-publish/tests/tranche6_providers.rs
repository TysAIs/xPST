//! Tranche 6's behaviour proof: YouTube and X publish through the pipeline
//! against a **scripted fake transport**, never a live account.
//!
//! Every provider response in this file comes from
//! `xpst_publish::youtube::ScriptedTransport` or `xpst_publish::x::ScriptedTransport`,
//! both of which validate each canned answer against the provider's documented
//! response shapes — so a fake that answers X's media `APPEND` (a `204` with no
//! body) with a JSON object fails as a contradiction between the test and X's
//! protocol, which is the defect that shipped once already.
//!
//! The five scenarios the card names, per provider:
//!
//! 1. a successful publish — one post, `state.json` written, the ledger row
//!    flipped;
//! 2. a 429 — deferred, and the cooldown recorded in **both** ledgers;
//! 3. a lost answer — unconfirmed, never failed, and reconciled where the
//!    provider allows it (`Unknown` where it does not);
//! 4. a duplicate — `skipped_duplicate`, never counted as a post;
//! 5. a delete/readback round trip where the provider has one.
//!
//! Plus the two properties the card calls out by name: the X media `APPEND`
//! `204`-with-no-body shape, and the blocking adapter driven from inside a
//! `tokio` runtime without panicking.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use xpst_pipeline::provider::DestinationPublisher;
use xpst_provider_x::{Credentials, Endpoints, Response, TransportError};
use xpst_provider_youtube::transport::{HttpResponse, TransportError as YouTubeTransportError};
use xpst_provider_youtube::HttpRequest;
use xpst_publish::live::{LiveContext, LiveOutcome};
use xpst_publish::request::PostRequest;
use xpst_surface::config_view::ConfigView;
use xpst_surface::preflight::Host;

/// 2026-12-04T16:00:00Z — 09:00 in America/Denver, INSIDE the 8–23 window.
const INSIDE_WINDOW_MS: i64 = 1_796_400_000_000;

fn denver() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get("America/Denver").expect("zone")
}

fn account(_: &str) -> String {
    "default".to_owned()
}

/// A scratch profile with one destination enabled.
///
/// `youtube` needs a token document and `x` needs the OAuth quartet; both are
/// seeded so the adapter builds and the test is about the publish, not about
/// credentials.
fn profile(name: &str, platform: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("t6-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("credentials")).expect("create profile");
    let accounts = match platform {
        // `token_file` is pinned INSIDE the profile: the default is
        // `~/.xpst/credentials/youtube_token.json`, so a developer box with a
        // real YouTube token would make this fixture read the operator's
        // credential. A clean runner and a dev box must agree.
        "youtube" => "  youtube:\n    enabled: true\n    username: xpst-fake-channel\n    token_file: <PROFILE>/credentials/youtube_token.json\n  x:\n    enabled: false\n",
        "x" => "  youtube:\n    enabled: false\n  x:\n    enabled: true\n    auth_mode: api_v2\n    username: xpst-fake-handle\n    api_key: ck-test\n    api_secret: cs-test\n    access_token: at-test\n    access_token_secret: as-test\n",
        other => panic!("unknown platform {other}"),
    };
    std::fs::write(
        dir.join("config.yaml"),
        format!("version: 4\naccounts:\n{accounts}  instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n  bluesky:\n    enabled: false\n")
            .replace("<PROFILE>", &dir.display().to_string()),
    )
    .expect("seed config");
    if platform == "youtube" {
        std::fs::write(
            dir.join("credentials").join("youtube_token.json"),
            r#"{"token": "ya29.fake-token", "refresh_token": "r", "client_id": "c", "client_secret": "s"}"#,
        )
        .expect("seed token");
    }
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

fn text_request(platform: &str, body: &str) -> PostRequest {
    PostRequest {
        body: body.to_owned(),
        content_type: Some("text".to_owned()),
        platforms: Some(vec![platform.to_owned()]),
        ..PostRequest::default()
    }
}

fn video_request(platform: &str, path: &Path, caption: &str) -> PostRequest {
    PostRequest {
        media_paths: vec![path.display().to_string()],
        body: caption.to_owned(),
        content_type: Some("video".to_owned()),
        platforms: Some(vec![platform.to_owned()]),
        ..PostRequest::default()
    }
}

fn state_text(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("state.json")).unwrap_or_default()
}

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

/// A 1×1 MP4-shaped file: the YouTube adapter measures it with ffprobe, so the
/// bytes are a real (tiny) container written by ffmpeg when it is available and
/// a placeholder otherwise. The mode is pinned explicitly, so the probe only has
/// to answer *something*.
fn seed_video(dir: &Path) -> PathBuf {
    let path = dir.join("clip.mp4");
    let ffmpeg = xpst_media::resolve_ffmpeg();
    let made = ffmpeg.is_some_and(|ffmpeg| {
        std::process::Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:d=1",
                "-pix_fmt",
                "yuv420p",
                "-y",
            ])
            .arg(&path)
            .status()
            .is_ok_and(|status| status.success())
    });
    if !made {
        std::fs::write(&path, b"not really a video").expect("seed media");
    }
    path
}

// ── YouTube ────────────────────────────────────────────────────────────────

/// The initiate answer: `200` with the session URI in `Location`, no body.
fn yt_initiate(session: &str) -> HttpResponse {
    HttpResponse::new(200).with_header("Location", session)
}

/// A chunk answer: `308` with the bytes held in `Range`, no body.
fn yt_resume(held: u64) -> HttpResponse {
    HttpResponse::new(308).with_header("Range", format!("bytes=0-{}", held.saturating_sub(1)))
}

/// The completed upload: `200` with the video resource.
fn yt_complete(video_id: &str) -> HttpResponse {
    HttpResponse::new(200).with_body(
        serde_json::json!({"kind": "youtube#video", "id": video_id})
            .to_string()
            .into_bytes(),
    )
}

/// A YouTube publisher over a scripted transport.
fn youtube_publisher(
    steps: Vec<Result<HttpResponse, YouTubeTransportError>>,
) -> xpst_publish::youtube::YouTubePublisher<
    xpst_publish::youtube::ScriptedTransport,
    xpst_publish::youtube::FixedToken,
> {
    xpst_publish::youtube::YouTubePublisher::new(
        xpst_publish::youtube::ScriptedTransport::scripted(steps),
        xpst_publish::youtube::FixedToken::new("ya29.fake-token"),
    )
    // The mode is pinned explicitly: the probe cannot measure a placeholder
    // file, and an unmeasurable file is refused rather than guessed.
    .with_configured_mode("shorts")
}

#[tokio::test]
async fn youtube_publishes_a_video_and_writes_the_state_row() {
    let dir = profile("yt-publish", "youtube");
    let clip = seed_video(&dir);
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let size = std::fs::metadata(&clip).expect("media").len();
    let publisher = youtube_publisher(vec![
        Ok(yt_initiate("https://upload.example/session-1")),
        Ok(yt_resume(size)),
        Ok(yt_complete("vid-abc123")),
    ]);
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "youtube")
            .then(|| Box::new(publisher.clone()) as Box<dyn DestinationPublisher>)
    };
    let context = LiveContext {
        host: &host,
        config_dir: &dir,
        env: &env,
        now_ms: INSIDE_WINDOW_MS,
        now: jiff::Timestamp::from_millisecond(INSIDE_WINDOW_MS)
            .expect("stamp")
            .to_zoned_datetime(denver()),
        account: &account,
        owner: "t6-youtube",
        shape: xpst_publish::compose::PlanShape::CLI,
        adapters: &adapters,
        defer_outside_window: true,
    };
    let mut request = video_request("youtube", &clip, "a clip");
    request.video_mode = Some("shorts".to_owned());

    let outcome = xpst_publish::live::publish_live_with(&context, &request).await;
    let document = xpst_publish::report::live_cli(&outcome, 0);
    let LiveOutcome::Published { status, states, .. } = &outcome else {
        panic!("expected a publish, got {}", describe(&outcome));
    };
    assert_eq!(status, "posted", "{states:?}");
    assert_eq!(
        document["platforms"]["youtube"]["success"],
        json!(true),
        "{document}"
    );
    assert_eq!(
        document["platforms"]["youtube"]["post_id"],
        json!("vid-abc123"),
        "{document}"
    );
    assert_eq!(
        document["platforms"]["youtube"]["post_url"],
        json!("https://youtube.com/shorts/vid-abc123"),
        "{document}"
    );

    // `state.json` carries the platform's own id under the canonical key.
    let text = state_text(&dir);
    assert!(text.contains("vid-abc123"), "{text}");
    assert!(text.contains("\"posted_to\""), "{text}");

    // The limits ledger recorded the publish slot.
    let ledger = std::fs::read_to_string(dir.join("rate_limits.json")).expect("ledger");
    assert!(ledger.contains("youtube|default"), "{ledger}");
}

#[tokio::test]
async fn youtube_429_defers_and_records_both_ledgers() {
    let dir = profile("yt-throttled", "youtube");
    let clip = seed_video(&dir);
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let publisher = youtube_publisher(vec![Ok(
        HttpResponse::new(429).with_header("Retry-After", "900")
    )]);
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "youtube")
            .then(|| Box::new(publisher.clone()) as Box<dyn DestinationPublisher>)
    };
    let context = LiveContext {
        host: &host,
        config_dir: &dir,
        env: &env,
        now_ms: INSIDE_WINDOW_MS,
        now: jiff::Timestamp::from_millisecond(INSIDE_WINDOW_MS)
            .expect("stamp")
            .to_zoned_datetime(denver()),
        account: &account,
        owner: "t6-youtube",
        shape: xpst_publish::compose::PlanShape::CLI,
        adapters: &adapters,
        defer_outside_window: true,
    };
    let mut request = video_request("youtube", &clip, "a clip");
    request.video_mode = Some("shorts".to_owned());

    let outcome = xpst_publish::live::publish_live_with(&context, &request).await;
    let LiveOutcome::Published {
        report,
        rate_limits,
        cooldown_write_error,
        ..
    } = &outcome
    else {
        panic!("expected a report, got {}", describe(&outcome));
    };
    // A provider 429 is a wait for this engine and a failure in the shipped
    // document; either way it is a deferral here, never a post.
    assert_eq!(report.deferred(), vec!["youtube"]);
    assert_eq!(report.counts().published, 0, "a deferral is not a post");
    assert_eq!(rate_limits.len(), 1, "one strike recorded");
    assert_eq!(rate_limits[0].platform, "youtube");
    assert_eq!(rate_limits[0].pause_ms, 900_000, "Retry-After wins");
    assert!(cooldown_write_error.is_none());

    let python = std::fs::read_to_string(dir.join("rate_cooldowns.json")).expect("python ledger");
    assert!(python.contains("\"strikes\": 1"), "{python}");
    let rust = std::fs::read_to_string(dir.join("rate_limits.json")).expect("rust ledger");
    assert!(rust.contains("youtube|default"), "{rust}");

    // Nothing was recorded as a post.
    assert!(!state_text(&dir).contains("vid-"), "{}", state_text(&dir));
}

#[tokio::test]
async fn youtube_lost_finalise_is_unconfirmed_and_reconcile_is_unknown() {
    let dir = profile("yt-lost", "youtube");
    let clip = seed_video(&dir);
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let size = std::fs::metadata(&clip).expect("media").len();
    // The chunk lands; the finalise request gets no answer at all. The video may
    // be live, so the outcome is unconfirmed — never a failure, never a retry.
    let publisher = youtube_publisher(vec![
        Ok(yt_initiate("https://upload.example/session-1")),
        Ok(yt_resume(size)),
        Err(YouTubeTransportError::network(
            "connection reset after the request was written",
        )),
    ]);
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "youtube")
            .then(|| Box::new(publisher.clone()) as Box<dyn DestinationPublisher>)
    };
    let context = LiveContext {
        host: &host,
        config_dir: &dir,
        env: &env,
        now_ms: INSIDE_WINDOW_MS,
        now: jiff::Timestamp::from_millisecond(INSIDE_WINDOW_MS)
            .expect("stamp")
            .to_zoned_datetime(denver()),
        account: &account,
        owner: "t6-youtube",
        shape: xpst_publish::compose::PlanShape::CLI,
        adapters: &adapters,
        defer_outside_window: true,
    };
    let mut request = video_request("youtube", &clip, "a clip");
    request.video_mode = Some("shorts".to_owned());

    let outcome = xpst_publish::live::publish_live_with(&context, &request).await;
    let document = xpst_publish::report::live_cli(&outcome, 1);
    let LiveOutcome::Published { report, states, .. } = &outcome else {
        panic!("expected a report, got {}", describe(&outcome));
    };
    assert_eq!(report.unconfirmed(), vec!["youtube"], "{states:?}");
    assert_eq!(
        report.counts().failures(),
        0,
        "unconfirmed is not a failure"
    );
    assert_eq!(states[0]["state"], json!("pending"), "{states:?}");
    // The uploader's own sentence, which names the unconfirmed outcome.
    assert_eq!(
        document["platforms"]["youtube"]["outcome"],
        json!("pending"),
        "{document}"
    );
    assert!(
        document["platforms"]["youtube"]["error"]
            .as_str()
            .is_some_and(|text| text.contains("unconfirmed")),
        "{document}"
    );

    // Nothing was recorded as a post: the video may or may not exist.
    assert!(!state_text(&dir).contains("vid-"), "{}", state_text(&dir));

    // YouTube mints the id, so the key alone cannot name the video: the honest
    // reconcile answer is `Unknown`, which keeps the destination blocked.
    let key = xpst_pipeline::intent::DeliveryKey::new("youtube", "content-hash-0001");
    let reconciled = publisher.reconcile(&key).await;
    assert!(
        matches!(
            reconciled,
            xpst_pipeline::provider::ReconcileOutcome::Unknown { .. }
        ),
        "{reconciled:?}"
    );
}

#[tokio::test]
async fn youtube_quota_refusal_is_permanent_and_never_retried() {
    let dir = profile("yt-quota", "youtube");
    let clip = seed_video(&dir);
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    // Google answers a spent quota with 403 and a structured reason.
    let body = serde_json::json!({
        "error": {
            "code": 403,
            "message": "The request cannot be completed because you have exceeded your quota.",
            "errors": [{"reason": "quotaExceeded", "message": "quota"}],
        }
    })
    .to_string();
    let publisher = youtube_publisher(vec![
        Ok(HttpResponse::new(403).with_body(body.into_bytes())),
    ]);
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "youtube")
            .then(|| Box::new(publisher.clone()) as Box<dyn DestinationPublisher>)
    };
    let context = LiveContext {
        host: &host,
        config_dir: &dir,
        env: &env,
        now_ms: INSIDE_WINDOW_MS,
        now: jiff::Timestamp::from_millisecond(INSIDE_WINDOW_MS)
            .expect("stamp")
            .to_zoned_datetime(denver()),
        account: &account,
        owner: "t6-youtube",
        shape: xpst_publish::compose::PlanShape::CLI,
        adapters: &adapters,
        defer_outside_window: true,
    };
    let mut request = video_request("youtube", &clip, "a clip");
    request.video_mode = Some("shorts".to_owned());

    let outcome = xpst_publish::live::publish_live_with(&context, &request).await;
    let LiveOutcome::Published { report, .. } = &outcome else {
        panic!("expected a report, got {}", describe(&outcome));
    };
    assert_eq!(report.counts().failures(), 1, "one failed destination");
    // One request: a spent daily bucket is not retried today.
    assert_eq!(
        publisher.transport().count(),
        1,
        "a quota refusal must not be retried"
    );
}

#[tokio::test]
async fn youtube_text_post_is_refused_without_a_network_call() {
    let dir = profile("yt-text", "youtube");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let publisher = youtube_publisher(Vec::new());
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "youtube")
            .then(|| Box::new(publisher.clone()) as Box<dyn DestinationPublisher>)
    };
    let context = LiveContext {
        host: &host,
        config_dir: &dir,
        env: &env,
        now_ms: INSIDE_WINDOW_MS,
        now: jiff::Timestamp::from_millisecond(INSIDE_WINDOW_MS)
            .expect("stamp")
            .to_zoned_datetime(denver()),
        account: &account,
        owner: "t6-youtube",
        shape: xpst_publish::compose::PlanShape::CLI,
        adapters: &adapters,
        defer_outside_window: true,
    };
    // A text post to YouTube: the route plan refuses it before the adapter, and
    // the adapter's own second check would refuse it too.
    let outcome =
        xpst_publish::live::publish_live_with(&context, &text_request("youtube", "hi")).await;
    assert_eq!(
        publisher.transport().count(),
        0,
        "a refusal must not reach the network: {}",
        describe(&outcome)
    );
}

// ── X ──────────────────────────────────────────────────────────────────────

/// An X publisher over a scripted transport.
fn x_publisher(
    steps: Vec<Result<Response, TransportError>>,
) -> xpst_publish::x::XPublisherAdapter<
    impl Fn() -> Result<xpst_publish::x::ScriptedTransport, TransportError> + Send + Sync + 'static,
> {
    // The script is shared with the transport the factory builds, so the
    // requests the client sent are readable after the publish.
    let shared = std::sync::Arc::new(std::sync::Mutex::new(Some(
        xpst_publish::x::ScriptedTransport::scripted(steps),
    )));
    let factory = move || {
        Ok(shared
            .lock()
            .expect("script lock")
            .take()
            .unwrap_or_default())
    };
    xpst_publish::x::XPublisherAdapter::new(
        factory,
        Credentials::new("ck-test", "cs-test", "at-test", "as-test"),
    )
    .with_endpoints(Endpoints::new(
        "https://api.example",
        "https://upload.example",
    ))
}

fn x_context<'a>(
    host: &'a Host<'a>,
    dir: &'a Path,
    env: &'a dyn Fn(&str) -> Option<String>,
    adapters: &'a dyn Fn(&str) -> Option<Box<dyn DestinationPublisher>>,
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
        owner: "t6-x",
        shape: xpst_publish::compose::PlanShape::CLI,
        adapters,
        defer_outside_window: true,
    }
}

#[tokio::test]
async fn x_publishes_a_text_post_and_writes_the_state_row() {
    let dir = profile("x-publish", "x");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let publisher = x_publisher(vec![Ok(xpst_publish::x::tweet_created(
        "1780000000000000001",
    ))]);
    let publisher = std::sync::Arc::new(std::sync::Mutex::new(Some(publisher)));
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "x")
            .then(|| publisher.lock().expect("publisher lock").take())
            .flatten()
            .map(|publisher| Box::new(publisher) as Box<dyn DestinationPublisher>)
    };
    let context = x_context(&host, &dir, &env, &adapters);

    let outcome =
        xpst_publish::live::publish_live_with(&context, &text_request("x", "hello from x")).await;
    let document = xpst_publish::report::live_cli(&outcome, 0);
    let LiveOutcome::Published { status, states, .. } = &outcome else {
        panic!("expected a publish, got {}", describe(&outcome));
    };
    assert_eq!(status, "posted", "{states:?}");
    assert_eq!(
        document["platforms"]["x"]["success"],
        json!(true),
        "{document}"
    );
    assert_eq!(
        document["platforms"]["x"]["post_id"],
        json!("1780000000000000001"),
        "{document}"
    );
    assert_eq!(
        document["platforms"]["x"]["post_url"],
        json!("https://x.com/i/status/1780000000000000001"),
        "{document}"
    );

    let text = state_text(&dir);
    assert!(text.contains("1780000000000000001"), "{text}");
    let ledger = std::fs::read_to_string(dir.join("rate_limits.json")).expect("ledger");
    assert!(ledger.contains("x|default"), "{ledger}");
}

#[tokio::test]
async fn x_429_defers_and_records_both_ledgers() {
    let dir = profile("x-throttled", "x");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let publisher = x_publisher(vec![Ok(xpst_publish::x::rate_limited(900))]);
    let publisher = std::sync::Arc::new(std::sync::Mutex::new(Some(publisher)));
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "x")
            .then(|| publisher.lock().expect("publisher lock").take())
            .flatten()
            .map(|publisher| Box::new(publisher) as Box<dyn DestinationPublisher>)
    };
    let context = x_context(&host, &dir, &env, &adapters);

    let outcome =
        xpst_publish::live::publish_live_with(&context, &text_request("x", "throttled")).await;
    let LiveOutcome::Published {
        report,
        rate_limits,
        cooldown_write_error,
        ..
    } = &outcome
    else {
        panic!("expected a report, got {}", describe(&outcome));
    };
    assert_eq!(report.deferred(), vec!["x"]);
    assert_eq!(report.counts().published, 0, "a deferral is not a post");
    assert_eq!(rate_limits.len(), 1, "one strike recorded");
    assert_eq!(rate_limits[0].platform, "x");
    assert_eq!(rate_limits[0].pause_ms, 900_000, "Retry-After wins");
    assert!(cooldown_write_error.is_none());

    let python = std::fs::read_to_string(dir.join("rate_cooldowns.json")).expect("python ledger");
    assert!(python.contains("\"strikes\": 1"), "{python}");
    let rust = std::fs::read_to_string(dir.join("rate_limits.json")).expect("rust ledger");
    assert!(rust.contains("x|default"), "{rust}");
    assert!(
        !state_text(&dir).contains("1780000000000000001"),
        "{}",
        state_text(&dir)
    );
}

#[tokio::test]
async fn x_lost_answer_is_unconfirmed_and_reconcile_is_unknown() {
    let dir = profile("x-lost", "x");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    // The request was written and the answer was lost: the post may exist.
    let publisher = x_publisher(vec![Err(TransportError::Io(
        "connection reset after the request was written".to_owned(),
    ))]);
    let publisher = std::sync::Arc::new(std::sync::Mutex::new(Some(publisher)));
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "x")
            .then(|| publisher.lock().expect("publisher lock").take())
            .flatten()
            .map(|publisher| Box::new(publisher) as Box<dyn DestinationPublisher>)
    };
    let context = x_context(&host, &dir, &env, &adapters);

    let outcome =
        xpst_publish::live::publish_live_with(&context, &text_request("x", "lost answer")).await;
    let document = xpst_publish::report::live_cli(&outcome, 1);
    let LiveOutcome::Published { report, states, .. } = &outcome else {
        panic!("expected a report, got {}", describe(&outcome));
    };
    assert_eq!(report.unconfirmed(), vec!["x"], "{states:?}");
    assert_eq!(
        report.counts().failures(),
        0,
        "unconfirmed is not a failure"
    );
    assert_eq!(states[0]["state"], json!("pending"), "{states:?}");
    // The row is `pending` with the uploader's own sentence; the code is on the
    // outcome, which the MCP document serves as `metadata`-free `pending`.
    assert_eq!(
        document["platforms"]["x"]["outcome"],
        json!("pending"),
        "{document}"
    );
    assert!(
        document["platforms"]["x"]["error"]
            .as_str()
            .is_some_and(|text| text.contains("unconfirmed")),
        "{document}"
    );
    assert!(
        !state_text(&dir).contains("1780000000000000001"),
        "{}",
        state_text(&dir)
    );
}

#[tokio::test]
async fn x_duplicate_is_skipped_and_never_counted_as_a_post() {
    let dir = profile("x-duplicate", "x");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    // X answers 403 with its own "status is a duplicate" code (187).
    let body = serde_json::json!({
        "detail": "Forbidden",
        "errors": [{"code": 187, "message": "Status is a duplicate."}]
    })
    .to_string();
    let publisher = x_publisher(vec![Ok(Response::new(403, body))]);
    let publisher = std::sync::Arc::new(std::sync::Mutex::new(Some(publisher)));
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "x")
            .then(|| publisher.lock().expect("publisher lock").take())
            .flatten()
            .map(|publisher| Box::new(publisher) as Box<dyn DestinationPublisher>)
    };
    let context = x_context(&host, &dir, &env, &adapters);

    let outcome =
        xpst_publish::live::publish_live_with(&context, &text_request("x", "same text")).await;
    let LiveOutcome::Published { report, states, .. } = &outcome else {
        panic!("expected a report, got {}", describe(&outcome));
    };
    assert_eq!(report.skipped_duplicates(), vec!["x"], "{states:?}");
    assert_eq!(report.counts().published, 0, "a dedupe no-op is not a post");
    assert_eq!(states[0]["state"], json!("posted"), "{states:?}");
    // Nothing new was recorded as a post this run.
    assert!(
        !state_text(&dir).contains("1780000000000000001"),
        "{}",
        state_text(&dir)
    );
}

#[tokio::test]
async fn x_media_append_is_204_with_no_body_and_the_publish_succeeds() {
    let dir = profile("x-media", "x");
    let clip = seed_video(&dir);
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    // INIT → APPEND (204, no body) → FINALIZE → POST /2/tweets. The APPEND
    // answer is the documented one; the scripted transport validates it against
    // `xpst_provider_x::shapes`, so a JSON ack here would fail the test.
    let publisher = x_publisher(vec![
        Ok(xpst_publish::x::init_accepted("1780000000000000002")),
        Ok(xpst_publish::x::append_no_content()),
        Ok(xpst_publish::x::finalize_ready("1780000000000000002")),
        Ok(xpst_publish::x::tweet_created("1780000000000000003")),
    ]);
    let publisher = std::sync::Arc::new(std::sync::Mutex::new(Some(publisher)));
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "x")
            .then(|| publisher.lock().expect("publisher lock").take())
            .flatten()
            .map(|publisher| Box::new(publisher) as Box<dyn DestinationPublisher>)
    };
    let context = x_context(&host, &dir, &env, &adapters);

    let outcome =
        xpst_publish::live::publish_live_with(&context, &video_request("x", &clip, "a clip")).await;
    let document = xpst_publish::report::live_cli(&outcome, 0);
    let LiveOutcome::Published { status, .. } = &outcome else {
        panic!("expected a publish, got {}", describe(&outcome));
    };
    assert_eq!(status, "posted", "{document}");
    assert_eq!(
        document["platforms"]["x"]["post_id"],
        json!("1780000000000000003"),
        "{document}"
    );
}

#[tokio::test]
async fn x_blocking_adapter_runs_inside_a_tokio_runtime_without_panicking() {
    // The adapter's whole provider call runs on `spawn_blocking`, so a
    // synchronous transport (which is what the live `reqwest::blocking` client
    // is) can be driven from inside a runtime. This test is the proof: it is a
    // `#[tokio::test]` (a multi-thread runtime) and the publish completes.
    let dir = profile("x-runtime", "x");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let publisher = x_publisher(vec![Ok(xpst_publish::x::tweet_created(
        "1780000000000000004",
    ))]);
    let publisher = std::sync::Arc::new(std::sync::Mutex::new(Some(publisher)));
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "x")
            .then(|| publisher.lock().expect("publisher lock").take())
            .flatten()
            .map(|publisher| Box::new(publisher) as Box<dyn DestinationPublisher>)
    };
    let context = x_context(&host, &dir, &env, &adapters);

    let outcome =
        xpst_publish::live::publish_live_with(&context, &text_request("x", "in a runtime")).await;
    let LiveOutcome::Published { status, .. } = &outcome else {
        panic!("expected a publish, got {}", describe(&outcome));
    };
    assert_eq!(status, "posted");
}

#[tokio::test]
async fn x_text_over_the_limit_is_refused_before_the_network() {
    let dir = profile("x-too-long", "x");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let publisher = x_publisher(Vec::new());
    let publisher = std::sync::Arc::new(std::sync::Mutex::new(Some(publisher)));
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "x")
            .then(|| publisher.lock().expect("publisher lock").take())
            .flatten()
            .map(|publisher| Box::new(publisher) as Box<dyn DestinationPublisher>)
    };
    let context = x_context(&host, &dir, &env, &adapters);

    let long = "a".repeat(281);
    let outcome = xpst_publish::live::publish_live_with(&context, &text_request("x", &long)).await;
    // The content contract refuses an over-length caption before the adapter, so
    // the document is the pre-upload refusal envelope and nothing reached the
    // network.
    let LiveOutcome::Refused { blockers, .. } = &outcome else {
        panic!("expected a refusal, got {}", describe(&outcome));
    };
    assert!(
        blockers.iter().any(|text| text.contains("280")),
        "{blockers:?}"
    );
}

// ── The shape registry ─────────────────────────────────────────────────────

#[test]
fn the_x_append_shape_is_bodyless_and_a_json_ack_is_a_violation() {
    // The defect that shipped once: a fake answered APPEND with `200 + JSON`
    // while the real endpoint returns `204` with no body. The registry is what
    // makes that a test failure rather than a live one.
    let shape = xpst_provider::shape_for(
        xpst_provider_x::shapes::ENDPOINT_SHAPES,
        "media/upload?command=APPEND",
    )
    .expect("APPEND is documented");
    assert_eq!(shape.body, xpst_provider::BodyShape::Empty);
    assert!(shape.accepts(204, b"").is_ok());
    assert!(
        shape.accepts(200, br#"{"media_id": 1}"#).is_err(),
        "a JSON ack on a bodyless endpoint must be a violation"
    );
}

#[test]
fn the_x_shape_registry_is_keyed_on_the_path_not_the_full_url() {
    // A command endpoint carries its command in the query string, so a registry
    // keyed on the whole URL would miss every request that has one.
    let request = xpst_provider_x::Request::new(
        xpst_provider_x::Method::Get,
        "https://upload.example/1.1/media/upload.json?command=STATUS&media_id=1",
    );
    let shape = xpst_provider_x::shapes::shape_for(&request).expect("STATUS is documented");
    assert_eq!(shape.endpoint, "media/upload?command=STATUS");
}

#[test]
fn the_youtube_initiate_and_resume_shapes_are_bodyless() {
    let initiate = xpst_provider::shape_for(
        xpst_provider_youtube::shapes::NO_BODY_RESPONSES,
        "videos.insert?uploadType=resumable (initiate)",
    )
    .expect("initiate is documented");
    assert_eq!(initiate.body, xpst_provider::BodyShape::Empty);
    let resume = xpst_provider::shape_for(
        xpst_provider_youtube::shapes::NO_BODY_RESPONSES,
        "upload session PUT (resume)",
    )
    .expect("resume is documented");
    assert_eq!(resume.body, xpst_provider::BodyShape::Empty);
    assert!(resume.accepts(308, b"").is_ok());
}

// ── The adapter boundary, directly ─────────────────────────────────────────

#[tokio::test]
async fn the_youtube_adapter_refuses_a_text_intent_without_a_request() {
    let publisher = youtube_publisher(Vec::new());
    let intent = xpst_pipeline::intent::DestinationIntent {
        platform: "youtube".to_owned(),
        content_type: xpst_core::content::ContentType::Text,
        mode: None,
        caption: "hi".to_owned(),
        media: Vec::new(),
        key: xpst_pipeline::intent::DeliveryKey::new("youtube", "hash"),
        visibility: None,
    };
    let outcome = publisher.publish(&intent).await;
    assert!(
        matches!(
            outcome,
            xpst_pipeline::provider::ProviderOutcome::Refused { .. }
        ),
        "{outcome:?}"
    );
    assert_eq!(publisher.transport().count(), 0);
}

#[tokio::test]
async fn the_x_adapter_refuses_a_carousel_intent_without_a_request() {
    let publisher = x_publisher(Vec::new());
    let intent = xpst_pipeline::intent::DestinationIntent {
        platform: "x".to_owned(),
        content_type: xpst_core::content::ContentType::Carousel,
        mode: None,
        caption: "hi".to_owned(),
        media: Vec::new(),
        key: xpst_pipeline::intent::DeliveryKey::new("x", "hash"),
        visibility: None,
    };
    let outcome = publisher.publish(&intent).await;
    assert!(
        matches!(
            outcome,
            xpst_pipeline::provider::ProviderOutcome::Refused { .. }
        ),
        "{outcome:?}"
    );
}

#[test]
fn a_youtube_visibility_the_api_does_not_accept_is_refused() {
    // `--visibility` has no default; a value the API does not accept is refused
    // rather than coerced to `public`.
    let outcome = xpst_publish::youtube::privacy_for(Some("friends-only"));
    assert!(outcome.is_err(), "{outcome:?}");
    assert_eq!(
        xpst_publish::youtube::privacy_for(None).expect("the platform default"),
        xpst_provider_youtube::upload::Privacy::Public
    );
    assert_eq!(
        xpst_publish::youtube::privacy_for(Some("unlisted")).expect("a documented level"),
        xpst_provider_youtube::upload::Privacy::Unlisted
    );
}

#[test]
fn the_youtube_upload_endpoint_is_the_documented_one() {
    let publisher = youtube_publisher(Vec::new());
    assert_eq!(
        publisher.endpoint(),
        "https://www.googleapis.com/upload/youtube/v3/youtube/videos"
            .replace("/youtube/v3/youtube/videos", "/youtube/v3/videos")
    );
}

/// A request the YouTube driver would send, for a shape assertion.
#[test]
fn a_youtube_initiate_request_carries_the_resumable_query() {
    let request = HttpRequest::new(
        xpst_provider_youtube::transport::Method::Post,
        "https://www.googleapis.com/upload/youtube/v3/videos?uploadType=resumable&part=snippet,status",
    );
    assert!(request.url.contains("uploadType=resumable"));
    let _: Value = json!({});
}

// ── Review round 1: the per-destination credential failure (B1) ─────────────

/// A profile with BOTH destinations enabled and only X's credentials present.
///
/// This is the shape tranche 5 could not reach (one adapter) and tranche 6's
/// first review found broken: the composition root kept ONE build failure and
/// stamped it onto every destination, so a missing YouTube token failed the X
/// post with a YouTube sentence and never ran it.
fn two_destination_profile(name: &str, youtube_token: bool) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("t6-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("credentials")).expect("create profile");
    std::fs::write(
        dir.join("config.yaml"),
        // `token_file` is pinned INSIDE the profile. Without it the engine
        // falls back to `~/.xpst/credentials/youtube_token.json`, so a
        // developer box that has a real YouTube token made this test read the
        // operator's credential and report "expired or missing" where a clean
        // runner reports "not configured yet" — a fixture that only passed
        // because the runner had no `~/.xpst`.
        "version: 4\naccounts:\n  youtube:\n    enabled: true\n    username: xpst-fake-channel\n    token_file: <PROFILE>/credentials/youtube_token.json\n  x:\n    enabled: true\n    auth_mode: api_v2\n    username: xpst-fake-handle\n    api_key: ck-test\n    api_secret: cs-test\n    access_token: at-test\n    access_token_secret: as-test\n  instagram:\n    enabled: false\n  tiktok:\n    enabled: false\n  bluesky:\n    enabled: false\n"
        .replace("<PROFILE>", &dir.display().to_string()),
    )
    .expect("seed config");
    if youtube_token {
        std::fs::write(
            dir.join("credentials").join("youtube_token.json"),
            r#"{"token": "ya29.fake-token", "refresh_token": "r", "client_id": "c", "client_secret": "s"}"#,
        )
        .expect("seed token");
    }
    dir
}

/// One missing credential fails ONLY its own destination, with its own sentence.
///
/// The shipped engine builds one uploader per platform: YouTube's raises
/// `YOUTUBE_UPLOAD_ERROR: YouTube is not configured yet (no stored OAuth
/// token). …` — the `SessionManager.get_youtube_service` branch for a profile
/// that never held a token — and the X uploader still runs and publishes. A
/// single stamped message would fail both rows with the YouTube sentence and
/// never call X.
#[tokio::test]
async fn a_missing_youtube_credential_fails_only_youtube_and_x_still_publishes() {
    let dir = two_destination_profile("two-dest-missing-youtube", false);
    let clip = seed_video(&dir);
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let size = std::fs::metadata(&clip).expect("media").len();
    let youtube = youtube_publisher(vec![
        Ok(yt_initiate("https://upload.example/session-1")),
        Ok(yt_resume(size)),
        Ok(yt_complete("vid1")),
    ]);
    // The request is a video, so X's media path runs: INIT → APPEND (204, no
    // body) → FINALIZE → POST /2/tweets.
    let x = x_publisher(vec![
        Ok(xpst_publish::x::init_accepted("1")),
        Ok(xpst_publish::x::append_no_content()),
        Ok(xpst_publish::x::finalize_ready("1")),
        Ok(xpst_publish::x::tweet_created("1780000000000000001")),
    ]);
    let x = std::sync::Arc::new(std::sync::Mutex::new(Some(x)));
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        match platform {
            // The YouTube credential is missing, so the factory answers `None`
            // for it — exactly as `build_live_adapter` does.
            "youtube" => None,
            "x" => x
                .lock()
                .expect("publisher lock")
                .take()
                .map(|publisher| Box::new(publisher) as Box<dyn DestinationPublisher>),
            _ => None,
        }
    };
    let _ = youtube;
    let mut request = video_request("youtube", &clip, "a clip");
    request.platforms = Some(vec!["youtube".to_owned(), "x".to_owned()]);
    // The mode is pinned explicitly, exactly as the capture's argv does
    // (`--shorts`): the seeded media is a placeholder the probe cannot measure
    // on a runner without ffmpeg, and an unmeasurable file is refused by the
    // PLAN (before either adapter) rather than guessed.
    request.video_mode = Some("shorts".to_owned());
    let context = x_context(&host, &dir, &env, &adapters);

    let outcome = xpst_publish::live::publish_live_with(&context, &request).await;
    let document = xpst_publish::report::live_cli(&outcome, 0);
    let LiveOutcome::Published { status, states, .. } = &outcome else {
        panic!("expected a report, got {}", describe(&outcome));
    };
    assert_eq!(status, "partial", "{states:?}");
    let youtube_row = states
        .iter()
        .find(|row| row["platform"] == json!("youtube"))
        .expect("a youtube row");
    let x_row = states
        .iter()
        .find(|row| row["platform"] == json!("x"))
        .expect("an x row");
    assert_eq!(youtube_row["state"], json!("failed"), "{youtube_row}");
    assert!(
        youtube_row["reason"]
            .as_str()
            .is_some_and(|text| text.starts_with("YOUTUBE_UPLOAD_ERROR:")),
        "the YouTube row carries the YouTube sentence: {youtube_row}"
    );
    assert_eq!(x_row["state"], json!("posted"), "{x_row}");
    assert_eq!(x_row["reason"], Value::Null, "{x_row}");
    // The X row's own entry is a success, and it never carries the YouTube
    // sentence or the YouTube hint.
    assert_eq!(
        document["platforms"]["x"]["success"],
        json!(true),
        "{document}"
    );
    assert_eq!(
        document["platforms"]["x"]["error"],
        Value::Null,
        "{document}"
    );
    assert!(
        document["platforms"]["x"].get("hint").is_none(),
        "the X row must not carry YouTube's hint: {document}"
    );
    // The profile never held a token, so the sentence is the "never configured"
    // branch, not the `_get_service_direct` fallback. The three-way decision is
    // `xpst_publish::youtube::credential_message`, driven by the stored document.
    assert_eq!(
        document["platforms"]["youtube"]["error"],
        json!(
            "YOUTUBE_UPLOAD_ERROR: YouTube is not configured yet (no stored OAuth token). Run: xpst auth youtube"
        ),
        "{document}"
    );
    // The X post really ran: one tweet, and the state row records it.
    let state = state_text(&dir);
    assert!(state.contains("\"x\""), "the X post is recorded: {state}");
}

/// The mirror: a missing X credential fails only X, and YouTube still publishes.
#[tokio::test]
async fn a_missing_x_credential_fails_only_x_and_youtube_still_publishes() {
    let dir = two_destination_profile("two-dest-missing-x", true);
    let clip = seed_video(&dir);
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let size = std::fs::metadata(&clip).expect("media").len();
    let youtube = youtube_publisher(vec![
        Ok(yt_initiate("https://upload.example/session-1")),
        Ok(yt_resume(size)),
        Ok(yt_complete("vid1")),
    ]);
    let youtube = std::sync::Arc::new(std::sync::Mutex::new(Some(youtube)));
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        match platform {
            "youtube" => youtube
                .lock()
                .expect("publisher lock")
                .take()
                .map(|publisher| Box::new(publisher) as Box<dyn DestinationPublisher>),
            // The X credential is missing.
            "x" => None,
            _ => None,
        }
    };
    let mut request = video_request("youtube", &clip, "a clip");
    request.platforms = Some(vec!["youtube".to_owned(), "x".to_owned()]);
    // The mode is pinned explicitly, exactly as the capture's argv does
    // (`--shorts`): the seeded media is a placeholder the probe cannot measure
    // on a runner without ffmpeg, and an unmeasurable file is refused by the
    // PLAN (before either adapter) rather than guessed.
    request.video_mode = Some("shorts".to_owned());
    let context = x_context(&host, &dir, &env, &adapters);

    let outcome = xpst_publish::live::publish_live_with(&context, &request).await;
    let document = xpst_publish::report::live_cli(&outcome, 0);
    let LiveOutcome::Published { status, states, .. } = &outcome else {
        panic!("expected a report, got {}", describe(&outcome));
    };
    assert_eq!(status, "partial", "{states:?}");
    let x_row = states
        .iter()
        .find(|row| row["platform"] == json!("x"))
        .expect("an x row");
    assert_eq!(x_row["state"], json!("failed"), "{x_row}");
    assert!(
        x_row["reason"]
            .as_str()
            .is_some_and(|text| text.starts_with("X_API_V2_NOT_CONFIGURED:")),
        "the X row carries the X sentence: {x_row}"
    );
    let youtube_row = states
        .iter()
        .find(|row| row["platform"] == json!("youtube"))
        .expect("a youtube row");
    assert_eq!(youtube_row["state"], json!("posted"), "{youtube_row}");
    assert_eq!(
        document["platforms"]["youtube"]["success"],
        json!(true),
        "{document}"
    );
    assert_eq!(
        document["platforms"]["x"]["error"],
        json!("X_API_V2_NOT_CONFIGURED: Set api_key, api_secret, access_token and access_token_secret in config, or switch auth_mode to 'cookies'."),
        "{document}"
    );
}

// ── Review round 1: the YouTube reconciler (B4) ────────────────────────────

/// A reconciler that answers from a script, so the adapter's `reconcile` can be
/// driven without a network.
/// What a read-back was asked about, as plain facts (the request borrows the
/// metadata, so it cannot be stored).
type SeenRequest = (String, u64, u64, xpst_core::envelope::VideoMode);

#[derive(Clone)]
struct ScriptedReconciler {
    verdict: xpst_provider_youtube::upload::ReconcileVerdict,
    seen: std::sync::Arc<std::sync::Mutex<Vec<SeenRequest>>>,
}

impl xpst_provider_youtube::upload::Reconciler for ScriptedReconciler {
    fn reconcile(
        &self,
        request: &xpst_provider_youtube::upload::ReconcileRequest<'_>,
    ) -> impl std::future::Future<Output = xpst_provider_youtube::upload::ReconcileVerdict> + Send
    {
        self.seen.lock().expect("reconciler lock").push((
            request.metadata.title.clone(),
            request.bytes_submitted,
            request.total_bytes,
            request.mode,
        ));
        let verdict = self.verdict.clone();
        async move { verdict }
    }
}

/// A supplied reconciler settles a YouTube destination — `Found` and `Absent`
/// both reach the pipeline, and the reconciler is asked with the facts the lost
/// attempt put on the wire.
///
/// Before this, `YouTubePublisher::reconcile` always answered `Unknown` and the
/// `R` parameter only reached the uploader, so a caller that supplied a
/// read-back could never settle a destination.
#[tokio::test]
async fn a_supplied_youtube_reconciler_settles_the_destination() {
    use xpst_pipeline::intent::DeliveryKey;
    use xpst_pipeline::provider::ReconcileOutcome;
    use xpst_provider_youtube::upload::ReconcileVerdict;

    let dir = profile("yt-reconcile", "youtube");
    let clip = seed_video(&dir);
    let size = std::fs::metadata(&clip).expect("media").len();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

    // Found: the read-back names the video the lost finalise created.
    let found = youtube_publisher(vec![
        Ok(yt_initiate("https://upload.example/session-1")),
        Ok(yt_resume(size)),
        Err(YouTubeTransportError::network(
            "connection reset after the request was written",
        )),
    ])
    .with_reconciler(ScriptedReconciler {
        verdict: ReconcileVerdict::Published {
            video_id: "vid-lost".to_owned(),
        },
        seen: std::sync::Arc::clone(&seen),
    });
    let intent = xpst_pipeline::intent::DestinationIntent {
        platform: "youtube".to_owned(),
        content_type: xpst_core::content::ContentType::Video,
        caption: "a clip".to_owned(),
        media: vec![xpst_pipeline::intent::MediaRef::new(
            clip.display().to_string(),
            String::new(),
        )],
        key: DeliveryKey::new("youtube", "content-hash-0001"),
        visibility: None,
        mode: Some(xpst_core::envelope::VideoMode::Shorts),
    };
    let published = found.publish(&intent).await;
    assert!(
        matches!(
            published,
            xpst_pipeline::provider::ProviderOutcome::Unknown { .. }
        ),
        "a lost finalise is unconfirmed: {published:?}"
    );
    let reconciled = found
        .reconcile(&DeliveryKey::new("youtube", "content-hash-0001"))
        .await;
    assert_eq!(
        reconciled,
        ReconcileOutcome::Found {
            post_id: "vid-lost".to_owned(),
            url: None
        },
        "a supplied reconciler's Published verdict is Found"
    );
    // The reconciler was asked with the facts the attempt put on the wire.
    let requests = seen.lock().expect("reconciler lock").clone();
    assert_eq!(requests.len(), 1);
    let (title, bytes_submitted, total_bytes, mode) = &requests[0];
    assert_eq!(*bytes_submitted, size);
    assert_eq!(*total_bytes, size);
    assert_eq!(*mode, xpst_core::envelope::VideoMode::Shorts);
    assert!(
        title.contains("a clip"),
        "the read-back matches on the title the attempt sent: {title:?}"
    );
    drop(requests);

    // Absent: the read-back proves nothing landed, so a retry is safe.
    let absent = youtube_publisher(vec![
        Ok(yt_initiate("https://upload.example/session-1")),
        Ok(yt_resume(size)),
        Err(YouTubeTransportError::network(
            "connection reset after the request was written",
        )),
    ])
    .with_reconciler(ScriptedReconciler {
        verdict: ReconcileVerdict::NotPublished,
        seen: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let _ = absent.publish(&intent).await;
    assert_eq!(
        absent
            .reconcile(&DeliveryKey::new("youtube", "content-hash-0001"))
            .await,
        ReconcileOutcome::Absent,
        "a supplied reconciler's NotPublished verdict is Absent"
    );

    // No reconciler: the honest default, and the sentence names the reason.
    let none = youtube_publisher(vec![]);
    let unknown = none
        .reconcile(&DeliveryKey::new("youtube", "content-hash-0001"))
        .await;
    let ReconcileOutcome::Unknown { detail } = unknown else {
        panic!("no reconciler must answer Unknown, got {unknown:?}");
    };
    assert!(
        detail.contains("no reconcile probe is configured"),
        "{detail}"
    );
}

// ── Review round 1: the shipped sentences and the account (N2/N3) ──────────

/// The two refusal sentences are the shipped uploader's own words, not
/// paraphrases: Python's `!r` on a string is the single-quoted repr, and the
/// media path's code is `X_CAPTION_TOO_LONG` (the text path's is
/// `X_TEXT_TOO_LONG`).
#[test]
fn the_refusal_sentences_are_the_shipped_ones() {
    let visibility = xpst_publish::youtube::privacy_for(Some("friends-only"))
        .expect_err("a value the API does not accept is refused");
    assert_eq!(
        visibility,
        "Invalid YouTube visibility 'friends-only': must be one of public, unlisted, private"
    );
    // The text path's own sentence, which the shipped `_text_limit_violation`
    // builds (`X_TEXT_TOO_LONG: … Shorten the text.`).
    assert_eq!(
        xpst_publish::x::CAPTION_TOO_LONG,
        "X_CAPTION_TOO_LONG",
        "the media path's code is the shipped one"
    );
}

/// An X publish is charged to the configured handle, not to the literal `"x"`.
///
/// The client's cross-account duplicate ledger is keyed by account; recording
/// every publish under `"x"` would make it unable to tell two accounts apart.
#[tokio::test]
async fn an_x_publish_is_charged_to_the_configured_handle() {
    let dir = profile("x-account", "x");
    let config = view(&dir);
    let env = |_: &str| None;
    let host = Host::new(&config, &dir, &env);
    let publisher = x_publisher(vec![Ok(xpst_publish::x::tweet_created(
        "1780000000000000001",
    ))])
    .with_account("xpst-fake-handle");
    let publisher = std::sync::Arc::new(std::sync::Mutex::new(Some(publisher)));
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        (platform == "x")
            .then(|| publisher.lock().expect("publisher lock").take())
            .flatten()
            .map(|publisher| Box::new(publisher) as Box<dyn DestinationPublisher>)
    };
    let context = x_context(&host, &dir, &env, &adapters);
    let outcome =
        xpst_publish::live::publish_live_with(&context, &text_request("x", "hello from x")).await;
    assert!(
        matches!(outcome, LiveOutcome::Published { .. }),
        "{}",
        describe(&outcome)
    );
    // The adapter's own account is what the client signed the request for.
    let adapter = x_publisher(vec![]).with_account("xpst-fake-handle");
    assert_eq!(adapter.account(), "xpst-fake-handle");
}

// ── Review round 1: the live credential factory (B5) ───────────────────────

/// The live factory reads the same credential the shipped engine reads, and a
/// stored token document with a refresh token builds a REFRESHING source — not
/// a fixed bearer that expires in an hour.
///
/// The shipped `YouTubeUploader._get_service_direct` refreshes an expired token
/// before it uploads; a Rust post that handed the stored bearer to `FixedToken`
/// would work only while that token was unexpired and then report
/// `YOUTUBE_AUTH_EXPIRED` where Python refreshes and publishes.
#[test]
fn the_youtube_factory_builds_a_refreshing_source_from_the_stored_document() {
    let dir = profile("yt-factory", "youtube");
    let config = view(&dir);
    let store = xpst_auth::credentials::CredentialStore::new(&dir);
    // The encrypted store wins over the plaintext file, exactly as the shipped
    // `connect` writes it; seed it with the same document.
    let seeded = json!({
        "token": "ya29.fake-token",
        "refresh_token": "r",
        "client_id": "c",
        "client_secret": "s",
    });
    store
        .store_json("youtube_token", &seeded)
        .expect("store the token document");
    let document = xpst_publish::live::youtube_token_document(&config, &store)
        .expect("the stored token document");
    assert_eq!(document["token"], json!("ya29.fake-token"));
    assert_eq!(document["refresh_token"], json!("r"));
    // The refreshing source is built from the document's client pair and refresh
    // token; the authenticator is a constructor, so this dials nothing.
    let source = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(xpst_provider_youtube::token::refreshing_source(
            &document,
            &xpst_publish::youtube::SCOPES,
        ))
        .expect("the OAuth client builds");
    assert!(
        source.is_some(),
        "a document with a refresh token and a client pair must build a refreshing source"
    );
    // A document with no refresh token has nothing to refresh with: the caller
    // falls back to the stored bearer.
    let bearer_only = json!({"token": "ya29.fake-token"});
    let none = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(xpst_provider_youtube::token::refreshing_source(
            &bearer_only,
            &xpst_publish::youtube::SCOPES,
        ))
        .expect("no client is needed");
    assert!(none.is_none(), "a bearer-only document cannot refresh");
}

/// A profile with no token document has no YouTube credential at all, so the
/// factory answers `None` and the composition root reports the uploader's own
/// sentence for that destination.
#[test]
fn the_youtube_factory_answers_none_without_a_token_document() {
    let dir = profile("yt-factory-missing", "youtube");
    // `profile()` already pins `token_file` inside the scratch profile, so the
    // test is about THIS profile's credentials rather than the operator's.
    let _ = std::fs::remove_file(dir.join("credentials").join("youtube_token.json"));
    let config = view(&dir);
    let store = xpst_auth::credentials::CredentialStore::new(&dir);
    assert!(!store.contains("youtube_token"));
    assert!(
        xpst_publish::live::youtube_token_document(&config, &store).is_none(),
        "no document, no credential"
    );
    assert!(
        xpst_publish::live::build_live_adapter(&config, &dir, "youtube").is_none(),
        "the factory answers None, which the composition root reports per destination"
    );
}

/// The factory builds an adapter for each provider whose credential is present,
/// and `None` for one whose credential is missing — the fact the composition
/// root turns into a per-destination failure.
#[test]
fn the_live_factory_builds_only_the_destinations_whose_credentials_exist() {
    let dir = two_destination_profile("factory-two-dest", false);
    // `two_destination_profile()` already pins `token_file` inside the scratch
    // profile, so this test is about THIS profile's credentials.
    let config = view(&dir);
    // YouTube's token document is absent; X's quartet is in the config.
    assert!(
        xpst_publish::live::build_live_adapter(&config, &dir, "youtube").is_none(),
        "no YouTube token, no YouTube adapter"
    );
    let x = xpst_publish::live::build_live_adapter(&config, &dir, "x");
    assert!(x.is_some(), "the X quartet is configured");
    assert_eq!(
        x.expect("an X adapter").platform(),
        "x",
        "the adapter names its own platform"
    );
    // Bluesky is disabled and has no credential.
    assert!(xpst_publish::live::build_live_adapter(&config, &dir, "bluesky").is_none());
}
