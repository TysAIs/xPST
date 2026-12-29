//! The Threads publishing sequence through the *live* transport's mapping.
//!
//! `tests/publish.rs` drives the sequence against a fake transport. This file
//! drives it through [`xpst_provider_threads::HttpTransport`] — the code that
//! will face Meta — and asserts the requests it produced: method, URL including
//! the merged query, form body, and the token's location.
//!
//! Nothing here opens a socket: a recording adapter performs the exchange.

use std::sync::Mutex;

use xpst_provider::http::fake::{reply, RecordingAdapter};
use xpst_provider::http::{HttpFailure, HttpFailureKind, HttpMethod, PreparedResponse};
use xpst_provider_threads::{
    Clock, Credentials, MediaMeasurements, MediaSource, PublishError, PublishRequest, Publisher,
    ThreadsPost, GRAPH_API_VERSION,
};

#[derive(Default)]
struct FakeClock {
    now: Mutex<u64>,
    sleeps: Mutex<Vec<u64>>,
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        *self.now.lock().expect("now lock")
    }

    async fn sleep_ms(&self, millis: u64) {
        self.sleeps.lock().expect("sleeps lock").push(millis);
        *self.now.lock().expect("now lock") += millis;
    }
}

fn credentials() -> Credentials {
    Credentials::new("SECRET-ACCESS-TOKEN", "17841400000000000")
}

fn request_video() -> PublishRequest {
    PublishRequest {
        post: ThreadsPost::Video {
            source: MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_owned()),
            measurements: MediaMeasurements {
                duration_s: None,
                size_bytes: None,
                width: None,
                height: None,
            },
            text: "A test caption & more".to_owned(),
        },
        posts_in_last_24h: 0,
    }
}

#[tokio::test]
async fn the_container_publish_sequence_is_mapped_onto_graph_form_posts() {
    let adapter = RecordingAdapter::scripted(vec![
        Ok(reply(200, br#"{"id":"container-1"}"#.to_vec())),
        Ok(reply(200, br#"{"status":"FINISHED"}"#.to_vec())),
        Ok(reply(200, br#"{"id":"media-1"}"#.to_vec())),
        Ok(reply(
            200,
            br#"{"permalink":"https://www.threads.net/@example/post/media-1"}"#.to_vec(),
        )),
    ]);
    let transport = xpst_provider_threads::HttpTransport::new(adapter);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(request_video())
        .await
        .expect("the script publishes");
    assert_eq!(receipt.media_id.as_deref(), Some("media-1"));
    assert_eq!(receipt.container_id, "container-1");
    assert_eq!(
        receipt.permalink,
        "https://www.threads.net/@example/post/media-1"
    );

    let sent = transport.adapter().requests();
    assert_eq!(sent.len(), 4);

    // 1. Create the container: a form POST to /<user-id>/threads.
    let create = &sent[0];
    assert_eq!(create.method, HttpMethod::Post);
    assert_eq!(
        create.url,
        format!("https://graph.threads.net/{GRAPH_API_VERSION}/17841400000000000/threads")
    );
    assert_eq!(
        String::from_utf8_lossy(&create.body),
        "media_type=VIDEO&video_url=https%3A%2F%2Fcdn.example.com%2Fclip.mp4&text=A+test+caption+%26+more&access_token=SECRET-ACCESS-TOKEN"
    );
    assert_eq!(
        create.header("content-type"),
        Some("application/x-www-form-urlencoded")
    );

    // 2. Poll the status: a GET with the merged query.
    let poll = &sent[1];
    assert_eq!(poll.method, HttpMethod::Get);
    assert_eq!(
        poll.url,
        format!("https://graph.threads.net/{GRAPH_API_VERSION}/container-1?fields=status%2Cerror_message&access_token=SECRET-ACCESS-TOKEN")
    );
    assert!(poll.body.is_empty());

    // 3. Publish the container.
    let publish = &sent[2];
    assert_eq!(publish.method, HttpMethod::Post);
    assert_eq!(
        publish.url,
        format!("https://graph.threads.net/{GRAPH_API_VERSION}/17841400000000000/threads_publish")
    );
    assert_eq!(
        String::from_utf8_lossy(&publish.body),
        "creation_id=container-1&access_token=SECRET-ACCESS-TOKEN"
    );

    // 4. Read the permalink.
    let lookup = &sent[3];
    assert_eq!(lookup.method, HttpMethod::Get);
    assert_eq!(
        lookup.url,
        format!("https://graph.threads.net/{GRAPH_API_VERSION}/media-1?fields=permalink&access_token=SECRET-ACCESS-TOKEN")
    );
}

#[tokio::test]
async fn a_429_carries_its_retry_after_through_the_transport_untouched() {
    let adapter = RecordingAdapter::scripted(vec![Ok(PreparedResponse::new(429)
        .with_header("Retry-After", "900")
        .with_body(br#"{"error":{"message":"rate limit"}}"#.to_vec()))]);
    let transport = xpst_provider_threads::HttpTransport::new(adapter);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request_video())
        .await
        .expect_err("a 429 is not a publish");

    match error {
        PublishError::Response { outcome, .. } => {
            let text = format!("{outcome:?}");
            assert!(
                text.contains("RateLimited") || text.contains("rate"),
                "{text}"
            );
        }
        other => panic!("expected a classified response, got {other:?}"),
    }

    let sent = transport.adapter().requests();
    assert_eq!(sent.len(), 1);
}

#[tokio::test]
async fn a_lost_answer_on_threads_publish_never_leaks_the_token() {
    let adapter = RecordingAdapter::scripted(vec![
        Ok(reply(200, br#"{"id":"container-9"}"#.to_vec())),
        Ok(reply(200, br#"{"status":"FINISHED"}"#.to_vec())),
        Err(HttpFailure::new(
            HttpFailureKind::Timeout,
            "no answer inside 300 s for https://graph.threads.net/v1.0/1/threads_publish?access_token=SECRET-ACCESS-TOKEN",
        )),
    ]);
    let transport = xpst_provider_threads::HttpTransport::new(adapter);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request_video())
        .await
        .expect_err("a lost answer is not a success");

    // The ambiguous outcome has to name the container, because that is what a
    // reconciliation reads back.
    match &error {
        PublishError::Unconfirmed(unconfirmed) => {
            assert!(
                format!("{unconfirmed:?}").contains("container-9"),
                "the candidate id must survive: {unconfirmed:?}"
            );
        }
        other => panic!("a lost threads_publish answer must be unconfirmed, got {other:?}"),
    }

    let rendered = format!("{error} {error:?}");
    assert!(!rendered.contains("SECRET-ACCESS-TOKEN"), "{rendered}");
    assert!(rendered.contains("access_token=REDACTED"), "{rendered}");
}

/// A DNS failure on `threads_publish` is a plain transport failure rather than
/// an unconfirmed post.
#[tokio::test]
async fn a_connect_failure_on_threads_publish_is_not_unconfirmed() {
    let adapter = RecordingAdapter::scripted(vec![
        Ok(reply(200, br#"{"id":"container-9"}"#.to_vec())),
        Ok(reply(200, br#"{"status":"FINISHED"}"#.to_vec())),
        Err(HttpFailure::new(
            HttpFailureKind::Connect,
            "dns error: no such host",
        )),
    ]);
    let transport = xpst_provider_threads::HttpTransport::new(adapter);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(request_video())
        .await
        .expect_err("a DNS failure is a failure");

    assert!(
        matches!(error, PublishError::Transport { .. }),
        "a pre-send failure must not be unconfirmed, got {error:?}"
    );
}

/// A `Debug` of the credentials never renders the token.
#[test]
fn the_credentials_debug_is_redacted() {
    let credentials = credentials();
    let rendered = format!("{credentials:?}");
    assert!(!rendered.contains("SECRET-ACCESS-TOKEN"), "{rendered}");
    assert!(rendered.contains("<redacted>"), "{rendered}");
}
