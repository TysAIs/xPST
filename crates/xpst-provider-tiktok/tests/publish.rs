//! Publishing tests against a fake transport.
//!
//! Nothing here touches the network: [`FakeTransport`] replays scripted
//! responses and records the requests it saw, so every assertion is about the
//! request sequence and the classified outcome.
//!
//! The clock is fake too. That is what makes the status-timeout test prove a
//! five-minute bound in microseconds, and it is why the poll policy can be
//! asserted on *elapsed* time rather than on how many loop iterations ran.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{json, Value};
use xpst_provider::contract::{DeleteOutcome, ReconcileOutcome};
use xpst_provider_tiktok::classify::ResponseOutcome;
use xpst_provider_tiktok::{
    provider_capabilities, Credentials, HttpRequest, HttpResponse, MediaMeasurements, MediaSource,
    Method, PublishError, PublishRequest, PublishStatus, Publisher, Stage, Transport,
    TransportError, TransportErrorKind, Unconfirmed,
};

// ── the seam's two fakes ────────────────────────────────────────────────────

/// Replays scripted responses and records every request.
struct FakeTransport {
    script: Mutex<VecDeque<Result<HttpResponse, TransportError>>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl FakeTransport {
    fn new(script: Vec<HttpResponse>) -> Self {
        Self::with_steps(script.into_iter().map(Ok).collect())
    }

    fn with_steps(steps: Vec<Result<HttpResponse, TransportError>>) -> Self {
        Self {
            script: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn request_count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl Transport for FakeTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        self.script
            .lock()
            .expect("script lock")
            .pop_front()
            .unwrap_or_else(|| {
                Err(TransportError::post_send(
                    "the fake transport had no response scripted",
                ))
            })
    }
}

#[derive(Default)]
struct FakeClock {
    now: Mutex<u64>,
    sleeps: Mutex<Vec<u64>>,
}

impl FakeClock {
    fn sleeps(&self) -> Vec<u64> {
        self.sleeps.lock().expect("sleeps lock").clone()
    }
}

impl xpst_provider_tiktok::Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        *self.now.lock().expect("now lock")
    }

    async fn sleep_ms(&self, millis: u64) {
        self.sleeps.lock().expect("sleeps lock").push(millis);
        *self.now.lock().expect("now lock") += millis;
    }
}

// ── response fixtures ───────────────────────────────────────────────────────

fn json(status: u16, body: &str) -> HttpResponse {
    HttpResponse::new(
        status,
        vec![("content-type".to_string(), "application/json".to_string())],
        body,
    )
}

fn creator_info(levels: &[&str]) -> HttpResponse {
    let options: Vec<Value> = levels
        .iter()
        .map(|level| json!({ "privacy_level": level }))
        .collect();
    json(
        200,
        &json!({ "data": { "privacy_level_options": options } }).to_string(),
    )
}

fn init_ok() -> HttpResponse {
    json(
        200,
        r#"{"data":{"publish_id":"v_pub_file_1","upload_url":"https://open-upload.tiktokapis.com/upload/1"},"error":{"code":"ok","message":"","log_id":"1"}}"#,
    )
}

fn put_ok() -> HttpResponse {
    HttpResponse::new(201, Vec::new(), "{}")
}

fn status_ok(status: &str, extra: Value) -> HttpResponse {
    let mut data = json!({ "status": status });
    if let (Some(map), Some(extra)) = (data.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            map.insert(key.clone(), value.clone());
        }
    }
    json(
        200,
        &json!({ "data": data, "error": { "code": "ok", "message": "", "log_id": "1" } })
            .to_string(),
    )
}

fn published() -> HttpResponse {
    status_ok(
        "PUBLISH_COMPLETE",
        json!({
            "publicaly_available_post_id": ["7000000000000000001"],
            "publicaly_available_post_url": "https://www.tiktok.com/@xpst-fixture/video/7000000000000000001",
        }),
    )
}

fn credentials() -> Credentials {
    Credentials::new("tiktok-token-not-a-real-secret")
}

fn temp_file(name: &str, bytes: &[u8]) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "xpst-tiktok-test-{}-{sequence}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join(name);
    std::fs::write(&path, bytes).expect("write temp file");
    path
}

fn request(caption: &str) -> PublishRequest {
    PublishRequest::new(
        MediaSource::LocalFile(temp_file("clip.mp4", &[0u8; 1024])),
        caption,
    )
}

// ── creator_info and privacy ────────────────────────────────────────────────

#[tokio::test]
async fn creator_info_is_consulted_before_init_and_its_options_are_parsed() {
    let transport = FakeTransport::new(vec![creator_info(&["PUBLIC_TO_EVERYONE", "SELF_ONLY"])]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let options = publisher
        .privacy_options()
        .await
        .expect("the script offers two levels");
    assert_eq!(options, vec!["PUBLIC_TO_EVERYONE", "SELF_ONLY"]);

    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::PostJson);
    assert_eq!(
        sent[0].url,
        "https://open.tiktokapis.com/v2/post/publish/creator_info/query/"
    );
    assert_eq!(
        sent[0].header("Authorization"),
        Some("Bearer tiktok-token-not-a-real-secret")
    );
    assert!(sent[0].body.is_empty());
}

#[tokio::test]
async fn a_failed_creator_info_probe_is_fail_open() {
    let transport = FakeTransport::new(vec![json(404, r#"{"error":{"code":"unknown_endpoint"}}"#)]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    assert_eq!(publisher.privacy_options().await, None);
}

#[tokio::test]
async fn a_requested_private_level_not_offered_is_refused_before_any_init() {
    let transport = FakeTransport::new(vec![creator_info(&["PUBLIC_TO_EVERYONE"])]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("proof").with_visibility("private"))
        .await
        .expect_err("an unoffered level must be refused");
    assert_eq!(error.code(), "TIKTOK_VISIBILITY_REFUSED");
    let rendered = error.to_string();
    assert!(rendered.contains("SELF_ONLY"), "{rendered}");
    assert!(rendered.contains("PUBLIC_TO_EVERYONE"), "{rendered}");
    assert!(rendered.contains("Nothing was uploaded"), "{rendered}");

    // Zero publish attempts: the decision is taken before /video/init/.
    let sent = transport.requests();
    assert_eq!(sent.len(), 1, "only the creator_info probe was sent");
    assert!(sent[0].url.ends_with("/creator_info/query/"));
    assert!(
        sent.iter()
            .all(|request| !request.url.contains("video/init")),
        "no init request may be sent for a refused visibility"
    );
}

#[tokio::test]
async fn a_requested_public_level_not_offered_is_refused_rather_than_downgraded() {
    let transport = FakeTransport::new(vec![creator_info(&["SELF_ONLY"])]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("proof").with_visibility("public"))
        .await
        .expect_err("an unoffered public level must be refused");
    assert_eq!(error.code(), "TIKTOK_VISIBILITY_REFUSED");
    assert_eq!(transport.request_count(), 1);
}

#[tokio::test]
async fn a_requested_unlisted_level_is_refused_by_name_with_zero_requests() {
    let transport = FakeTransport::new(Vec::new());
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("proof").with_visibility("unlisted"))
        .await
        .expect_err("unlisted has no TikTok level");
    assert_eq!(error.code(), "TIKTOK_VISIBILITY_REFUSED");
    assert!(error.to_string().contains("unlisted"));
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_requested_private_level_that_is_offered_is_sent_as_self_only() {
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE", "SELF_ONLY"]),
        init_ok(),
        put_ok(),
        published(),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(request("private proof").with_visibility("private"))
        .await
        .expect("the script publishes");
    assert_eq!(receipt.privacy_level, "SELF_ONLY");
    assert_eq!(receipt.visibility.requested.as_deref(), Some("private"));
    assert_eq!(receipt.visibility.level.as_deref(), Some("SELF_ONLY"));
    assert!(receipt.visibility.honoured);
    assert_eq!(receipt.visibility.source, "request");

    let sent = transport.requests();
    let init: Value = serde_json::from_slice(&sent[1].body).expect("init body is JSON");
    assert_eq!(init["post_info"]["privacy_level"], "SELF_ONLY");
}

#[tokio::test]
async fn an_unrequested_post_uses_public_when_offered_and_downgrades_only_when_not() {
    // Public offered: public.
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE", "SELF_ONLY"]),
        init_ok(),
        put_ok(),
        published(),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);
    let receipt = publisher.publish(request("hi")).await.expect("publishes");
    assert_eq!(receipt.privacy_level, "PUBLIC_TO_EVERYONE");
    assert_eq!(receipt.visibility.source, "creator_info");
    assert_eq!(receipt.visibility.requested, None);

    // Public not offered: SELF_ONLY, and the receipt says so.
    let transport = FakeTransport::new(vec![
        creator_info(&["SELF_ONLY", "MUTUAL_FOLLOW_FRIENDS"]),
        init_ok(),
        put_ok(),
        published(),
    ]);
    let publisher = Publisher::new(&transport, &clock, &credentials);
    let receipt = publisher.publish(request("hi")).await.expect("publishes");
    assert_eq!(receipt.privacy_level, "SELF_ONLY");
    assert_eq!(receipt.visibility.level.as_deref(), Some("SELF_ONLY"));
}

// ── the Direct Post sequence ────────────────────────────────────────────────

#[tokio::test]
async fn the_direct_post_sequence_sends_the_documented_init_body_and_upload() {
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE"]),
        init_ok(),
        put_ok(),
        published(),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(request("hello tiktok").with_visibility("public"))
        .await
        .expect("the script publishes");
    assert_eq!(receipt.publish_id, "v_pub_file_1");
    assert_eq!(receipt.post_id.as_deref(), Some("7000000000000000001"));
    assert_eq!(
        receipt.post_url.as_deref(),
        Some("https://www.tiktok.com/@xpst-fixture/video/7000000000000000001")
    );

    let sent = transport.requests();
    assert_eq!(sent.len(), 4, "creator_info, init, upload, status");

    let init = &sent[1];
    assert_eq!(init.method, Method::PostJson);
    assert_eq!(
        init.url,
        "https://open.tiktokapis.com/v2/post/publish/video/init/"
    );
    assert_eq!(
        init.header("Content-Type"),
        Some("application/json; charset=UTF-8")
    );
    let body: Value = serde_json::from_slice(&init.body).expect("init body is JSON");
    assert_eq!(
        body,
        json!({
            "post_info": {
                "title": "hello tiktok",
                "privacy_level": "PUBLIC_TO_EVERYONE",
                "disable_duet": false,
                "disable_comment": false,
                "disable_stitch": false,
            },
            "source_info": {
                "source": "FILE_UPLOAD",
                "video_size": 1024,
                "chunk_size": 1024,
                "total_chunk_count": 1,
            },
        })
    );

    let upload = &sent[2];
    assert_eq!(upload.method, Method::PutBytes);
    assert_eq!(upload.url, "https://open-upload.tiktokapis.com/upload/1");
    assert_eq!(upload.header("Content-Range"), Some("bytes 0-1023/1024"));
    assert_eq!(upload.header("Content-Length"), Some("1024"));
    assert_eq!(upload.body.len(), 1024);

    let status = &sent[3];
    assert_eq!(status.method, Method::PostJson);
    assert_eq!(
        status.url,
        "https://open.tiktokapis.com/v2/post/publish/status/fetch/"
    );
    let status_body: Value = serde_json::from_slice(&status.body).expect("status body is JSON");
    assert_eq!(status_body, json!({ "publish_id": "v_pub_file_1" }));
}

#[tokio::test]
async fn the_title_is_the_caption_cut_to_one_hundred_and_fifty_characters() {
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE"]),
        init_ok(),
        put_ok(),
        published(),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let caption = "b".repeat(200);
    publisher
        .publish(request(&caption))
        .await
        .expect("the script publishes");
    let sent = transport.requests();
    let body: Value = serde_json::from_slice(&sent[1].body).expect("init body is JSON");
    assert_eq!(body["post_info"]["title"].as_str().map(str::len), Some(150));
}

#[tokio::test]
async fn a_caption_past_the_limit_is_refused_with_zero_requests() {
    let transport = FakeTransport::new(Vec::new());
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request(&"a".repeat(2201)))
        .await
        .expect_err("2201 characters is over the limit");
    assert_eq!(error.code(), "TIKTOK_CAPTION_TOO_LONG");
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_public_url_is_refused_at_preflight_with_zero_requests() {
    let transport = FakeTransport::new(Vec::new());
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest::new(
            MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string()),
            "hi",
        ))
        .await
        .expect_err("FILE_UPLOAD needs a local file");
    assert_eq!(error.code(), "tiktok.media.needs_local_file");
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_missing_local_file_is_refused_at_preflight_with_zero_requests() {
    let transport = FakeTransport::new(Vec::new());
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(PathBuf::from("/nonexistent/xpst-tiktok/clip.mp4")),
            "hi",
        ))
        .await
        .expect_err("a missing file is refused");
    assert_eq!(error.code(), "TIKTOK_MEDIA_NOT_FOUND");
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_video_outside_the_envelope_is_refused_at_preflight() {
    let transport = FakeTransport::new(Vec::new());
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("hi").with_measurements(MediaMeasurements {
            duration_s: Some(601.0),
            size_bytes: Some(1024),
            width: None,
            height: None,
        }))
        .await
        .expect_err("601 s is over the 600 s cap");
    assert_eq!(error.code(), "tiktok.video.too_long");
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_large_video_is_uploaded_in_chunks_with_content_range_per_chunk() {
    // 70 MiB: two chunks, the second carrying the remainder.
    let size = 70 * 1024 * 1024;
    let path = temp_file("large.mp4", &vec![0u8; size]);
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE"]),
        init_ok(),
        HttpResponse::new(206, Vec::new(), "{}"),
        put_ok(),
        published(),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    publisher
        .publish(PublishRequest::new(MediaSource::LocalFile(path), "big"))
        .await
        .expect("the script publishes");

    let sent = transport.requests();
    let init: Value = serde_json::from_slice(&sent[1].body).expect("init body is JSON");
    assert_eq!(init["source_info"]["video_size"], size);
    // 70 MiB is over the 64 MiB single-chunk ceiling, so the chunk size is
    // halved to 35 MiB and the video is sent in two chunks.
    let chunk = 35 * 1024 * 1024;
    assert_eq!(init["source_info"]["chunk_size"], chunk);
    assert_eq!(init["source_info"]["total_chunk_count"], 2);

    let first = &sent[2];
    assert_eq!(
        first.header("Content-Range"),
        Some(format!("bytes 0-{}/{}", chunk - 1, size).as_str())
    );
    assert_eq!(first.body.len(), chunk);

    let second = &sent[3];
    assert_eq!(
        second.header("Content-Range"),
        Some(format!("bytes {}-{}/{}", chunk, size - 1, size).as_str())
    );
    assert_eq!(second.body.len(), size - chunk);
}

// ── status polling ──────────────────────────────────────────────────────────

#[tokio::test]
async fn the_status_poll_follows_the_backoff_ladder_until_published() {
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE"]),
        init_ok(),
        put_ok(),
        status_ok("PROCESSING_UPLOAD", json!({})),
        status_ok("SEND_TO_CDN", json!({})),
        published(),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher.publish(request("hi")).await.expect("publishes");
    assert_eq!(receipt.status, "PUBLISH_COMPLETE");
    assert_eq!(clock.sleeps(), vec![5_000, 10_000]);
}

#[tokio::test]
async fn a_published_status_reports_the_token_tiktok_returned() {
    // TikTok's published tokens are SUCCESS, PUBLISH_COMPLETE, PUBLISHED and
    // COMPLETED. The receipt must carry the token the platform actually sent,
    // never a normalised one.
    for token in ["SUCCESS", "PUBLISHED", "COMPLETED"] {
        let transport = FakeTransport::new(vec![
            creator_info(&["PUBLIC_TO_EVERYONE"]),
            init_ok(),
            put_ok(),
            status_ok(
                token,
                json!({
                    "publicaly_available_post_id": ["7000000000000000001"],
                    "publicaly_available_post_url": "https://www.tiktok.com/@xpst-fixture/video/7000000000000000001",
                }),
            ),
        ]);
        let clock = FakeClock::default();
        let credentials = credentials();
        let publisher = Publisher::new(&transport, &clock, &credentials);

        let receipt = publisher.publish(request("hi")).await.expect("publishes");
        assert_eq!(
            receipt.status, token,
            "the receipt must report the status token TikTok returned"
        );
    }
}

#[tokio::test]
async fn a_status_fail_is_terminal_with_the_platform_reason() {
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE"]),
        init_ok(),
        put_ok(),
        status_ok("FAIL", json!({ "fail_reason": "video_pull_failed" })),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("hi"))
        .await
        .expect_err("FAIL is terminal");
    assert_eq!(error.code(), "TIKTOK_PUBLISH_FAILED");
    assert!(error.to_string().contains("video_pull_failed"));
    assert!(!error.is_retryable());
    assert!(
        clock.sleeps().is_empty(),
        "a terminal status is not polled again"
    );
}

#[tokio::test]
async fn a_published_status_without_a_post_id_is_unverified_not_a_failure_to_retry() {
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE"]),
        init_ok(),
        put_ok(),
        status_ok("SUCCESS", json!({})),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("hi"))
        .await
        .expect_err("no post id or URL");
    assert_eq!(error.code(), "TIKTOK_PUBLISH_UNVERIFIED");
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn a_poll_that_runs_out_of_budget_is_unconfirmed_with_the_publish_id() {
    // Every status answer is PROCESSING_UPLOAD: the poll must stop at the
    // 300 s budget and report Unconfirmed, not spin forever.
    let mut script = vec![creator_info(&["PUBLIC_TO_EVERYONE"]), init_ok(), put_ok()];
    for _ in 0..20 {
        script.push(status_ok("PROCESSING_UPLOAD", json!({})));
    }
    let transport = FakeTransport::new(script);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("hi"))
        .await
        .expect_err("the poll budget runs out");
    match &error {
        PublishError::Unconfirmed(unconfirmed) => {
            assert_eq!(unconfirmed.platform, xpst_provider_tiktok::Platform::TikTok);
            assert_eq!(unconfirmed.primary_candidate(), Some("v_pub_file_1"));
            assert_eq!(
                unconfirmed.candidates[0].kind,
                xpst_provider_tiktok::CandidateKind::PublishId
            );
        }
        other => panic!("expected Unconfirmed, got {other:?}"),
    }
    assert_eq!(error.code(), "TIKTOK_PUBLISH_UNCONFIRMED");
    assert!(!error.is_retryable());
    // The ladder: 5, 10, 20, 40, 60, 60, ... and the total never exceeds 300 s.
    let sleeps = clock.sleeps();
    assert_eq!(sleeps[0], 5_000);
    assert_eq!(sleeps[1], 10_000);
    assert_eq!(sleeps[2], 20_000);
    assert_eq!(sleeps[3], 40_000);
    assert_eq!(sleeps[4], 60_000);
    assert!(sleeps.iter().sum::<u64>() <= 300_000);
}

// ── inbox drafts ────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_inbox_draft_is_pending_with_the_publish_id_and_never_a_post() {
    let transport = FakeTransport::new(vec![
        json(
            200,
            r#"{"data":{"publish_id":"v_pub_draft_1","upload_url":"https://open-upload.tiktokapis.com/upload/draft-1"},"error":{"code":"ok","message":"","log_id":"1"}}"#,
        ),
        put_ok(),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .upload_draft(request("draft caption"))
        .await
        .expect("the draft uploads");
    assert_eq!(receipt.publish_id, "v_pub_draft_1");
    assert_eq!(receipt.status, "DRAFT_UPLOADED");
    assert_eq!(
        receipt.message,
        "Draft delivered to TikTok — finish in the app"
    );

    let sent = transport.requests();
    assert_eq!(sent.len(), 2, "draft init and upload only — no status poll");
    assert_eq!(sent[0].method, Method::PostJson);
    assert_eq!(
        sent[0].url,
        "https://open.tiktokapis.com/v2/post/publish/video/upload/"
    );
    assert_eq!(sent[0].query_value("draft"), Some("true"));
    assert_eq!(sent[0].query_value("upload_mode"), Some("FILE_UPLOAD"));
    let body: Value = serde_json::from_slice(&sent[0].body).expect("draft body is JSON");
    assert_eq!(
        body,
        json!({
            "source_info": {
                "source": "FILE_UPLOAD",
                "video_size": 1024,
                "chunk_size": 1024,
                "total_chunk_count": 1,
            },
        })
    );
    assert_eq!(sent[1].method, Method::PutBytes);
}

#[tokio::test]
async fn an_inbox_draft_refuses_a_requested_visibility_with_zero_requests() {
    let transport = FakeTransport::new(Vec::new());
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .upload_draft(request("proof").with_visibility("private"))
        .await
        .expect_err("a draft cannot honour a visibility");
    assert_eq!(error.code(), "TIKTOK_VISIBILITY_REFUSED");
    assert!(error.to_string().contains("draft"));
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_lost_answer_on_a_draft_upload_is_unconfirmed_as_an_upload_draft() {
    let transport = FakeTransport::with_steps(vec![
        Ok(json(
            200,
            r#"{"data":{"publish_id":"v_pub_draft_1","upload_url":"https://open-upload.tiktokapis.com/upload/draft-1"},"error":{"code":"ok","message":"","log_id":"1"}}"#,
        )),
        Err(TransportError::new(
            TransportErrorKind::Timeout,
            "no answer inside 300 s",
        )),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .upload_draft(request("draft caption"))
        .await
        .expect_err("the draft upload answer is lost");
    match &error {
        PublishError::Unconfirmed(unconfirmed) => {
            assert_eq!(
                unconfirmed.operation,
                xpst_provider_tiktok::Operation::UploadDraft,
                "a lost draft answer is an UploadDraft, not a Direct Post"
            );
            assert_eq!(unconfirmed.primary_candidate(), Some("v_pub_draft_1"));
            assert_eq!(
                unconfirmed.reconciliation,
                xpst_provider_tiktok::Reconciliation::ReadPublishStatus {
                    publish_id: "v_pub_draft_1".to_string(),
                    url: "https://open.tiktokapis.com/v2/post/publish/status/fetch/".to_string(),
                }
            );
        }
        other => panic!("expected Unconfirmed, got {other:?}"),
    }
    let message = error.to_string();
    assert!(
        message.contains("POST /v2/post/publish/video/upload/"),
        "the message must name the draft endpoint: {message}"
    );
    assert!(
        !message.contains("publish the video"),
        "a draft publishes nothing: {message}"
    );
    assert!(
        !message.contains("video/init/"),
        "a draft never calls video/init/: {message}"
    );
    assert_eq!(error.code(), "TIKTOK_PUBLISH_UNCONFIRMED");
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn a_draft_upload_refusal_is_the_draft_upload_error_code() {
    let transport = FakeTransport::new(vec![
        json(
            200,
            r#"{"data":{"publish_id":"v_pub_draft_1","upload_url":"https://open-upload.tiktokapis.com/upload/draft-1"},"error":{"code":"ok","message":"","log_id":"1"}}"#,
        ),
        json(
            400,
            r#"{"error":{"code":"invalid_params","message":"bad chunk"}}"#,
        ),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .upload_draft(request("draft caption"))
        .await
        .expect_err("the draft upload is refused");
    assert_eq!(error.code(), "TIKTOK_DRAFT_UPLOAD_ERROR");
    assert!(matches!(
        error,
        PublishError::UploadRejected {
            stage: Stage::DraftUpload,
            retriable: false,
            ..
        }
    ));
    assert!(error.to_string().contains("draft upload endpoint"));
}

#[tokio::test]
async fn a_pre_send_failure_on_a_draft_upload_is_stage_draft_upload() {
    let transport = FakeTransport::with_steps(vec![
        Ok(json(
            200,
            r#"{"data":{"publish_id":"v_pub_draft_1","upload_url":"https://open-upload.tiktokapis.com/upload/draft-1"},"error":{"code":"ok","message":"","log_id":"1"}}"#,
        )),
        Err(TransportError::new(
            TransportErrorKind::PreSend,
            "connection refused",
        )),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .upload_draft(request("draft caption"))
        .await
        .expect_err("the draft upload never connected");
    assert!(matches!(
        error,
        PublishError::Transport {
            stage: Stage::DraftUpload,
            ..
        }
    ));
    assert_eq!(error.code(), "TIKTOK_NETWORK_ERROR");
}

#[tokio::test]
async fn a_401_on_a_draft_upload_is_stage_draft_upload() {
    let transport = FakeTransport::new(vec![
        json(
            200,
            r#"{"data":{"publish_id":"v_pub_draft_1","upload_url":"https://open-upload.tiktokapis.com/upload/draft-1"},"error":{"code":"ok","message":"","log_id":"1"}}"#,
        ),
        json(
            401,
            r#"{"error":{"code":"access_token_invalid","message":"The access_token is invalid or has expired.","log_id":"1"}}"#,
        ),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .upload_draft(request("draft caption"))
        .await
        .expect_err("the draft upload is refused with 401");
    assert_eq!(error.code(), "TIKTOK_AUTH_EXPIRED");
    assert!(
        matches!(
            error,
            PublishError::Response {
                stage: Stage::DraftUpload,
                outcome: ResponseOutcome::AuthExpired { .. },
            }
        ),
        "a draft upload's 401 must carry Stage::DraftUpload, got {error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains("upload the inbox draft"),
        "the sentence must name the draft upload: {message}"
    );
    assert!(
        !message.contains("upload the video"),
        "a draft upload never uploads a Direct Post video: {message}"
    );
}

#[tokio::test]
async fn a_401_on_a_direct_post_upload_is_stage_upload() {
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE"]),
        init_ok(),
        json(
            401,
            r#"{"error":{"code":"access_token_invalid","message":"The access_token is invalid or has expired.","log_id":"1"}}"#,
        ),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("hi"))
        .await
        .expect_err("the Direct Post upload is refused with 401");
    assert_eq!(error.code(), "TIKTOK_AUTH_EXPIRED");
    assert!(
        matches!(
            error,
            PublishError::Response {
                stage: Stage::Upload,
                outcome: ResponseOutcome::AuthExpired { .. },
            }
        ),
        "a Direct Post upload's 401 must carry Stage::Upload, got {error:?}"
    );
    assert!(error.to_string().contains("upload the video"));
}

// ── error classification ────────────────────────────────────────────────────

#[tokio::test]
async fn a_401_is_auth_expired() {
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE"]),
        json(
            401,
            r#"{"error":{"code":"access_token_invalid","message":"The access_token is invalid or has expired.","log_id":"1"}}"#,
        ),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher.publish(request("hi")).await.expect_err("401");
    assert_eq!(error.code(), "TIKTOK_AUTH_EXPIRED");
    assert!(error.needs_human());
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn a_429_carries_the_retry_after_header() {
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE"]),
        HttpResponse::new(
            429,
            vec![("Retry-After".to_string(), "900".to_string())],
            r#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests.","log_id":"1"}}"#,
        ),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher.publish(request("hi")).await.expect_err("429");
    assert_eq!(error.code(), "TIKTOK_RATE_LIMITED");
    assert!(error.is_retryable());
    match &error {
        PublishError::Response {
            outcome:
                ResponseOutcome::RateLimited {
                    retry_after_seconds,
                    ..
                },
            ..
        } => assert_eq!(*retry_after_seconds, Some(900)),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert!(error.to_string().contains("Retry-After: 900"));
}

#[tokio::test]
async fn a_429_carries_the_retry_after_body_hint_when_the_header_is_absent() {
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE"]),
        json(
            429,
            r#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests. Retry after 120 seconds.","log_id":"1"}}"#,
        ),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher.publish(request("hi")).await.expect_err("429");
    assert_eq!(error.code(), "TIKTOK_RATE_LIMITED");
    assert!(error.to_string().contains("Retry-After: 120"));
}

#[tokio::test]
async fn an_error_envelope_on_200_is_a_typed_error_with_the_platform_message() {
    let transport = FakeTransport::new(vec![
        creator_info(&["PUBLIC_TO_EVERYONE"]),
        json(
            200,
            r#"{"data":{},"error":{"code":"spam_risk_too_many_posts","message":"Too many posts.","log_id":"1"}}"#,
        ),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("hi"))
        .await
        .expect_err("error envelope");
    assert_eq!(error.code(), "TIKTOK_POLICY_BLOCKED");
    assert_eq!(error.provider_detail(), Some("Too many posts."));
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn an_unaudited_client_refusal_is_its_own_outcome() {
    let transport = FakeTransport::new(vec![
        creator_info(&["SELF_ONLY"]),
        json(
            403,
            r#"{"error":{"code":"unaudited_client_can_only_post_to_private_accounts","message":"Unaudited client.","log_id":"1"}}"#,
        ),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    // No visibility requested: the default is SELF_ONLY (offered), so init is
    // sent and TikTok's 403 is classified.
    let error = publisher.publish(request("hi")).await.expect_err("403");
    assert_eq!(error.code(), "TIKTOK_UNAUDITED_CLIENT");
    assert!(error.needs_human());
}

// ── identity, delete, capability ────────────────────────────────────────────

#[tokio::test]
async fn identity_reads_the_user_info_endpoint() {
    let transport = FakeTransport::new(vec![json(
        200,
        r#"{"data":{"user":{"open_id":"open-id-fixture","display_name":"xPST Fixture","follower_count":42}},"error":{"code":"ok","message":"","log_id":"1"}}"#,
    )]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let identity = publisher.identity().await.expect("the script answers");
    assert_eq!(identity.open_id, "open-id-fixture");
    assert_eq!(identity.display_name, "xPST Fixture");
    assert_eq!(identity.follower_count, 42);

    let sent = transport.requests();
    assert_eq!(sent[0].method, Method::Get);
    assert_eq!(sent[0].url, "https://open.tiktokapis.com/v2/user/info/");
    assert_eq!(
        sent[0].query_value("fields"),
        Some("open_id,display_name,follower_count")
    );
    assert_eq!(
        sent[0].header("Authorization"),
        Some("Bearer tiktok-token-not-a-real-secret")
    );
}

#[tokio::test]
async fn identity_without_credentials_is_not_configured_before_any_request() {
    let transport = FakeTransport::new(Vec::new());
    let clock = FakeClock::default();
    let credentials = Credentials::new("");
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher.identity().await.expect_err("no token");
    assert_eq!(error.code(), "TIKTOK_NOT_CONFIGURED");
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn delete_is_unsupported_and_sends_nothing() {
    let transport = FakeTransport::new(Vec::new());
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let report = publisher.delete("7000000000000000001").await;
    assert_eq!(report.outcome, DeleteOutcome::Unsupported);
    assert_eq!(report.post_id, "7000000000000000001");
    let detail = report.detail.expect("a reason");
    assert!(detail.starts_with("TIKTOK_DELETE_UNSUPPORTED"));
    assert!(detail.contains("no delete endpoint"));
    assert_eq!(transport.request_count(), 0);
}

#[test]
fn the_capability_declaration_matches_the_matrix() {
    let capabilities = provider_capabilities();
    assert_eq!(
        capabilities.platform,
        xpst_provider::contract::PlatformId::Tiktok
    );
    assert_eq!(
        capabilities.access_class,
        xpst_provider::contract::AccessClass::RestrictedApi
    );
    assert_eq!(capabilities.max_caption_chars, 2200);
    assert!(capabilities.supports_readback);
    assert!(!capabilities.supports_delete);
    assert!(capabilities.gate_note.contains("video.publish"));
    assert!(capabilities.gate_note.contains("audit"));
    assert!(capabilities.supports(xpst_provider::contract::ContentKind::Video));
    assert!(!capabilities.supports(xpst_provider::contract::ContentKind::Image));
    assert!(capabilities.supports_visibility(xpst_provider::contract::Visibility::Private));
    assert!(!capabilities.supports_visibility(xpst_provider::contract::Visibility::Unlisted));
}

// ── reconcile ───────────────────────────────────────────────────────────────

fn unconfirmed() -> Unconfirmed {
    Unconfirmed::new(
        xpst_provider_tiktok::Platform::TikTok,
        xpst_provider_tiktok::Operation::PublishVideo,
        vec![xpst_provider_tiktok::Candidate::publish_id("v_pub_file_1")],
        xpst_provider_tiktok::Reconciliation::ReadPublishStatus {
            publish_id: "v_pub_file_1".to_string(),
            url: "https://open.tiktokapis.com/v2/post/publish/status/fetch/".to_string(),
        },
        "the answer was lost",
    )
}

#[tokio::test]
async fn reconcile_reads_the_status_back_and_finds_a_published_post() {
    let transport = FakeTransport::new(vec![published()]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let outcome = publisher
        .reconcile(&unconfirmed())
        .await
        .expect("reads back");
    assert_eq!(
        outcome,
        ReconcileOutcome::Found {
            post_id: "7000000000000000001".to_string(),
            url: Some("https://www.tiktok.com/@xpst-fixture/video/7000000000000000001".to_string()),
        }
    );
    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].url,
        "https://open.tiktokapis.com/v2/post/publish/status/fetch/"
    );
    let body: Value = serde_json::from_slice(&sent[0].body).expect("status body is JSON");
    assert_eq!(body, json!({ "publish_id": "v_pub_file_1" }));
}

#[tokio::test]
async fn reconcile_reports_absent_only_when_the_publish_failed() {
    let transport = FakeTransport::new(vec![status_ok(
        "FAIL",
        json!({ "fail_reason": "video_pull_failed" }),
    )]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let outcome = publisher
        .reconcile(&unconfirmed())
        .await
        .expect("reads back");
    assert_eq!(outcome, ReconcileOutcome::Absent);
}

#[tokio::test]
async fn reconcile_reports_unknown_while_still_processing() {
    let transport = FakeTransport::new(vec![status_ok("PROCESSING_UPLOAD", json!({}))]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let outcome = publisher
        .reconcile(&unconfirmed())
        .await
        .expect("reads back");
    assert!(matches!(outcome, ReconcileOutcome::Unknown { .. }));
    assert!(!outcome.is_absent(), "processing is never proof of absence");
}

#[tokio::test]
async fn reconcile_refuses_an_outcome_for_another_platform() {
    let transport = FakeTransport::new(Vec::new());
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let foreign = Unconfirmed::new(
        xpst_provider_tiktok::Platform::Instagram,
        xpst_provider_tiktok::Operation::PublishContainer,
        vec![xpst_provider_tiktok::Candidate::container("c1")],
        xpst_provider_tiktok::Reconciliation::ReadContainerStatus {
            container_id: "c1".to_string(),
            url: "https://graph.facebook.com/v26.0/c1".to_string(),
        },
        "lost",
    );
    let error = publisher
        .reconcile(&foreign)
        .await
        .expect_err("another platform");
    assert_eq!(error.code(), "tiktok.cannot_reconcile");
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn reconcile_without_credentials_is_not_configured_before_any_request() {
    let transport = FakeTransport::new(Vec::new());
    let clock = FakeClock::default();
    let credentials = Credentials::new("");
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .reconcile(&unconfirmed())
        .await
        .expect_err("no token");
    assert_eq!(error.code(), "TIKTOK_NOT_CONFIGURED");
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_lost_answer_on_the_upload_is_unconfirmed_with_the_publish_id() {
    let transport = FakeTransport::with_steps(vec![
        Ok(creator_info(&["PUBLIC_TO_EVERYONE"])),
        Ok(init_ok()),
        Err(TransportError::new(
            TransportErrorKind::Timeout,
            "no answer inside 300 s",
        )),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("hi"))
        .await
        .expect_err("lost upload");
    match &error {
        PublishError::Unconfirmed(unconfirmed) => {
            assert_eq!(
                unconfirmed.operation,
                xpst_provider_tiktok::Operation::PublishVideo,
                "a lost Direct Post answer is a PublishVideo"
            );
            assert_eq!(unconfirmed.primary_candidate(), Some("v_pub_file_1"));
            assert_eq!(
                unconfirmed.reconciliation,
                xpst_provider_tiktok::Reconciliation::ReadPublishStatus {
                    publish_id: "v_pub_file_1".to_string(),
                    url: "https://open.tiktokapis.com/v2/post/publish/status/fetch/".to_string(),
                }
            );
        }
        other => panic!("expected Unconfirmed, got {other:?}"),
    }
    assert_eq!(error.code(), "TIKTOK_PUBLISH_UNCONFIRMED");
    assert!(!error.is_retryable());
    let message = error.to_string();
    assert!(
        message.contains("POST /v2/post/publish/video/init/"),
        "a Direct Post names the init endpoint: {message}"
    );
    assert!(
        message.contains("may publish the video"),
        "a Direct Post may publish: {message}"
    );
}

#[tokio::test]
async fn a_lost_answer_on_init_is_a_plain_transport_failure() {
    let transport = FakeTransport::with_steps(vec![
        Ok(creator_info(&["PUBLIC_TO_EVERYONE"])),
        Err(TransportError::new(
            TransportErrorKind::Timeout,
            "no answer inside 300 s",
        )),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("hi"))
        .await
        .expect_err("lost init");
    assert!(matches!(
        error,
        PublishError::Transport {
            stage: Stage::Init,
            ..
        }
    ));
    assert_eq!(error.code(), "TIKTOK_NETWORK_ERROR");
}

#[tokio::test]
async fn a_lost_answer_on_the_status_poll_is_unconfirmed_with_the_publish_id() {
    let transport = FakeTransport::with_steps(vec![
        Ok(creator_info(&["PUBLIC_TO_EVERYONE"])),
        Ok(init_ok()),
        Ok(put_ok()),
        Err(TransportError::new(
            TransportErrorKind::Timeout,
            "no answer inside 300 s",
        )),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request("hi"))
        .await
        .expect_err("lost status");
    assert!(matches!(error, PublishError::Unconfirmed(_)));
    assert_eq!(error.code(), "TIKTOK_PUBLISH_UNCONFIRMED");
}

#[test]
fn the_publish_status_reader_covers_every_documented_token() {
    for token in xpst_provider_tiktok::PROCESSING_STATUSES {
        let value = json!({ "data": { "status": token } });
        assert!(
            matches!(
                xpst_provider_tiktok::read_publish_status(&value),
                PublishStatus::Processing { .. }
            ),
            "{token} must be processing"
        );
    }
    for token in xpst_provider_tiktok::PUBLISHED_STATUSES {
        let value = json!({ "data": { "status": token, "post_id": "1" } });
        assert!(
            matches!(
                xpst_provider_tiktok::read_publish_status(&value),
                PublishStatus::Published { .. }
            ),
            "{token} must be published"
        );
    }
    for token in xpst_provider_tiktok::FAILED_STATUSES {
        let value = json!({ "data": { "status": token, "fail_reason": "x" } });
        assert!(
            matches!(
                xpst_provider_tiktok::read_publish_status(&value),
                PublishStatus::Failed { .. }
            ),
            "{token} must be failed"
        );
    }
}
