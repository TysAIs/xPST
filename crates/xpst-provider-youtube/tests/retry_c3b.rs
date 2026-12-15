//! M1.3 chunk 3b (§5.2.1, H-02, H-05, H-06, §5.4.2, §5.4.4), driven
//! against a scripted FakeTransport in the style of `retry_c3.rs`.
//! Offline only: no socket is opened and the sleeper never spends a delay.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use xpst_core::envelope::VideoMode;
use xpst_provider_youtube::token::{AccessToken, TokenError, TokenSource};
use xpst_provider_youtube::transport::{
    HttpRequest, HttpResponse, MemoryMedia, Transport, TransportError,
};
use xpst_provider_youtube::upload::{
    classify_response, content_type_for_name, has_shorts_marker, jitter_max, jitter_mid,
    jitter_min, parse_range_next_offset, FailureClass, PlanError, ResponseKind, RetryPolicy,
    Sleeper, UploadPlan, Uploader, VideoMetadata, CODE_INVALID_CHARACTERS, CODE_MEDIA_EMPTY,
    CODE_MEDIA_TOO_LARGE, CODE_QUOTA_EXCEEDED, CODE_TAGS_TOO_LONG, CODE_TITLE_EMPTY,
    MAX_MEDIA_BYTES,
};

#[derive(Debug)]
enum Replay {
    Response(HttpResponse),
    Failure(TransportError),
}

#[derive(Default)]
struct FakeTransport {
    script: Mutex<VecDeque<Replay>>,
    sent: Mutex<Vec<HttpRequest>>,
}

impl FakeTransport {
    fn scripted(steps: Vec<Replay>) -> Self {
        Self {
            script: Mutex::new(steps.into()),
            sent: Mutex::new(Vec::new()),
        }
    }
    fn requests(&self) -> Vec<HttpRequest> {
        self.sent.lock().expect("transport lock").clone()
    }
}

impl Transport for FakeTransport {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, TransportError>> + Send {
        self.sent.lock().expect("transport lock").push(request);
        let next = self
            .script
            .lock()
            .expect("script lock")
            .pop_front()
            .unwrap_or_else(|| Replay::Failure(TransportError::fatal("script exhausted")));
        async move {
            match next {
                Replay::Response(r) => Ok(r),
                Replay::Failure(e) => Err(e),
            }
        }
    }
}

#[derive(Default)]
struct RecordingSleeper {
    slept: Mutex<Vec<Duration>>,
}
impl Sleeper for RecordingSleeper {
    fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send {
        self.slept.lock().expect("sleeper lock").push(duration);
        async {}
    }
}

/// A token source whose refresh grant hands out a *different* token and
/// counts how often it was forced.
struct RefreshingToken {
    refreshes: Mutex<u32>,
}
impl RefreshingToken {
    fn new() -> Self {
        Self {
            refreshes: Mutex::new(0),
        }
    }
    fn refreshes(&self) -> u32 {
        *self.refreshes.lock().expect("token lock")
    }
}
impl TokenSource for RefreshingToken {
    fn access_token(&self) -> impl Future<Output = Result<AccessToken, TokenError>> + Send {
        async move { Ok(AccessToken::new("ya29.old", None)) }
    }
    fn force_refresh(&self) -> impl Future<Output = Result<AccessToken, TokenError>> + Send {
        *self.refreshes.lock().expect("token lock") += 1;
        async move { Ok(AccessToken::new("ya29.new", None)) }
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime")
        .block_on(future)
}

const SESSION: &str = "https://upload.example/videos?uploadType=resumable&upload_id=S1";
fn initiated() -> Replay {
    Replay::Response(HttpResponse::new(200).with_header("Location", SESSION))
}
fn incomplete(range: &str) -> Replay {
    Replay::Response(HttpResponse::new(308).with_header("Range", range))
}
fn created(id: &str) -> Replay {
    Replay::Response(
        HttpResponse::new(200)
            .with_header("Content-Type", "application/json")
            .with_body(format!(r#"{{"kind":"youtube#video","id":"{id}"}}"#).into_bytes()),
    )
}
fn unauthorized() -> Replay {
    Replay::Response(HttpResponse::new(401))
}

fn fast_policy() -> RetryPolicy {
    RetryPolicy {
        max_attempts: 3,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(10),
        max_retry_after: Duration::from_secs(300),
    }
}

fn plan(total: u64) -> UploadPlan {
    UploadPlan::new(
        VideoMode::Long,
        VideoMetadata::from_caption("A test video", VideoMode::Long).expect("caption fits"),
        total,
    )
    .expect("plan builds")
    .with_chunk_size(256 * 1024)
    .expect("aligned chunk size")
}

// ---------------------------------------------------------------------------
// Item 1: strict Range parsing
// ---------------------------------------------------------------------------

#[test]
fn range_parsing_is_case_insensitive_and_requires_start_zero() {
    assert_eq!(parse_range_next_offset("Bytes=0-99", 1000), Some(100));
    assert_eq!(parse_range_next_offset("BYTES=0-0", 100), Some(1));
    assert_eq!(parse_range_next_offset("bytes=1024-2047", 4096), None);
    // An end at or past the total is a protocol anomaly: clamped to total.
    assert_eq!(parse_range_next_offset("bytes=0-2000", 1000), Some(1000));
    assert_eq!(parse_range_next_offset("bytes=0-999", 1000), Some(1000));
}

// ---------------------------------------------------------------------------
// Item 2: injectable jitter, deterministic under injection
// ---------------------------------------------------------------------------

#[test]
fn jitter_is_deterministic_under_injection() {
    let policy = RetryPolicy {
        max_attempts: 5,
        base_delay: Duration::from_millis(100),
        max_delay: Duration::from_secs(10),
        max_retry_after: Duration::from_secs(300),
    };
    // Attempt 2 -> exponential 200 ms; the band is [150, 250].
    assert_eq!(
        policy.backoff_with(2, jitter_min),
        Duration::from_millis(150)
    );
    assert_eq!(
        policy.backoff_with(2, jitter_mid),
        Duration::from_millis(200)
    );
    assert_eq!(
        policy.backoff_with(2, jitter_max),
        Duration::from_millis(250)
    );
    // Cap stays exact under every injection.
    assert_eq!(policy.backoff_with(60, jitter_max), Duration::from_secs(10));
}

// ---------------------------------------------------------------------------
// Item 3: rewinds do not consume the shared failures budget
// ---------------------------------------------------------------------------

#[test]
fn rewinds_do_not_consume_the_failures_budget() {
    let total = 512 * 1024u64;
    let transport = FakeTransport::scripted(vec![
        initiated(),
        incomplete("bytes=0-262143"),
        incomplete("bytes=0-131071"),
        incomplete("bytes=0-65535"),
        incomplete("bytes=0-262143"),
        created("rewound001"),
    ]);
    let sleeper = RecordingSleeper::default();
    let token = RefreshingToken::new();
    let media = MemoryMedia::zeroed(total);
    // max_attempts = 2: two rewinds on the old shared counter would have
    // aborted the upload; on their own budget they are just slow progress.
    let policy = RetryPolicy {
        max_attempts: 2,
        ..fast_policy()
    };
    let uploader = Uploader::new(&transport, &token, &sleeper).with_policy(policy);
    let outcome = block_on(uploader.upload(&media, &plan(total))).expect("rewinds tolerated");
    assert_eq!(outcome.video_id, "rewound001");
    assert_eq!(transport.requests().len(), 6);
}

// ---------------------------------------------------------------------------
// Item 4: force_refresh single-401 retry
// ---------------------------------------------------------------------------

#[test]
fn open_session_retries_once_on_401_with_the_refreshed_token() {
    let total = 1024u64;
    let transport =
        FakeTransport::scripted(vec![unauthorized(), initiated(), created("auth000001")]);
    let sleeper = RecordingSleeper::default();
    let token = RefreshingToken::new();
    let media = MemoryMedia::zeroed(total);
    let uploader = Uploader::new(&transport, &token, &sleeper).with_policy(fast_policy());
    let outcome = block_on(uploader.upload(&media, &plan(total))).expect("refresh rescues");
    assert_eq!(outcome.video_id, "auth000001");
    assert_eq!(token.refreshes(), 1, "exactly one force_refresh");
    let requests = transport.requests();
    assert_eq!(
        requests[1].header("Authorization"),
        Some("Bearer ya29.new"),
        "the retried initiation carries the refreshed token"
    );
}

#[test]
fn a_second_401_settles_needs_reauth() {
    let total = 1024u64;
    let transport = FakeTransport::scripted(vec![unauthorized(), unauthorized()]);
    let sleeper = RecordingSleeper::default();
    let token = RefreshingToken::new();
    let media = MemoryMedia::zeroed(total);
    let uploader = Uploader::new(&transport, &token, &sleeper).with_policy(fast_policy());
    let failure = block_on(uploader.upload(&media, &plan(total))).expect_err("second 401 final");
    assert_eq!(failure.class, FailureClass::NeedsReauth);
    assert_eq!(token.refreshes(), 1);
}

#[test]
fn chunk_loop_retries_once_on_401() {
    let total = 1024u64;
    let transport =
        FakeTransport::scripted(vec![initiated(), unauthorized(), created("chunk00401")]);
    let sleeper = RecordingSleeper::default();
    let token = RefreshingToken::new();
    let media = MemoryMedia::zeroed(total);
    let uploader = Uploader::new(&transport, &token, &sleeper).with_policy(fast_policy());
    let outcome = block_on(uploader.upload(&media, &plan(total))).expect("chunk 401 retried");
    assert_eq!(outcome.video_id, "chunk00401");
    assert_eq!(token.refreshes(), 1);
}

// ---------------------------------------------------------------------------
// Item 5: metadata strictness
// ---------------------------------------------------------------------------

#[test]
fn metadata_strictness_refusals() {
    // Empty title: refused, never fabricated.
    let error =
        VideoMetadata::from_caption("   \nbody", VideoMode::Long).expect_err("empty title refused");
    assert_eq!(error.code(), CODE_TITLE_EMPTY);

    // CR is stripped before measuring/serialising.
    let metadata = VideoMetadata::from_caption("Title\r\nBody\r\nMore", VideoMode::Long)
        .expect("caption fits");
    assert_eq!(metadata.title, "Title");
    assert!(!metadata.description.contains('\r'));

    // Angle brackets refused in title and description.
    let mut bad = VideoMetadata::from_caption("fine title", VideoMode::Long).expect("fits");
    bad.title = "a <b> title".to_owned();
    assert_eq!(
        bad.validate(VideoMode::Long)
            .expect_err("brackets refused")
            .code(),
        CODE_INVALID_CHARACTERS
    );

    // Description limit is UTF-8 bytes: 2 000 euro signs = 6 000 bytes.
    let mut heavy = VideoMetadata::from_caption("fine title", VideoMode::Long).expect("fits");
    heavy.description = "€".repeat(2_000);
    assert_eq!(
        heavy
            .validate(VideoMode::Long)
            .expect_err("byte limit")
            .code(),
        "YOUTUBE_DESCRIPTION_TOO_LONG"
    );

    // Combined 500-char tag cap on top of MAX_TAGS.
    let mut tagged = VideoMetadata::from_caption("fine title", VideoMode::Long).expect("fits");
    tagged.tags = (0..10)
        .map(|i| format!("tag{i:02}-{}", "x".repeat(50)))
        .collect();
    assert_eq!(
        tagged
            .validate(VideoMode::Long)
            .expect_err("tag total")
            .code(),
        CODE_TAGS_TOO_LONG
    );

    // Word-boundary #shorts.
    assert!(!has_shorts_marker("my #shortstory time"));
    assert!(has_shorts_marker("my #shorts!"));
    assert!(has_shorts_marker("#Shorts"));
}

#[test]
fn plan_rejects_empty_and_oversized_media_and_derives_content_type() {
    let metadata =
        VideoMetadata::from_caption("A test video", VideoMode::Long).expect("caption fits");
    match UploadPlan::new(VideoMode::Long, metadata.clone(), 0) {
        Err(PlanError::MediaEmpty) => {}
        other => panic!("0 bytes must be MediaEmpty, got {other:?}"),
    }
    assert_eq!(CODE_MEDIA_EMPTY, "YOUTUBE_MEDIA_EMPTY");
    match UploadPlan::new(VideoMode::Long, metadata, MAX_MEDIA_BYTES + 1) {
        Err(PlanError::MediaTooLarge { .. }) => {}
        other => panic!(">256 GiB must be MediaTooLarge, got {other:?}"),
    }
    assert_eq!(CODE_MEDIA_TOO_LARGE, "YOUTUBE_MEDIA_TOO_LARGE");
    assert_eq!(content_type_for_name("clip.mov"), "video/quicktime");
    assert_eq!(content_type_for_name("clip.webm"), "video/webm");
    assert_eq!(content_type_for_name("clip.mkv"), "video/x-matroska");
    assert_eq!(content_type_for_name("clip.mp4"), "video/mp4");
    let plan = plan(1024).with_media_name("clip.mov");
    assert_eq!(plan.content_type, "video/quicktime");
}

// ---------------------------------------------------------------------------
// Item 7: classifier, redacted Debug, endpoint override
// ---------------------------------------------------------------------------

fn forbidden_with_reason(reason: &str) -> HttpResponse {
    HttpResponse::new(403).with_body(
        format!(
            r#"{{"error":{{"errors":[{{"reason":"{reason}"}}],"message":"refused for {reason}"}}}}"#
        )
        .into_bytes(),
    )
}

#[test]
fn classifier_408_quota_unreg_and_auth_reasons() {
    match classify_response(&HttpResponse::new(408), 100) {
        ResponseKind::Retryable { status, .. } => assert_eq!(status, 408),
        other => panic!("408 must be Retryable, got {other:?}"),
    }
    match classify_response(&forbidden_with_reason("dailyLimitExceededUnreg"), 100) {
        ResponseKind::Permanent { code, .. } => assert_eq!(code, CODE_QUOTA_EXCEEDED),
        other => panic!("dailyLimitExceededUnreg must be quota, got {other:?}"),
    }
    for reason in ["authError", "insufficientPermissions"] {
        match classify_response(&forbidden_with_reason(reason), 100) {
            ResponseKind::NeedsReauth { .. } => {}
            other => panic!("{reason} must be NeedsReauth, got {other:?}"),
        }
    }
}

#[test]
fn transport_debug_never_prints_credentials() {
    let request = HttpRequest::new(
        xpst_provider_youtube::transport::Method::Post,
        "https://upload.example/videos?access_token=SECRETTOKEN",
    )
    .with_header("Authorization", "Bearer SECRETTOKEN")
    .with_body(b"payload".to_vec());
    let printed = format!("{request:?}");
    assert!(!printed.contains("SECRETTOKEN"), "{printed}");
    assert!(printed.contains("<redacted>"), "{printed}");
    // A response's Location carries the session capability: never printed.
    let response = HttpResponse::new(200).with_header(
        "Location",
        "https://upload.example/session?upload_id=SECRETSESSION",
    );
    let printed = format!("{response:?}");
    assert!(!printed.contains("SECRETSESSION"), "{printed}");
}

#[test]
fn with_endpoint_overrides_the_upload_endpoint() {
    let total = 1024u64;
    let transport = FakeTransport::scripted(vec![initiated(), created("endpoint01")]);
    let sleeper = RecordingSleeper::default();
    let token = RefreshingToken::new();
    let media = MemoryMedia::zeroed(total);
    let uploader = Uploader::new(&transport, &token, &sleeper)
        .with_policy(fast_policy())
        .with_endpoint("https://proxy.example/upload/youtube/v3/videos");
    let outcome = block_on(uploader.upload(&media, &plan(total))).expect("upload succeeds");
    assert_eq!(outcome.video_id, "endpoint01");
    assert!(
        transport.requests()[0]
            .url
            .starts_with("https://proxy.example/upload/youtube/v3/videos"),
        "{}",
        transport.requests()[0].url
    );
}
