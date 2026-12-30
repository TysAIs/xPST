//! The TikTok publishing sequence through the *live* transport's mapping.
//!
//! `tests/publish.rs` drives the sequence against a fake transport. This file
//! drives it through [`xpst_provider_tiktok::HttpTransport`] — the code that
//! will face TikTok — and asserts the requests it produced: method, URL
//! including the merged query, JSON body, upload headers, and the token's
//! location.
//!
//! Nothing here opens a socket: a recording adapter performs the exchange.

use std::sync::Mutex;

use xpst_provider::http::fake::{reply, RecordingAdapter};
use xpst_provider::http::{HttpFailure, HttpFailureKind, HttpMethod};
use xpst_provider_tiktok::{
    Clock, Credentials, HttpTransport, MediaSource, PublishRequest, Publisher,
};

#[derive(Default)]
struct FakeClock {
    now: Mutex<u64>,
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        *self.now.lock().expect("now lock")
    }

    async fn sleep_ms(&self, millis: u64) {
        *self.now.lock().expect("now lock") += millis;
    }
}

fn credentials() -> Credentials {
    Credentials::new("SECRET-ACCESS-TOKEN")
}

fn temp_clip() -> std::path::PathBuf {
    // A per-call directory: the tests in this file run in parallel, and a
    // shared path lets one test's write truncate the file another is reading.
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "xpst-tiktok-live-{}-{sequence}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("clip.mp4");
    std::fs::write(&path, vec![0u8; 1024]).expect("write clip");
    path
}

#[tokio::test]
async fn the_direct_post_sequence_is_mapped_onto_json_posts_and_a_put() {
    let adapter = RecordingAdapter::scripted(vec![
        Ok(reply(
            200,
            br#"{"data":{"privacy_level_options":[{"privacy_level":"PUBLIC_TO_EVERYONE"}]}}"#.to_vec(),
        )),
        Ok(reply(
            200,
            br#"{"data":{"publish_id":"v_pub_file_1","upload_url":"https://open-upload.tiktokapis.com/upload/1"},"error":{"code":"ok","message":"","log_id":"1"}}"#.to_vec(),
        )),
        Ok(reply(201, b"{}".to_vec())),
        Ok(reply(
            200,
            br#"{"data":{"status":"PUBLISH_COMPLETE","publicaly_available_post_id":["7000000000000000001"],"publicaly_available_post_url":"https://www.tiktok.com/@xpst-fixture/video/7000000000000000001"},"error":{"code":"ok","message":"","log_id":"1"}}"#.to_vec(),
        )),
    ]);
    let transport = HttpTransport::new(adapter);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(temp_clip()),
            "A test caption & more",
        ))
        .await
        .expect("the script publishes");
    assert_eq!(receipt.publish_id, "v_pub_file_1");
    assert_eq!(receipt.post_id.as_deref(), Some("7000000000000000001"));

    let sent = transport.adapter().requests();
    assert_eq!(sent.len(), 4, "creator_info, init, upload, status");

    let info = &sent[0];
    assert_eq!(info.method, HttpMethod::Post);
    assert_eq!(
        info.url,
        "https://open.tiktokapis.com/v2/post/publish/creator_info/query/"
    );
    assert_eq!(
        info.header("authorization"),
        Some("Bearer SECRET-ACCESS-TOKEN")
    );
    assert!(info.body.is_empty());

    let init = &sent[1];
    assert_eq!(init.method, HttpMethod::Post);
    assert_eq!(
        init.url,
        "https://open.tiktokapis.com/v2/post/publish/video/init/"
    );
    assert_eq!(
        init.header("content-type"),
        Some("application/json; charset=UTF-8")
    );
    let body = String::from_utf8_lossy(&init.body);
    assert!(
        body.contains("\"privacy_level\":\"PUBLIC_TO_EVERYONE\""),
        "{body}"
    );
    assert!(
        body.contains("\"title\":\"A test caption & more\""),
        "{body}"
    );
    assert!(body.contains("\"source\":\"FILE_UPLOAD\""), "{body}");

    let upload = &sent[2];
    assert_eq!(upload.method, HttpMethod::Put);
    assert_eq!(upload.url, "https://open-upload.tiktokapis.com/upload/1");
    assert_eq!(upload.header("content-range"), Some("bytes 0-1023/1024"));
    assert_eq!(upload.header("content-length"), Some("1024"));
    assert_eq!(upload.body.len(), 1024);

    let status = &sent[3];
    assert_eq!(status.method, HttpMethod::Post);
    assert_eq!(
        status.url,
        "https://open.tiktokapis.com/v2/post/publish/status/fetch/"
    );
    assert_eq!(
        String::from_utf8_lossy(&status.body),
        "{\"publish_id\":\"v_pub_file_1\"}"
    );
}

#[tokio::test]
async fn the_identity_read_merges_its_query_and_redacts_the_token() {
    let adapter = RecordingAdapter::scripted(vec![Ok(reply(
        200,
        br#"{"data":{"user":{"open_id":"open-id-fixture","display_name":"xPST Fixture","follower_count":42}},"error":{"code":"ok","message":"","log_id":"1"}}"#.to_vec(),
    ))]);
    let transport = HttpTransport::new(adapter);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let identity = publisher.identity().await.expect("the script answers");
    assert_eq!(identity.open_id, "open-id-fixture");

    let sent = transport.adapter().requests();
    assert_eq!(sent[0].method, HttpMethod::Get);
    assert_eq!(
        sent[0].url,
        "https://open.tiktokapis.com/v2/user/info/?fields=open_id%2Cdisplay_name%2Cfollower_count"
    );
    assert_eq!(
        sent[0].header("authorization"),
        Some("Bearer SECRET-ACCESS-TOKEN")
    );
    assert!(sent[0].body.is_empty());
}

#[tokio::test]
async fn a_429_carries_its_retry_after_through_the_transport_untouched() {
    let adapter = RecordingAdapter::scripted(vec![
        Ok(reply(
            200,
            br#"{"data":{"privacy_level_options":[{"privacy_level":"PUBLIC_TO_EVERYONE"}]}}"#.to_vec(),
        )),
        Ok(reply(
            429,
            br#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests.","log_id":"1"}}"#.to_vec(),
        )
        .with_header("Retry-After", "900")),
    ]);
    let transport = HttpTransport::new(adapter);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(temp_clip()),
            "hello",
        ))
        .await
        .expect_err("the script throttles");
    assert_eq!(error.code(), "TIKTOK_RATE_LIMITED");
    assert!(error.to_string().contains("Retry-After: 900"));
}

#[tokio::test]
async fn a_lost_answer_on_the_upload_never_leaks_the_token() {
    let adapter = RecordingAdapter::scripted(vec![
        Ok(reply(
            200,
            br#"{"data":{"privacy_level_options":[{"privacy_level":"PUBLIC_TO_EVERYONE"}]}}"#.to_vec(),
        )),
        Ok(reply(
            200,
            br#"{"data":{"publish_id":"v_pub_file_1","upload_url":"https://open-upload.tiktokapis.com/upload/1"},"error":{"code":"ok","message":"","log_id":"1"}}"#.to_vec(),
        )),
        Err(HttpFailure::new(
            HttpFailureKind::Timeout,
            "no answer inside 300 s sending Authorization: Bearer SECRET-ACCESS-TOKEN",
        )),
    ]);
    let transport = HttpTransport::new(adapter);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(temp_clip()),
            "hello",
        ))
        .await
        .expect_err("the upload answer is lost");
    assert_eq!(error.code(), "TIKTOK_PUBLISH_UNCONFIRMED");
    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("SECRET-ACCESS-TOKEN"), "{rendered}");
    assert!(rendered.contains("v_pub_file_1"), "{rendered}");
}
