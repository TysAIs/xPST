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
use std::sync::Mutex;

use xpst_provider_threads::classify::ResponseOutcome;
use xpst_provider_threads::{
    Clock, ContainerState, Credentials, HttpRequest, HttpResponse, MediaMeasurements, MediaSource,
    Method, PublishError, PublishRequest, Publisher, Stage, ThreadsPost, Transport, TransportError,
    TransportErrorKind,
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

impl Clock for FakeClock {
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

fn container_created(id: &str) -> HttpResponse {
    json(200, &format!(r#"{{"id":"{id}"}}"#))
}

fn status(state: &str) -> HttpResponse {
    json(200, &format!(r#"{{"status":"{state}"}}"#))
}

fn status_with_error(state: &str, error_message: &str) -> HttpResponse {
    json(
        200,
        &format!(r#"{{"status":"{state}","error_message":"{error_message}"}}"#),
    )
}

fn published(id: &str) -> HttpResponse {
    json(200, &format!(r#"{{"id":"{id}"}}"#))
}

fn permalink(url: &str) -> HttpResponse {
    json(200, &format!(r#"{{"permalink":"{url}"}}"#))
}

fn credentials() -> Credentials {
    Credentials::new("test-token", "17841400000000000")
}

fn text_request(text: &str) -> PublishRequest {
    PublishRequest {
        post: ThreadsPost::Text {
            text: text.to_string(),
        },
        posts_in_last_24h: 0,
    }
}

fn video_request(text: &str) -> PublishRequest {
    PublishRequest {
        post: ThreadsPost::Video {
            source: MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string()),
            measurements: MediaMeasurements {
                duration_s: None,
                size_bytes: None,
                width: None,
                height: None,
            },
            text: text.to_string(),
        },
        posts_in_last_24h: 0,
    }
}

// ── the happy paths ─────────────────────────────────────────────────────────

#[tokio::test]
async fn a_text_post_creates_a_text_container_publishes_it_and_reads_the_permalink() {
    let transport = FakeTransport::new(vec![
        container_created("container-1"),
        published("media-1"),
        permalink("https://www.threads.net/@example/post/media-1"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(text_request("Hello from xPST & friends"))
        .await
        .expect("the scripted publish must succeed");

    assert_eq!(receipt.media_id.as_deref(), Some("media-1"));
    assert_eq!(receipt.container_id, "container-1");
    assert_eq!(receipt.status_polls, 0, "a text container needs no poll");
    assert_eq!(
        receipt.permalink,
        "https://www.threads.net/@example/post/media-1"
    );
    assert_eq!(transport.request_count(), 3);

    let sent = transport.requests();

    // 1. Create the TEXT container.
    let create = &sent[0];
    assert_eq!(create.method, Method::PostForm);
    assert_eq!(
        create.url,
        "https://graph.threads.net/v1.0/17841400000000000/threads"
    );
    assert_eq!(create.form_value("media_type"), Some("TEXT"));
    assert_eq!(create.form_value("text"), Some("Hello from xPST & friends"));
    assert_eq!(create.form_value("access_token"), Some("test-token"));
    assert_eq!(create.form_value("video_url"), None);

    // 2. Publish the container.
    let publish = &sent[1];
    assert_eq!(publish.method, Method::PostForm);
    assert_eq!(
        publish.url,
        "https://graph.threads.net/v1.0/17841400000000000/threads_publish"
    );
    assert_eq!(publish.form_value("creation_id"), Some("container-1"));
    assert_eq!(publish.form_value("access_token"), Some("test-token"));

    // 3. Read the permalink.
    let lookup = &sent[2];
    assert_eq!(lookup.method, Method::Get);
    assert_eq!(lookup.url, "https://graph.threads.net/v1.0/media-1");
    assert_eq!(lookup.query_value("fields"), Some("permalink"));
    assert_eq!(lookup.query_value("access_token"), Some("test-token"));

    assert!(clock.sleeps().is_empty(), "a text post never sleeps");
}

#[tokio::test]
async fn a_video_post_creates_a_video_container_polls_until_finished_then_publishes() {
    let transport = FakeTransport::new(vec![
        container_created("container-1"),
        status("FINISHED"),
        published("media-1"),
        permalink("https://www.threads.net/@example/post/media-1"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(video_request("caption"))
        .await
        .expect("the scripted publish must succeed");

    assert_eq!(receipt.media_id.as_deref(), Some("media-1"));
    assert_eq!(receipt.container_id, "container-1");
    assert_eq!(receipt.status_polls, 1);
    assert_eq!(transport.request_count(), 4);

    let sent = transport.requests();

    // 1. Create the VIDEO container with the public URL and the text.
    let create = &sent[0];
    assert_eq!(create.method, Method::PostForm);
    assert_eq!(
        create.url,
        "https://graph.threads.net/v1.0/17841400000000000/threads"
    );
    assert_eq!(create.form_value("media_type"), Some("VIDEO"));
    assert_eq!(
        create.form_value("video_url"),
        Some("https://cdn.example.com/clip.mp4")
    );
    assert_eq!(create.form_value("text"), Some("caption"));
    assert_eq!(create.form_value("access_token"), Some("test-token"));

    // 2. Poll the container status. Exactly ONE `fields` parameter, and it asks
    //    for `error_message` too — the only place Meta says why processing failed.
    let poll = &sent[1];
    assert_eq!(poll.method, Method::Get);
    assert_eq!(poll.url, "https://graph.threads.net/v1.0/container-1");
    assert_eq!(poll.query_value("fields"), Some("status,error_message"));
    assert_eq!(
        poll.query.iter().filter(|(key, _)| key == "fields").count(),
        1,
        "the status request must carry exactly one `fields` parameter"
    );
    assert!(
        !poll.url.contains("fields="),
        "the query belongs in `query`, not baked into the URL: {}",
        poll.url
    );

    // 3. Publish the container.
    let publish = &sent[2];
    assert_eq!(
        publish.url,
        "https://graph.threads.net/v1.0/17841400000000000/threads_publish"
    );
    assert_eq!(publish.form_value("creation_id"), Some("container-1"));

    // 4. Read the permalink.
    let lookup = &sent[3];
    assert_eq!(lookup.url, "https://graph.threads.net/v1.0/media-1");
    assert_eq!(lookup.query_value("fields"), Some("permalink"));

    assert!(
        clock.sleeps().is_empty(),
        "a FINISHED container needs no wait"
    );
}

#[tokio::test]
async fn an_in_progress_container_is_polled_again_instead_of_published_early() {
    let transport = FakeTransport::new(vec![
        container_created("container-1"),
        status("IN_PROGRESS"),
        status("FINISHED"),
        published("media-1"),
        permalink("https://www.threads.net/@example/post/media-1"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(video_request("caption"))
        .await
        .expect("the scripted publish must succeed");

    assert_eq!(receipt.status_polls, 2, "IN_PROGRESS must poll again");
    assert_eq!(clock.sleeps(), vec![2_000], "the first delay is 2 s");
    let sent = transport.requests();
    let status_calls = sent
        .iter()
        .filter(|request| request.query_value("fields") == Some("status,error_message"))
        .count();
    assert_eq!(status_calls, 2);
}

#[tokio::test]
async fn a_published_status_is_accepted_as_ready() {
    let transport = FakeTransport::new(vec![
        container_created("container-1"),
        status("PUBLISHED"),
        published("media-1"),
        permalink("https://www.threads.net/@example/post/media-1"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(video_request("caption"))
        .await
        .expect("PUBLISHED is a ready status");
    assert_eq!(receipt.media_id.as_deref(), Some("media-1"));
    assert_eq!(receipt.status_polls, 1);
}

#[tokio::test]
async fn a_failed_permalink_lookup_falls_back_to_the_id_based_url() {
    let transport = FakeTransport::new(vec![
        container_created("container-1"),
        status("FINISHED"),
        published("media-1"),
        json(500, r#"{"error":{"message":"nope"}}"#),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(video_request("caption"))
        .await
        .expect("a failed permalink lookup must not turn a publish into an error");
    assert_eq!(receipt.media_id.as_deref(), Some("media-1"));
    assert_eq!(
        receipt.permalink,
        "https://www.threads.net/@17841400000000000/post/media-1"
    );
}

// ── terminal container states ───────────────────────────────────────────────

#[tokio::test]
async fn an_error_container_surfaces_metas_error_message_verbatim_and_never_publishes() {
    let transport = FakeTransport::new(vec![
        container_created("container-1"),
        status_with_error("ERROR", "FAILED_DOWNLOADING_VIDEO"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(video_request("caption"))
        .await
        .expect_err("an ERROR container is terminal");

    match error {
        PublishError::ContainerFailed { detail } => {
            assert_eq!(detail, "FAILED_DOWNLOADING_VIDEO");
        }
        other => panic!("expected a container failure, got {other:?}"),
    }
    assert_eq!(transport.request_count(), 2, "create + one status check");
    assert!(
        !transport
            .requests()
            .iter()
            .any(|request| request.url.ends_with("/threads_publish")),
        "a dead container must never be published"
    );
}

#[tokio::test]
async fn an_expired_container_is_reported_as_expired_and_never_publishes() {
    let transport = FakeTransport::new(vec![container_created("container-1"), status("EXPIRED")]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(video_request("caption"))
        .await
        .expect_err("an EXPIRED container is terminal");
    assert!(matches!(error, PublishError::ContainerExpired { .. }));
    assert!(!error.is_retryable());
    assert_eq!(transport.request_count(), 2);
}

// ── the poll ladder and its bounds ──────────────────────────────────────────

#[tokio::test]
async fn the_poll_ladder_doubles_from_two_seconds_and_caps_at_sixty() {
    // Enough IN_PROGRESS answers to walk the ladder past the cap.
    let mut script = vec![container_created("container-1")];
    for _ in 0..8 {
        script.push(status("IN_PROGRESS"));
    }
    script.push(status("FINISHED"));
    script.push(published("media-1"));
    script.push(permalink("https://www.threads.net/@example/post/media-1"));

    let transport = FakeTransport::new(script);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(video_request("caption"))
        .await
        .expect("the scripted publish must succeed");
    assert_eq!(receipt.status_polls, 9);
    assert_eq!(
        clock.sleeps(),
        vec![2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000, 60_000],
        "2 s, doubling, capped at 60 s"
    );
}

#[tokio::test]
async fn a_poll_that_runs_out_of_budget_is_unconfirmed_with_the_container_id() {
    // The default budget is 300 s: 2+4+8+16+32+60+60+60 = 242 s of sleeps, and
    // the next 60 s would pass 300 s, so the loop stops after 9 checks.
    let mut script = vec![container_created("container-1")];
    for _ in 0..12 {
        script.push(status("IN_PROGRESS"));
    }

    let transport = FakeTransport::new(script);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(video_request("caption"))
        .await
        .expect_err("an unfinished container must time out, not loop");

    match error {
        PublishError::Unconfirmed(ref unconfirmed) => {
            assert_eq!(
                unconfirmed.platform,
                xpst_provider_threads::Platform::Threads
            );
            assert_eq!(
                unconfirmed.operation,
                xpst_provider_threads::Operation::PublishContainer
            );
            assert_eq!(unconfirmed.container_id(), Some("container-1"));
            assert!(
                unconfirmed.detail.contains("did not reach FINISHED"),
                "{}",
                unconfirmed.detail
            );
            assert!(
                unconfirmed.detail.contains("24 hours"),
                "the message must say the container can be resumed: {}",
                unconfirmed.detail
            );
        }
        other => panic!("a poll timeout must be Unconfirmed, got {other:?}"),
    }
    assert_eq!(error.code(), "threads.unconfirmed");
    assert!(
        !error.is_retryable(),
        "an unconfirmed outcome must be reconciled first"
    );
    assert_eq!(
        clock.sleeps(),
        vec![2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000, 60_000],
        "the sleeps stop before the next one would pass the 300 s budget"
    );
    assert_eq!(
        transport.request_count(),
        10,
        "create + nine status checks; threads_publish is never sent"
    );
    assert!(
        !transport
            .requests()
            .iter()
            .any(|request| request.url.ends_with("/threads_publish")),
        "a container that never finished must not be published"
    );
}

#[tokio::test]
async fn a_transient_status_query_failure_does_not_abort_the_poll() {
    let transport = FakeTransport::new(vec![
        container_created("container-1"),
        json(503, r#"{"error":{"message":"status query failed"}}"#),
        status("FINISHED"),
        published("media-1"),
        permalink("https://www.threads.net/@example/post/media-1"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(video_request("caption"))
        .await
        .expect("one flaky status GET is retried; the post still publishes");
    assert_eq!(receipt.media_id.as_deref(), Some("media-1"));
    assert_eq!(receipt.status_polls, 2);
}

#[tokio::test]
async fn a_non_transient_status_failure_is_returned_immediately() {
    let transport = FakeTransport::new(vec![
        container_created("container-1"),
        json(
            401,
            r#"{"error":{"message":"Invalid OAuth access token","code":190}}"#,
        ),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(video_request("caption"))
        .await
        .expect_err("a refused token cannot be retried into success");
    assert!(
        matches!(&error, PublishError::Response { stage: Stage::PollStatus, outcome } if outcome.needs_human()),
        "got {error:?}"
    );
    assert_eq!(transport.request_count(), 2, "no retry of a 401");
    assert!(clock.sleeps().is_empty());
}

#[tokio::test]
async fn a_five_minute_poll_cancels_cleanly_under_a_timeout() {
    use std::time::Duration;

    let transport = FakeTransport::new(vec![
        container_created("container-slow"),
        status("IN_PROGRESS"),
        status("IN_PROGRESS"),
        status("IN_PROGRESS"),
    ]);
    let clock = xpst_provider_threads::SystemClock::new();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_millis(250),
        publisher.publish(video_request("caption")),
    )
    .await;

    assert!(
        outcome.is_err(),
        "the poll must still be waiting when the timeout fires"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "the wait must be cancelled promptly, not run to its 2 s first delay: {elapsed:?}"
    );
    // create + exactly one status check: the sleep after it was cut.
    assert_eq!(
        transport.request_count(),
        2,
        "the loop must be parked in the sleep, not spinning"
    );
}

// ── the lost answer on threads_publish ──────────────────────────────────────

#[tokio::test]
async fn a_lost_answer_on_threads_publish_is_unconfirmed_with_the_container_id() {
    let transport = FakeTransport::with_steps(vec![
        Ok(container_created("container-1")),
        Ok(status("FINISHED")),
        Err(TransportError::post_send("connection reset by peer")),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(video_request("caption"))
        .await
        .expect_err("a lost threads_publish answer cannot be a success");

    match &error {
        PublishError::Unconfirmed(unconfirmed) => {
            assert_eq!(
                unconfirmed.platform,
                xpst_provider_threads::Platform::Threads
            );
            assert_eq!(unconfirmed.container_id(), Some("container-1"));
            assert_eq!(unconfirmed.primary_candidate(), Some("container-1"));
            assert!(
                unconfirmed.detail.contains("connection reset"),
                "{}",
                unconfirmed.detail
            );
        }
        other => panic!("expected an unconfirmed outcome, got {other:?}"),
    }
    let message = error.to_string();
    assert!(
        !message.contains("could not be sent"),
        "a request that was written may have arrived: {message}"
    );
    assert!(
        message.contains("https://graph.threads.net"),
        "the message must name the read-back that settles it: {message}"
    );
    assert!(
        message.contains("may have been accepted"),
        "the message must say the outcome is unknown, not that it failed: {message}"
    );
    assert_eq!(error.code(), "threads.unconfirmed");
    assert!(!error.is_retryable());
    assert_eq!(
        transport
            .requests()
            .iter()
            .filter(|request| request.url.ends_with("/threads_publish"))
            .count(),
        1,
        "nothing was retried behind our back"
    );
}

#[tokio::test]
async fn a_pre_send_publish_failure_is_not_unconfirmed() {
    let transport = FakeTransport::with_steps(vec![
        Ok(container_created("container-p")),
        Ok(status("FINISHED")),
        Err(TransportError::new(
            TransportErrorKind::PreSend,
            "dns failure",
        )),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(video_request("caption"))
        .await
        .expect_err("a DNS failure is a failure");

    match error {
        PublishError::Transport { stage, detail } => {
            assert_eq!(stage, Stage::Publish);
            assert!(detail.contains("dns"), "{detail}");
        }
        other => panic!("a pre-send failure must not be unconfirmed, got {other:?}"),
    }
}

#[tokio::test]
async fn a_5xx_on_threads_publish_is_unconfirmed_with_the_container() {
    let transport = FakeTransport::new(vec![
        container_created("container-5"),
        status("FINISHED"),
        json(502, r#"{"error":{"message":"Bad gateway"}}"#),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(video_request("caption"))
        .await
        .expect_err("a 502 may have committed");

    match error {
        PublishError::Unconfirmed(unconfirmed) => {
            assert_eq!(unconfirmed.container_id(), Some("container-5"));
        }
        other => panic!("a 5xx on threads_publish must be unconfirmed, got {other:?}"),
    }
}

#[tokio::test]
async fn a_2xx_without_a_media_id_is_unconfirmed() {
    let transport = FakeTransport::new(vec![
        container_created("container-6"),
        status("FINISHED"),
        json(200, r#"{"ok":true}"#),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(video_request("caption"))
        .await
        .expect_err("a 2xx without an id cannot be a success");
    assert!(
        matches!(error, PublishError::Unconfirmed(_)),
        "got {error:?}"
    );
}

// ── resume_publish: read back before publishing again ───────────────────────

#[tokio::test]
async fn a_readback_that_finds_the_post_resolves_it_without_publishing_again() {
    let transport = FakeTransport::new(vec![status("PUBLISHED")]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let unconfirmed = xpst_provider_threads::Unconfirmed::new(
        xpst_provider_threads::Platform::Threads,
        xpst_provider_threads::Operation::PublishContainer,
        vec![xpst_provider_threads::Candidate::container("container-1")],
        xpst_provider_threads::Reconciliation::ReadContainerStatus {
            container_id: "container-1".to_string(),
            url: "https://graph.threads.net/v1.0/container-1?fields=status,error_message"
                .to_string(),
        },
        "the answer was lost",
    );

    let receipt = publisher
        .resume_publish(&unconfirmed)
        .await
        .expect("PUBLISHED resolves the outcome");
    assert_eq!(receipt.media_id, None, "the media id has to be looked up");
    assert_eq!(receipt.container_id, "container-1");
    assert_eq!(
        transport
            .requests()
            .iter()
            .filter(|request| request.url.ends_with("/threads_publish"))
            .count(),
        0,
        "a published container must not be published again"
    );
}

#[tokio::test]
async fn a_readback_that_finds_a_finished_container_publishes_exactly_once() {
    let transport = FakeTransport::new(vec![
        status("FINISHED"),
        published("media-1"),
        permalink("https://www.threads.net/@example/post/media-1"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let unconfirmed = xpst_provider_threads::Unconfirmed::new(
        xpst_provider_threads::Platform::Threads,
        xpst_provider_threads::Operation::PublishContainer,
        vec![xpst_provider_threads::Candidate::container("container-1")],
        xpst_provider_threads::Reconciliation::ReadContainerStatus {
            container_id: "container-1".to_string(),
            url: "https://graph.threads.net/v1.0/container-1?fields=status,error_message"
                .to_string(),
        },
        "the answer was lost",
    );

    let receipt = publisher
        .resume_publish(&unconfirmed)
        .await
        .expect("FINISHED publishes once");
    assert_eq!(receipt.media_id.as_deref(), Some("media-1"));
    assert_eq!(
        transport
            .requests()
            .iter()
            .filter(|request| request.url.ends_with("/threads_publish"))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_readback_that_finds_an_error_container_is_a_terminal_failure() {
    let transport =
        FakeTransport::new(vec![status_with_error("ERROR", "FAILED_DOWNLOADING_VIDEO")]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let unconfirmed = xpst_provider_threads::Unconfirmed::new(
        xpst_provider_threads::Platform::Threads,
        xpst_provider_threads::Operation::PublishContainer,
        vec![xpst_provider_threads::Candidate::container("container-1")],
        xpst_provider_threads::Reconciliation::ReadContainerStatus {
            container_id: "container-1".to_string(),
            url: "https://graph.threads.net/v1.0/container-1?fields=status,error_message"
                .to_string(),
        },
        "the answer was lost",
    );

    let error = publisher
        .resume_publish(&unconfirmed)
        .await
        .expect_err("an ERROR container is terminal");
    assert!(matches!(error, PublishError::ContainerFailed { .. }));
}

#[tokio::test]
async fn an_outcome_from_another_platform_is_not_reconciled_here() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let unconfirmed = xpst_provider_threads::Unconfirmed::new(
        xpst_provider_threads::Platform::Instagram,
        xpst_provider_threads::Operation::PublishContainer,
        vec![xpst_provider_threads::Candidate::container("container-1")],
        xpst_provider_threads::Reconciliation::ReadContainerStatus {
            container_id: "container-1".to_string(),
            url: "https://graph.facebook.com/v26.0/container-1".to_string(),
        },
        "the answer was lost",
    );

    let error = publisher
        .resume_publish(&unconfirmed)
        .await
        .expect_err("an Instagram outcome is not Threads' to reconcile");
    assert!(matches!(error, PublishError::CannotReconcile { .. }));
    assert_eq!(transport.request_count(), 0);
}

// ── classification: 401 and 429 ─────────────────────────────────────────────

#[tokio::test]
async fn a_401_on_create_is_an_auth_refusal_that_needs_a_human() {
    let transport = FakeTransport::new(vec![json(
        401,
        r#"{"error":{"message":"Invalid OAuth access token","type":"OAuthException","code":190,"error_subcode":463}}"#,
    )]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(text_request("hello"))
        .await
        .expect_err("a 401 is not a publish");

    match &error {
        PublishError::Response { stage, outcome } => {
            assert_eq!(*stage, Stage::CreateContainer);
            assert!(matches!(outcome, ResponseOutcome::AuthRejected { .. }));
            assert!(outcome.needs_human());
            assert!(!outcome.is_transient());
        }
        other => panic!("expected a classified response, got {other:?}"),
    }
    assert_eq!(error.code(), "threads.auth_rejected");
    assert!(!error.is_retryable());
    assert_eq!(transport.request_count(), 1);
}

#[tokio::test]
async fn a_429_on_create_is_rate_limited_with_the_declared_window() {
    let transport = FakeTransport::new(vec![HttpResponse::new(
        429,
        vec![("Retry-After".to_string(), "900".to_string())],
        r#"{"error":{"message":"Application request limit reached","code":4}}"#,
    )]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(text_request("hello"))
        .await
        .expect_err("a 429 is not a publish");

    match &error {
        PublishError::Response { outcome, .. } => match outcome {
            ResponseOutcome::RateLimited {
                retry_after_seconds,
                ..
            } => assert_eq!(*retry_after_seconds, Some(900)),
            other => panic!("expected a rate limit, got {other:?}"),
        },
        other => panic!("expected a classified response, got {other:?}"),
    }
    assert_eq!(error.code(), "threads.rate_limited");
    assert!(error.is_retryable());
    assert_eq!(transport.request_count(), 1);
}

// ── local-file refusal before any request ───────────────────────────────────

#[tokio::test]
async fn a_local_video_file_is_refused_before_any_request() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let request = PublishRequest {
        post: ThreadsPost::Video {
            source: MediaSource::LocalFile("/home/someone/clip.mp4".into()),
            measurements: MediaMeasurements {
                duration_s: Some(10.0),
                size_bytes: Some(1024),
                width: None,
                height: None,
            },
            text: "caption".to_string(),
        },
        posts_in_last_24h: 0,
    };

    let error = publisher
        .publish(request)
        .await
        .expect_err("a local file cannot be published to Threads");

    match error {
        PublishError::Refused(refusal) => {
            assert_eq!(refusal.code, "THREADS_NEEDS_URL");
            assert_eq!(
                refusal.message,
                xpst_core::content::THREADS_PUBLIC_URL_REQUIREMENT
            );
            assert!(refusal.message.contains("no upload endpoint"));
            assert!(refusal.message.contains("public server"));
            assert!(refusal.message.contains("Threads app"));
        }
        other => panic!("expected a local refusal, got {other:?}"),
    }
    assert_eq!(
        transport.request_count(),
        0,
        "the refusal must happen before any request"
    );
    assert!(clock.sleeps().is_empty());
}

#[tokio::test]
async fn a_loopback_video_url_is_refused_before_any_request() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let request = PublishRequest {
        post: ThreadsPost::Video {
            source: MediaSource::PublicUrl("https://localhost/clip.mp4".to_string()),
            measurements: MediaMeasurements {
                duration_s: None,
                size_bytes: None,
                width: None,
                height: None,
            },
            text: "caption".to_string(),
        },
        posts_in_last_24h: 0,
    };

    let error = publisher
        .publish(request)
        .await
        .expect_err("Meta cannot fetch localhost");
    assert!(
        matches!(&error, PublishError::Refused(refusal) if refusal.code == "threads.media.invalid_public_url"),
        "got {error:?}"
    );
    assert_eq!(transport.request_count(), 0);
}

// ── limits that are decided locally ─────────────────────────────────────────

#[tokio::test]
async fn a_text_of_five_hundred_characters_is_accepted_and_five_hundred_and_one_is_refused() {
    let transport = FakeTransport::new(vec![
        container_created("container-1"),
        published("media-1"),
        permalink("https://www.threads.net/@example/post/media-1"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let ok = "é".repeat(500);
    publisher
        .publish(text_request(&ok))
        .await
        .expect("500 characters must fit");

    let transport = FakeTransport::new(vec![]);
    let publisher = Publisher::new(&transport, &clock, &credentials);
    let error = publisher
        .publish(text_request(&"é".repeat(501)))
        .await
        .expect_err("501 characters is over the limit");
    match error {
        PublishError::Refused(refusal) => {
            assert_eq!(refusal.code, "THREADS_TEXT_TOO_LONG");
            assert!(refusal.message.contains("501"), "{}", refusal.message);
            assert!(refusal.message.contains("500"), "{}", refusal.message);
            assert!(
                refusal.message.contains("will not truncate"),
                "{}",
                refusal.message
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn an_empty_text_post_is_refused_before_any_request() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(text_request("   "))
        .await
        .expect_err("an empty text post is refused");
    assert!(
        matches!(&error, PublishError::Refused(refusal) if refusal.code == "THREADS_TEXT_EMPTY"),
        "got {error:?}"
    );
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_video_over_three_hundred_seconds_or_one_gib_is_refused_before_any_request() {
    let clock = FakeClock::default();
    let credentials = credentials();

    for (duration, bytes, expected_code) in [
        (Some(300.5), None, "threads.video.too_long"),
        (
            None,
            Some(1024 * 1024 * 1024 + 1),
            "threads.video.too_large",
        ),
    ] {
        let transport = FakeTransport::new(vec![]);
        let publisher = Publisher::new(&transport, &clock, &credentials);
        let request = PublishRequest {
            post: ThreadsPost::Video {
                source: MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string()),
                measurements: MediaMeasurements {
                    duration_s: duration,
                    size_bytes: bytes,
                    width: None,
                    height: None,
                },
                text: "caption".to_string(),
            },
            posts_in_last_24h: 0,
        };
        let error = publisher
            .publish(request)
            .await
            .expect_err("over the envelope must be refused");
        assert!(
            matches!(&error, PublishError::Refused(refusal) if refusal.code == expected_code),
            "expected {expected_code}, got {error:?}"
        );
        assert_eq!(transport.request_count(), 0);
    }

    // At the ceiling is accepted.
    let transport = FakeTransport::new(vec![
        container_created("container-1"),
        status("FINISHED"),
        published("media-1"),
        permalink("https://www.threads.net/@example/post/media-1"),
    ]);
    let publisher = Publisher::new(&transport, &clock, &credentials);
    let request = PublishRequest {
        post: ThreadsPost::Video {
            source: MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string()),
            measurements: MediaMeasurements {
                duration_s: Some(300.0),
                size_bytes: Some(1024 * 1024 * 1024),
                width: None,
                height: None,
            },
            text: "caption".to_string(),
        },
        posts_in_last_24h: 0,
    };
    publisher
        .publish(request)
        .await
        .expect("300 s and 1 GiB are inside the envelope");
}

#[tokio::test]
async fn the_daily_cap_refuses_at_two_hundred_fifty() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let mut request = text_request("hello");
    request.posts_in_last_24h = 250;
    let error = publisher
        .publish(request)
        .await
        .expect_err("250 posts in 24 h is the cap");
    assert!(
        matches!(&error, PublishError::Refused(refusal) if refusal.code == "threads.daily_cap.reached"),
        "got {error:?}"
    );
    assert_eq!(transport.request_count(), 0);
}

// ── delete, readback, identity ──────────────────────────────────────────────

#[tokio::test]
async fn delete_sends_a_graph_delete_and_confirms_it() {
    let transport = FakeTransport::new(vec![json(200, r#"{"success":true}"#)]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let report = publisher.delete("media-1").await;
    assert!(report.outcome.is_deleted());
    assert_eq!(report.post_id, "media-1");

    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::Delete);
    assert_eq!(sent[0].url, "https://graph.threads.net/v1.0/media-1");
    assert_eq!(sent[0].query_value("access_token"), Some("test-token"));
}

#[tokio::test]
async fn a_delete_that_answers_404_is_still_deleted() {
    let transport = FakeTransport::new(vec![json(
        404,
        r#"{"error":{"message":"Object does not exist","code":803}}"#,
    )]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let report = publisher.delete("media-1").await;
    assert!(report.outcome.is_deleted(), "404 is the same fact: gone");
}

#[tokio::test]
async fn a_delete_that_fails_is_pending_not_deleted() {
    let transport = FakeTransport::new(vec![json(
        401,
        r#"{"error":{"message":"Invalid OAuth access token","code":190}}"#,
    )]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let report = publisher.delete("media-1").await;
    assert!(!report.outcome.is_deleted());
    assert_eq!(report.outcome.as_str(), "pending");
    assert!(report.detail.is_some());
}

#[tokio::test]
async fn readback_asks_for_the_documented_fields_and_parses_them() {
    let transport = FakeTransport::new(vec![json(
        200,
        r#"{"id":"media-1","permalink":"https://www.threads.net/@example/post/media-1","media_type":"TEXT","text":"hello","timestamp":"2026-12-28T00:00:00+0000"}"#,
    )]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let readback = publisher
        .readback("media-1")
        .await
        .expect("the scripted readback answers");
    assert_eq!(readback.id, "media-1");
    assert_eq!(
        readback.permalink.as_deref(),
        Some("https://www.threads.net/@example/post/media-1")
    );
    assert_eq!(readback.media_type.as_deref(), Some("TEXT"));
    assert_eq!(readback.text.as_deref(), Some("hello"));
    assert_eq!(
        readback.timestamp.as_deref(),
        Some("2026-12-28T00:00:00+0000")
    );

    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::Get);
    assert_eq!(sent[0].url, "https://graph.threads.net/v1.0/media-1");
    assert_eq!(
        sent[0].query_value("fields"),
        Some("id,permalink,media_type,text,timestamp")
    );
}

#[tokio::test]
async fn identity_asks_for_id_and_username() {
    let transport = FakeTransport::new(vec![json(
        200,
        r#"{"id":"17841400000000000","username":"example_user"}"#,
    )]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let identity = publisher
        .identity()
        .await
        .expect("the scripted identity answers");
    assert_eq!(identity.id, "17841400000000000");
    assert_eq!(identity.username, "example_user");

    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::Get);
    assert_eq!(
        sent[0].url,
        "https://graph.threads.net/v1.0/17841400000000000"
    );
    assert_eq!(sent[0].query_value("fields"), Some("id,username"));
}

// ── the capability declaration ──────────────────────────────────────────────

#[test]
fn the_capability_declaration_states_the_refusal_before_any_publish() {
    let capabilities = xpst_provider_threads::provider_capabilities();
    assert_eq!(
        capabilities.platform,
        xpst_provider::contract::PlatformId::Threads
    );
    assert_eq!(
        capabilities.access_class,
        xpst_provider::contract::AccessClass::RestrictedApi
    );
    assert!(capabilities.supports_readback);
    assert!(capabilities.supports_delete);
    let video = capabilities
        .modality(xpst_provider::contract::ContentKind::Video)
        .expect("video modality");
    assert_eq!(
        video.transport,
        xpst_provider::contract::MediaTransportRule::PublicUrlOnly
    );
    assert_eq!(video.max_duration_seconds, Some(300));
    assert_eq!(video.max_bytes, Some(1024 * 1024 * 1024));
    let text = capabilities
        .modality(xpst_provider::contract::ContentKind::Text)
        .expect("text modality");
    assert_eq!(
        text.transport,
        xpst_provider::contract::MediaTransportRule::None
    );
    assert_eq!(capabilities.max_caption_chars, 500);
}

#[test]
fn the_container_state_enum_is_public_and_total() {
    assert!(ContainerState::Finished.is_terminal());
    assert!(ContainerState::Published.is_terminal());
    assert!(ContainerState::Error {
        detail: String::new()
    }
    .is_terminal());
    assert!(ContainerState::Expired {
        detail: String::new()
    }
    .is_terminal());
    assert!(!ContainerState::InProgress {
        raw: "IN_PROGRESS".to_string()
    }
    .is_terminal());
    assert!(!ContainerState::Unknown {
        raw: "?".to_string()
    }
    .is_terminal());
}
