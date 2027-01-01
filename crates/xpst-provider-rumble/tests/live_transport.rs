//! The Rumble partner upload through the *live* transport's mapping.
//!
//! `tests/publish.rs` drives the sequence against a fake transport. This file
//! drives it through [`xpst_provider_rumble::HttpTransport`] — the code that
//! will face Rumble — and asserts the request it produced: method, URL, bearer
//! header, multipart boundary, text fields and file part, and the outcome.
//!
//! Nothing here opens a socket: a recording adapter performs the exchange.

#![cfg(feature = "live-http")]

use xpst_provider::http::fake::{reply, RecordingAdapter};
use xpst_provider::http::{HttpFailure, HttpFailureKind, HttpMethod};
use xpst_provider_rumble::{
    HttpTransport, MediaSource, PublishRequest, Publisher, RumbleConfig, DEFAULT_API_URL,
    DEFAULT_UPLOAD_PAGE_URL,
};

fn temp_clip() -> std::path::PathBuf {
    // A per-call directory: the tests in this file run in parallel, and a
    // shared path lets one test's write truncate the file another is reading.
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "xpst-rumble-live-{}-{sequence}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("clip.mp4");
    std::fs::write(&path, b"rendition bytes").expect("write clip");
    path
}

fn config(dir: &std::path::Path) -> RumbleConfig {
    RumbleConfig::from_fields(
        "SECRET-PARTNER-KEY",
        DEFAULT_API_URL,
        dir.join("handoff").display().to_string(),
        DEFAULT_UPLOAD_PAGE_URL,
    )
}

#[tokio::test]
async fn the_api_upload_is_mapped_onto_a_multipart_post_with_the_bearer_key() {
    let adapter = RecordingAdapter::scripted(vec![Ok(reply(
        200,
        br#"{"id":"abc123","url":"https://rumble.com/vabc123.html"}"#.to_vec(),
    ))]);
    let transport = HttpTransport::new(adapter);
    let video = temp_clip();
    let dir = video.parent().expect("parent").to_path_buf();
    let publisher = Publisher::new(&transport, config(&dir));

    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video.clone()),
            "Episode title\nbody copy",
        ))
        .await
        .expect("the script publishes");
    assert!(outcome.success);
    assert_eq!(outcome.post_id.as_deref(), Some("abc123"));
    assert_eq!(
        outcome.post_url.as_deref(),
        Some("https://rumble.com/vabc123.html")
    );

    let sent = transport.adapter().requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, HttpMethod::Post);
    assert_eq!(sent[0].url, "https://rumble.com/-/api/v1/media");
    assert_eq!(
        sent[0].header("authorization"),
        Some("Bearer SECRET-PARTNER-KEY")
    );
    let content_type = sent[0].header("content-type").expect("a content type");
    assert!(
        content_type.starts_with("multipart/form-data; boundary="),
        "{content_type}"
    );
    let boundary = content_type.split("boundary=").nth(1).expect("a boundary");
    let body = String::from_utf8_lossy(&sent[0].body);
    assert!(body.contains(&format!("--{boundary}\r\n")), "{body}");
    assert!(
        body.contains("name=\"title\"\r\n\r\nEpisode title\r\n"),
        "{body}"
    );
    assert!(
        body.contains("name=\"description\"\r\n\r\nbody copy\r\n"),
        "{body}"
    );
    assert!(
        body.contains("name=\"visibility\"\r\n\r\npublic\r\n"),
        "{body}"
    );
    assert!(
        body.contains("name=\"video\"; filename=\"clip.mp4\"\r\nContent-Type: video/mp4\r\n\r\n"),
        "{body}"
    );
    assert!(body.contains("rendition bytes"), "{body}");
    assert!(body.ends_with(&format!("--{boundary}--\r\n")), "{body}");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_non_object_2xx_body_is_wrapped_like_the_python_transport() {
    let adapter = RecordingAdapter::scripted(vec![Ok(reply(200, b"[\"a\", 1]".to_vec()))]);
    let transport = HttpTransport::new(adapter);
    let video = temp_clip();
    let dir = video.parent().expect("parent").to_path_buf();
    let publisher = Publisher::new(&transport, config(&dir));

    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video),
            "Episode",
        ))
        .await
        .expect("the script answers");
    assert!(!outcome.success);
    assert_eq!(outcome.retryable, Some(false));
    assert_eq!(
        outcome.error.as_deref(),
        Some("RUMBLE_UPLOAD_UNVERIFIED: response had no video id ({'id': None, 'raw': ['a', 1]})")
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_403_is_a_retryable_upload_error() {
    let adapter = RecordingAdapter::scripted(vec![Ok(reply(403, b"forbidden".to_vec()))]);
    let transport = HttpTransport::new(adapter);
    let video = temp_clip();
    let dir = video.parent().expect("parent").to_path_buf();
    let publisher = Publisher::new(&transport, config(&dir));

    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video),
            "Episode",
        ))
        .await
        .expect("a 403 is an outcome");
    assert!(!outcome.success);
    assert_eq!(outcome.retryable, Some(true));
    assert_eq!(
        outcome.error.as_deref(),
        Some("RUMBLE_UPLOAD_ERROR: HTTP 403 from https://rumble.com/-/api/v1/media")
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_connect_failure_is_pre_send_and_a_timeout_is_not() {
    let connect = HttpTransport::new(RecordingAdapter::scripted(vec![Err(HttpFailure::new(
        HttpFailureKind::Connect,
        "dns failure",
    ))]));
    let video = temp_clip();
    let dir = video.parent().expect("parent").to_path_buf();
    let publisher = Publisher::new(&connect, config(&dir));
    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video.clone()),
            "Episode",
        ))
        .await
        .expect("a transport failure is an outcome");
    assert_eq!(outcome.code(), Some("RUMBLE_UPLOAD_ERROR"));
    assert_eq!(outcome.retryable, Some(true));
    assert_eq!(
        outcome.error.as_deref(),
        Some("RUMBLE_UPLOAD_ERROR: connection failed: dns failure")
    );

    let timeout = HttpTransport::new(RecordingAdapter::scripted(vec![Err(HttpFailure::new(
        HttpFailureKind::Timeout,
        "no answer",
    ))]));
    let publisher = Publisher::new(&timeout, config(&dir));
    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video),
            "Episode",
        ))
        .await
        .expect("a transport failure is an outcome");
    assert_eq!(
        outcome.error.as_deref(),
        Some("RUMBLE_UPLOAD_ERROR: timed out: no answer")
    );
    std::fs::remove_dir_all(&dir).ok();
}
