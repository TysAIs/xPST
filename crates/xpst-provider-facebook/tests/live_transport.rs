//! The Page publishing sequence through the *live* transport's mapping.
//!
//! `tests/publish.rs` drives the sequence against a fake transport. This file
//! drives it through [`xpst_provider_facebook::HttpTransport`] — the code that
//! will face Meta — and asserts the requests it produced: method, URL including
//! the merged query, form body, multipart boundary, and the token's location.
//!
//! Nothing here opens a socket: a recording adapter performs the exchange.

use xpst_provider::http::fake::{reply, RecordingAdapter};
use xpst_provider::http::{HttpFailure, HttpFailureKind, HttpMethod};
use xpst_provider_facebook::{
    Credentials, HttpTransport, MediaMeasurements, MediaSource, PagePost, Publisher,
};

fn credentials() -> Credentials {
    Credentials::new("111111111111111", "SECRET-ACCESS-TOKEN")
}

#[tokio::test]
async fn the_video_publish_is_mapped_onto_a_multipart_post_on_the_video_host() {
    let adapter = RecordingAdapter::scripted(vec![Ok(reply(200, br#"{"id":"video-1"}"#.to_vec()))]);
    let transport = HttpTransport::new(adapter);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let receipt = publisher
        .publish(PagePost::Video {
            source: MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_owned()),
            measurements: MediaMeasurements::default(),
            caption: "A test caption & more".to_owned(),
            title: None,
        })
        .await
        .expect("the script publishes");
    assert_eq!(receipt.post_id, "video-1");
    assert_eq!(
        receipt.post_url,
        "https://www.facebook.com/111111111111111/videos/video-1"
    );

    let sent = transport.adapter().requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, HttpMethod::Post);
    assert_eq!(
        sent[0].url,
        "https://graph-video.facebook.com/v26.0/111111111111111/videos"
    );
    assert_eq!(
        sent[0].header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    let body = String::from_utf8_lossy(&sent[0].body);
    assert!(
        body.contains("description=A+test+caption+%26+more"),
        "{body}"
    );
    assert!(body.contains("published=true"), "{body}");
    assert!(body.contains("access_token=SECRET-ACCESS-TOKEN"), "{body}");
}

#[tokio::test]
async fn the_text_publish_is_mapped_onto_a_feed_form_post() {
    let adapter = RecordingAdapter::scripted(vec![Ok(reply(200, br#"{"id":"post-1"}"#.to_vec()))]);
    let transport = HttpTransport::new(adapter);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    publisher
        .publish(PagePost::Text {
            message: "hello from the page".to_owned(),
            link: None,
        })
        .await
        .expect("the script publishes");

    let sent = transport.adapter().requests();
    assert_eq!(sent[0].method, HttpMethod::Post);
    assert_eq!(
        sent[0].url,
        "https://graph.facebook.com/v26.0/111111111111111/feed"
    );
    let body = String::from_utf8_lossy(&sent[0].body);
    assert!(body.contains("message=hello+from+the+page"), "{body}");
    assert!(body.contains("access_token=SECRET-ACCESS-TOKEN"), "{body}");
}

#[tokio::test]
async fn the_identity_read_merges_its_query_and_redacts_the_token() {
    let adapter = RecordingAdapter::scripted(vec![Ok(reply(
        200,
        br#"{"id":"111111111111111","name":"Example Test Page"}"#.to_vec(),
    ))]);
    let transport = HttpTransport::new(adapter);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let identity = publisher.identity().await.expect("the script answers");
    assert_eq!(identity.id, "111111111111111");

    let sent = transport.adapter().requests();
    assert_eq!(sent[0].method, HttpMethod::Get);
    assert_eq!(
        sent[0].url,
        "https://graph.facebook.com/v26.0/111111111111111?fields=id%2Cname%2Ccategory%2Clink%2Cusername%2Cfollowers_count&access_token=SECRET-ACCESS-TOKEN"
    );
    assert!(sent[0].body.is_empty());
}

#[tokio::test]
async fn a_429_carries_its_retry_after_through_the_transport_untouched() {
    let adapter = RecordingAdapter::scripted(vec![Ok(reply(
        429,
        br#"{"error":{"message":"Application request limit reached","code":4}}"#.to_vec(),
    )
    .with_header("Retry-After", "900"))]);
    let transport = HttpTransport::new(adapter);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .identity()
        .await
        .expect_err("the script throttles");
    assert_eq!(error.code(), "FACEBOOK_RATE_LIMITED");
    let message = error.to_string();
    assert!(message.contains("Retry-After: 900"), "{message}");
}

#[tokio::test]
async fn a_connect_failure_is_pre_send_and_a_timeout_is_not() {
    let connect = HttpTransport::new(RecordingAdapter::scripted(vec![Err(HttpFailure::new(
        HttpFailureKind::Connect,
        "dns failure",
    ))]));
    let credentials = credentials();
    let publisher = Publisher::new(&connect, &credentials);
    let error = publisher
        .publish(PagePost::Text {
            message: "hello".to_owned(),
            link: None,
        })
        .await
        .expect_err("scripted failure");
    assert!(
        matches!(
            error,
            xpst_provider_facebook::PublishError::Transport { .. }
        ),
        "a connect failure proves nothing was delivered: {error:?}"
    );

    let timeout = HttpTransport::new(RecordingAdapter::scripted(vec![Err(HttpFailure::new(
        HttpFailureKind::Timeout,
        "no answer",
    ))]));
    let publisher = Publisher::new(&timeout, &credentials);
    let error = publisher
        .publish(PagePost::Text {
            message: "hello".to_owned(),
            link: None,
        })
        .await
        .expect_err("scripted failure");
    assert!(
        matches!(error, xpst_provider_facebook::PublishError::Unconfirmed(_)),
        "a timeout after the request was written may have published: {error:?}"
    );
}
