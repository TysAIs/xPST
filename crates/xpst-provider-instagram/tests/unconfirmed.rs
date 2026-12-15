//! The ambiguous Instagram outcome, and the rule that settles it.
//!
//! `media_publish` is the call that creates the post, and Meta gives it no
//! idempotency key: a second call for the same container is a second post. So a
//! lost answer cannot be reported as "failed" — that invites the retry that
//! duplicates the post — and it cannot be reported as published, because nobody
//! saw a media id.
//!
//! These tests pin both halves of the fix: the transport failure is reported as
//! [`PublishError::Unconfirmed`] carrying the container id, and the way to finish
//! the job reads the container back *before* publishing again.
//!
//! `C-12` adds the other half: `resume_publish` handles **every** documented
//! `ContainerState`, so a container that is still transcoding is polled rather
//! than published early, and one that failed or expired is reported as a
//! terminal failure instead of being published anyway.

use std::collections::VecDeque;
use std::sync::Mutex;

use xpst_provider_instagram::{
    Candidate, Clock, ContainerState, Credentials, HttpRequest, HttpResponse, InstagramPost,
    MediaMeasurements, MediaSource, PublishError, PublishRequest, Publisher, Transport,
    TransportError, Unconfirmed,
};

// ── a transport that can lose an answer ────────────────────────────────────

/// One scripted step: a reply, or a request that never gets an answer.
enum Step {
    Reply(HttpResponse),
    /// The request was written and no answer came back.
    NoAnswer(&'static str),
}

struct ScriptedTransport {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl ScriptedTransport {
    fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().expect("requests lock").clone()
    }

    fn requests_to(&self, needle: &str) -> usize {
        self.requests()
            .iter()
            .filter(|request| request.url.contains(needle))
            .count()
    }
}

impl Transport for ScriptedTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        match self
            .steps
            .lock()
            .expect("steps lock")
            .pop_front()
            .ok_or_else(|| TransportError::post_send("the fake transport had no step scripted"))?
        {
            Step::Reply(response) => Ok(response),
            Step::NoAnswer(message) => Err(TransportError::post_send(message)),
        }
    }
}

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

fn json(body: &str) -> HttpResponse {
    HttpResponse::new(
        200,
        vec![("content-type".to_string(), "application/json".to_string())],
        body,
    )
}

fn container(id: &str) -> HttpResponse {
    json(&format!(r#"{{"id":"{id}"}}"#))
}

fn status(status_code: &str) -> HttpResponse {
    json(&format!(r#"{{"status_code":"{status_code}"}}"#))
}

fn published(id: &str) -> HttpResponse {
    json(&format!(r#"{{"id":"{id}"}}"#))
}

fn credentials() -> Credentials {
    Credentials::new("test-token", "17841400000000000")
}

fn image_request() -> PublishRequest {
    PublishRequest {
        caption: "A caption".to_string(),
        post: InstagramPost::Image {
            source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
            measurements: MediaMeasurements::default(),
        },
        posts_in_last_24h: 0,
    }
}

/// The unconfirmed outcome of a publish whose `media_publish` was lost.
async fn lost_publish(transport: &ScriptedTransport) -> Unconfirmed {
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(transport, &clock, &credentials);

    let error = publisher
        .publish(image_request())
        .await
        .expect_err("a lost media_publish answer cannot be a success");

    match error {
        PublishError::Unconfirmed(unconfirmed) => unconfirmed,
        other => panic!("expected an unconfirmed outcome, got {other:?}"),
    }
}

// ── the outcome itself ─────────────────────────────────────────────────────

#[tokio::test]
async fn a_lost_media_publish_is_unconfirmed_with_the_container_id() {
    let transport = ScriptedTransport::new(vec![
        Step::Reply(container("container-1")),
        Step::Reply(status("FINISHED")),
        Step::NoAnswer("connection reset by peer"),
    ]);

    let unconfirmed = lost_publish(&transport).await;

    assert_eq!(
        unconfirmed.platform,
        xpst_provider_instagram::Platform::Instagram
    );
    assert_eq!(
        unconfirmed.operation,
        xpst_provider_instagram::Operation::PublishContainer
    );
    assert_eq!(
        unconfirmed.primary_candidate(),
        Some("container-1"),
        "the container id is the only id the caller can act on"
    );
    assert_eq!(unconfirmed.container_id(), Some("container-1"));
    assert!(
        unconfirmed.detail.contains("connection reset"),
        "{}",
        unconfirmed.detail
    );

    // The words matter: this request may have arrived.
    let message = PublishError::Unconfirmed(unconfirmed.clone()).to_string();
    assert!(
        !message.contains("could not be sent"),
        "a request that was written may have arrived: {message}"
    );
    assert!(
        message.contains("https://graph.facebook.com"),
        "the message must name the read-back that settles it: {message}"
    );
    assert!(
        message.contains("may have been accepted"),
        "the message must say the outcome is unknown, not that it failed: {message}"
    );

    // Nothing was retried behind our back.
    assert_eq!(transport.requests_to("/media_publish"), 1);
    assert_eq!(transport.requests().len(), 3);
}

#[tokio::test]
async fn the_unconfirmed_code_is_its_own_surface_code() {
    let transport = ScriptedTransport::new(vec![
        Step::Reply(container("container-1")),
        Step::Reply(status("FINISHED")),
        Step::NoAnswer("connection reset by peer"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(image_request())
        .await
        .expect_err("no answer");

    assert_eq!(error.code(), "instagram.unconfirmed");
    assert_ne!(
        error.code(),
        "instagram.transport",
        "a lost publish is not the same class as a lost status read"
    );
}

// ── settling it ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_readback_that_finds_the_post_resolves_it_without_publishing_again() {
    let transport = ScriptedTransport::new(vec![
        Step::Reply(container("container-1")),
        Step::Reply(status("FINISHED")),
        Step::NoAnswer("connection reset by peer"),
        // The read-back: Meta did publish it.
        Step::Reply(status("PUBLISHED")),
    ]);

    let unconfirmed = lost_publish(&transport).await;

    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);
    let receipt = publisher
        .resume_publish(&unconfirmed)
        .await
        .expect("a PUBLISHED container is a resolved publish");

    assert_eq!(receipt.container_id, "container-1");
    assert_eq!(
        receipt.media_id, None,
        "the media id was never returned to us and must not be invented"
    );
    assert_eq!(
        transport.requests_to("/media_publish"),
        1,
        "publishing again would have created a second post"
    );
    assert_eq!(
        transport
            .requests()
            .iter()
            .filter(|request| request.method == xpst_provider_instagram::Method::Get)
            .count(),
        2,
        "one status check before the publish, one read-back after"
    );
    assert_eq!(transport.requests().len(), 4);
}

#[tokio::test]
async fn a_readback_that_finds_no_post_publishes_exactly_once() {
    let transport = ScriptedTransport::new(vec![
        Step::Reply(container("container-1")),
        Step::Reply(status("FINISHED")),
        Step::NoAnswer("connection reset by peer"),
        // The read-back: it was never published, so publishing is still needed.
        Step::Reply(status("FINISHED")),
        Step::Reply(published("media-9")),
    ]);

    let unconfirmed = lost_publish(&transport).await;

    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);
    let receipt = publisher
        .resume_publish(&unconfirmed)
        .await
        .expect("the retry after a proven non-publish must succeed");

    assert_eq!(receipt.media_id.as_deref(), Some("media-9"));
    assert_eq!(
        transport.requests_to("/media_publish"),
        2,
        "the read-back came first, then exactly one publish"
    );
    let order: Vec<&str> = transport
        .requests()
        .iter()
        .map(|request| {
            if request.url.contains("media_publish") {
                "publish"
            } else {
                "read"
            }
        })
        .collect();
    assert_eq!(
        order,
        vec!["read", "read", "publish", "read", "publish"],
        "the read-back must precede the re-publish"
    );
}

#[tokio::test]
async fn a_readback_that_also_fails_leaves_the_outcome_unconfirmed() {
    let transport = ScriptedTransport::new(vec![
        Step::Reply(container("container-1")),
        Step::Reply(status("FINISHED")),
        Step::NoAnswer("connection reset by peer"),
        Step::NoAnswer("still no route to host"),
    ]);

    let unconfirmed = lost_publish(&transport).await;

    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);
    let error = publisher
        .resume_publish(&unconfirmed)
        .await
        .expect_err("a failed read-back cannot be read as either answer");

    assert!(
        matches!(error, PublishError::Transport { .. }),
        "the check itself failed, and that is reported as such: {error:?}"
    );
    assert_eq!(
        transport.requests_to("/media_publish"),
        1,
        "nothing may be published while the container's state is unknown"
    );
}

/// `C-12`: a container that is still transcoding is polled to readiness, then
/// published exactly once.
#[tokio::test]
async fn a_readback_that_finds_an_in_progress_container_polls_then_publishes() {
    let transport = ScriptedTransport::new(vec![
        Step::Reply(container("container-1")),
        Step::Reply(status("FINISHED")),
        Step::NoAnswer("connection reset by peer"),
        // The read-back: still transcoding.
        Step::Reply(status("IN_PROGRESS")),
        // The poll: now ready.
        Step::Reply(status("FINISHED")),
        Step::Reply(published("media-11")),
    ]);

    let unconfirmed = lost_publish(&transport).await;

    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);
    let receipt = publisher
        .resume_publish(&unconfirmed)
        .await
        .expect("an IN_PROGRESS container must be polled, not published early");

    assert_eq!(receipt.media_id.as_deref(), Some("media-11"));
    assert_eq!(
        transport.requests_to("/media_publish"),
        2,
        "exactly one publish after the poll"
    );
}

/// `C-12`: a container that failed processing is a terminal failure, and nothing
/// is published.
#[tokio::test]
async fn a_readback_that_finds_an_error_container_is_a_terminal_failure() {
    let transport = ScriptedTransport::new(vec![
        Step::Reply(container("container-1")),
        Step::Reply(status("FINISHED")),
        Step::NoAnswer("connection reset by peer"),
        Step::Reply(json(
            r#"{"status_code":"ERROR","status":"processing failed: unsupported codec"}"#,
        )),
    ]);

    let unconfirmed = lost_publish(&transport).await;

    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);
    let error = publisher
        .resume_publish(&unconfirmed)
        .await
        .expect_err("an ERROR container can never be published");

    match error {
        PublishError::ContainerFailed { detail } => {
            assert!(detail.contains("unsupported codec"), "{detail}");
        }
        other => panic!("expected a container failure, got {other:?}"),
    }
    assert_eq!(
        transport.requests_to("/media_publish"),
        1,
        "an ERROR container must never be published"
    );
}

/// `C-12`: an expired container is a terminal failure too.
#[tokio::test]
async fn a_readback_that_finds_an_expired_container_is_a_terminal_failure() {
    let transport = ScriptedTransport::new(vec![
        Step::Reply(container("container-1")),
        Step::Reply(status("FINISHED")),
        Step::NoAnswer("connection reset by peer"),
        Step::Reply(status("EXPIRED")),
    ]);

    let unconfirmed = lost_publish(&transport).await;

    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);
    let error = publisher
        .resume_publish(&unconfirmed)
        .await
        .expect_err("an EXPIRED container can never be published");

    assert!(
        matches!(error, PublishError::ContainerExpired { .. }),
        "got {error:?}"
    );
    assert_eq!(transport.requests_to("/media_publish"), 1);
}

/// `C-12`: an unrecognised state stays unconfirmed rather than being guessed at.
#[tokio::test]
async fn a_readback_that_finds_an_unknown_state_stays_unconfirmed() {
    let transport = ScriptedTransport::new(vec![
        Step::Reply(container("container-1")),
        Step::Reply(status("FINISHED")),
        Step::NoAnswer("connection reset by peer"),
        Step::Reply(status("SOMETHING_NEW")),
    ]);

    let unconfirmed = lost_publish(&transport).await;

    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);
    let error = publisher
        .resume_publish(&unconfirmed)
        .await
        .expect_err("an unknown state cannot be resolved");

    assert!(
        matches!(error, PublishError::Unconfirmed(_)),
        "an unknown state must stay unconfirmed, got {error:?}"
    );
    assert_eq!(transport.requests_to("/media_publish"), 1);
}

/// `C-12`: the status request carries exactly one `fields` parameter, and it asks
/// for the detailed `status` as well as `status_code`.
#[tokio::test]
async fn the_status_request_carries_one_fields_parameter() {
    let transport = ScriptedTransport::new(vec![
        Step::Reply(container("container-1")),
        Step::Reply(status("FINISHED")),
        Step::NoAnswer("connection reset by peer"),
        Step::Reply(status("PUBLISHED")),
    ]);

    let unconfirmed = lost_publish(&transport).await;

    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);
    publisher
        .resume_publish(&unconfirmed)
        .await
        .expect("a PUBLISHED container resolves");

    for request in transport.requests() {
        if request.method != xpst_provider_instagram::Method::Get {
            continue;
        }
        let fields: Vec<&str> = request
            .query
            .iter()
            .filter(|(key, _)| key == "fields")
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(
            fields,
            vec!["status_code,status"],
            "exactly one `fields` parameter, asking for both fields: {:?}",
            request.query
        );
        assert!(
            !request.url.contains("fields="),
            "the query must not be baked into the URL as well: {}",
            request.url
        );
    }
}

#[tokio::test]
async fn an_outcome_from_another_platform_is_not_reconciled_here() {
    let foreign = Unconfirmed::new(
        xpst_provider_instagram::Platform::Bluesky,
        xpst_provider_instagram::Operation::CreateRecord,
        vec![Candidate::at_uri(
            "at://did:plc:abc/app.bsky.feed.post/3kabc",
        )],
        xpst_provider_instagram::Reconciliation::ReadRecord {
            uri: "at://did:plc:abc/app.bsky.feed.post/3kabc".to_string(),
        },
        "the answer was lost",
    );

    let transport = ScriptedTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .resume_publish(&foreign)
        .await
        .expect_err("a Bluesky outcome has no container to read");

    assert_eq!(error.code(), "instagram.cannot_reconcile");
    assert_eq!(transport.requests().len(), 0);
}

// ── the wording of the ordinary transport failure ──────────────────────────

#[tokio::test]
async fn a_lost_container_request_does_not_claim_the_request_was_not_sent() {
    let transport = ScriptedTransport::new(vec![Step::NoAnswer("connection reset by peer")]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(image_request())
        .await
        .expect_err("no answer");

    let PublishError::Transport { stage, detail } = &error else {
        panic!("a lost container request is a transport failure, got {error:?}");
    };
    assert_eq!(*stage, xpst_provider_instagram::Stage::CreateContainer);
    assert!(detail.contains("connection reset"), "{detail}");

    let message = error.to_string();
    assert!(
        !message.contains("could not be sent"),
        "the transport cannot know that: {message}"
    );
    assert!(
        message.contains("gave no answer"),
        "say what is actually known: {message}"
    );
    assert_eq!(error.code(), "instagram.transport");
}

/// The state enum is public so a caller can reason about a container without
/// re-parsing Meta's payload.
#[test]
fn the_container_state_enum_is_public_and_total() {
    assert!(ContainerState::Finished.is_terminal());
    assert!(ContainerState::Published.is_terminal());
    assert!(!ContainerState::InProgress {
        raw: "IN_PROGRESS".to_string()
    }
    .is_terminal());
}
