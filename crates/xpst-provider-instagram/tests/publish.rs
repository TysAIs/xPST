//! Publishing tests against a fake transport.
//!
//! Nothing here touches the network: [`FakeTransport`] replays scripted
//! responses and records the requests it saw, so every assertion is about the
//! request sequence and the classified outcome.
//!
//! The clock is fake too. That is what makes the status-timeout test prove a
//! five-minute bound in microseconds, and it is why the poll policy can be
//! asserted on *elapsed* time rather than on how many loop iterations ran.
//!
//! # What changed with the async conversion
//!
//! Every test is `#[tokio::test]` and every publisher call is `.await`ed. The
//! fake transport is `&self` with interior mutability (a `Mutex` around the
//! script and the recording), and the fake clock records sleeps behind a
//! `Mutex` because `Clock::sleep_ms` now takes `&self`. No behavioural assertion
//! was weakened: the request counts, the form values, the elapsed-time bounds
//! and the refusal codes are the same facts as before.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;

use xpst_provider_instagram::classify::ResponseOutcome;
use xpst_provider_instagram::{
    CapabilityDeclaration, CarouselItem, Clock, Credentials, HttpRequest, HttpResponse,
    InstagramPost, MediaMeasurements, MediaSource, Policy, PollPolicy, PublishError,
    PublishRequest, Publisher, Stage, Transport, TransportError, TransportErrorKind,
};

// ── the seam's two fakes ────────────────────────────────────────────────────

/// A hook run before each request is recorded.
type RequestHook = Box<dyn Fn(&HttpRequest) + Send + Sync>;

/// Replays scripted responses and records every request.
struct FakeTransport {
    script: Mutex<VecDeque<Result<HttpResponse, TransportError>>>,
    requests: Mutex<Vec<HttpRequest>>,
    /// Called with each request *before* it is recorded, so a test can change
    /// the world between two requests deterministically (a file truncated
    /// mid-upload, for instance) instead of racing a timer.
    on_request: Mutex<Option<RequestHook>>,
}

impl FakeTransport {
    fn new(script: Vec<HttpResponse>) -> Self {
        Self::with_steps(script.into_iter().map(Ok).collect())
    }

    fn with_steps(steps: Vec<Result<HttpResponse, TransportError>>) -> Self {
        Self {
            script: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
            on_request: Mutex::new(None),
        }
    }

    /// Run `hook` before each request is recorded.
    fn with_hook(self, hook: impl Fn(&HttpRequest) + Send + Sync + 'static) -> Self {
        *self.on_request.lock().expect("hook lock") = Some(Box::new(hook));
        self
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
        if let Some(hook) = self.on_request.lock().expect("hook lock").as_ref() {
            hook(request);
        }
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

fn container_created_with_uri(id: &str, uri: &str) -> HttpResponse {
    json(200, &format!(r#"{{"id":"{id}","uri":"{uri}"}}"#))
}

fn upload_ok() -> HttpResponse {
    json(200, r#"{"success":true,"message":"Upload successful."}"#)
}

fn status(status_code: &str) -> HttpResponse {
    json(200, &format!(r#"{{"status_code":"{status_code}"}}"#))
}

fn published(id: &str) -> HttpResponse {
    json(200, &format!(r#"{{"id":"{id}"}}"#))
}

fn html_login_page() -> HttpResponse {
    HttpResponse::new(
        200,
        vec![("content-type".to_string(), "text/html".to_string())],
        "<!DOCTYPE html><html><head><title>Login • Instagram</title></head><body></body></html>",
    )
}

fn credentials() -> Credentials {
    Credentials::new("test-token", "17841400000000000")
}

fn caption() -> String {
    "A test caption".to_string()
}

fn video_file(tag: &str, bytes: &[u8]) -> (PathBuf, MediaSource) {
    let path = std::env::temp_dir().join(format!("xpst-ig-test-{}-{tag}.mp4", std::process::id()));
    std::fs::write(&path, bytes).expect("write temp video");
    (path.clone(), MediaSource::LocalFile(path))
}

// ── the happy path: local video through the resumable endpoint ─────────────

#[tokio::test]
async fn happy_video_publish_uploads_resumably_then_polls_then_publishes() {
    let bytes = b"fake mp4 bytes".to_vec();
    let (path, source) = video_file("happy", &bytes);

    let transport = FakeTransport::new(vec![
        container_created_with_uri(
            "container-1",
            "https://rupload.facebook.com/ig-api-upload/v26.0/container-1",
        ),
        upload_ok(),
        status("FINISHED"),
        published("media-1"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Reel {
                source,
                measurements: MediaMeasurements::from_bytes(bytes.len() as u64),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect("the scripted publish must succeed");

    assert_eq!(receipt.media_id.as_deref(), Some("media-1"));
    assert_eq!(receipt.container_id, "container-1");
    assert_eq!(receipt.status_polls, 1);
    assert_eq!(transport.request_count(), 4);

    let sent = transport.requests();

    // 1. Create the resumable container.
    let create = &sent[0];
    assert_eq!(create.method, xpst_provider_instagram::Method::PostForm);
    assert!(create.url.ends_with("/17841400000000000/media"));
    assert_eq!(create.form_value("media_type"), Some("REELS"));
    assert_eq!(create.form_value("upload_type"), Some("resumable"));
    assert_eq!(create.form_value("caption"), Some("A test caption"));
    assert_eq!(create.form_value("access_token"), Some("test-token"));

    // 2. Upload the bytes to the URL Meta returned, with the documented headers.
    let upload = &sent[1];
    assert_eq!(upload.method, xpst_provider_instagram::Method::PostBytes);
    assert_eq!(
        upload.url,
        "https://rupload.facebook.com/ig-api-upload/v26.0/container-1"
    );
    assert_eq!(upload.header("Authorization"), Some("OAuth test-token"));
    assert_eq!(upload.header("offset"), Some("0"));
    assert_eq!(
        upload.header("file_size"),
        Some(bytes.len().to_string().as_str())
    );
    assert_eq!(upload.body, bytes);

    // 3. Ask for the container's status. Exactly ONE `fields` parameter, and it
    //    asks for the detailed `status` too (`C-12`).
    let poll = &sent[2];
    assert_eq!(poll.method, xpst_provider_instagram::Method::Get);
    assert_eq!(poll.query_value("fields"), Some("status_code,status"));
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

    // 4. Publish the container.
    let publish = &sent[3];
    assert!(publish.url.ends_with("/17841400000000000/media_publish"));
    assert_eq!(publish.form_value("creation_id"), Some("container-1"));

    assert!(
        clock.sleeps().is_empty(),
        "a FINISHED container needs no wait"
    );
    std::fs::remove_file(path).ok();
}

// ── carousel bounds ─────────────────────────────────────────────────────────

fn carousel(items: usize) -> InstagramPost {
    InstagramPost::Carousel {
        items: (0..items)
            .map(|index| {
                CarouselItem::new(
                    MediaSource::PublicUrl(format!("https://cdn.example.com/item-{index}.jpg")),
                    MediaMeasurements::default(),
                )
            })
            .collect(),
    }
}

#[tokio::test]
async fn a_carousel_of_ten_is_accepted_and_published_as_one_post() {
    let mut script = Vec::new();
    for index in 0..10 {
        script.push(container_created(&format!("child-{index}")));
        // Every child is polled, image or video (`M-03`): Meta fetches an
        // `image_url` asynchronously too.
        script.push(status("FINISHED"));
    }
    script.push(container_created("carousel-1"));
    script.push(status("FINISHED"));
    script.push(published("media-2"));

    let transport = FakeTransport::new(script);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: carousel(10),
            posts_in_last_24h: 0,
        })
        .await
        .expect("ten children are inside Instagram's limit");

    assert_eq!(receipt.media_id.as_deref(), Some("media-2"));
    assert_eq!(
        transport.request_count(),
        23,
        "10 child containers + 10 child status checks + carousel container + its status check + publish"
    );

    let sent = transport.requests();
    let carousel_container = &sent[20];
    assert_eq!(
        carousel_container.form_value("media_type"),
        Some("CAROUSEL")
    );
    assert_eq!(
        carousel_container.form_value("children"),
        Some("child-0,child-1,child-2,child-3,child-4,child-5,child-6,child-7,child-8,child-9")
    );

    // A carousel child is flagged as such and carries no caption of its own.
    for child in sent.iter().take(20).step_by(2) {
        assert_eq!(child.form_value("is_carousel_item"), Some("true"));
        assert_eq!(child.form_value("caption"), None);
        assert!(
            child.form_value("image_url").is_some(),
            "an image child must carry image_url"
        );
    }
    assert_eq!(
        sent[0].form_value("image_url"),
        Some("https://cdn.example.com/item-0.jpg")
    );
}

#[tokio::test]
async fn a_carousel_of_eleven_is_refused_before_any_request() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: carousel(11),
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("eleven children must be refused");

    match error {
        PublishError::Refused(refusal) => {
            assert_eq!(refusal.code, "instagram.carousel.too_many");
            assert!(refusal.message.contains("10"), "{}", refusal.message);
            assert!(
                refusal.message.contains("will not drop items"),
                "the refusal must say nothing was silently dropped"
            );
        }
        other => panic!("expected a local refusal, got {other:?}"),
    }
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_carousel_child_that_is_a_local_image_is_refused_like_a_single_one() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Carousel {
                items: vec![
                    CarouselItem::new(
                        MediaSource::LocalFile(PathBuf::from("/tmp/first.jpg")),
                        MediaMeasurements::default(),
                    ),
                    CarouselItem::new(
                        MediaSource::PublicUrl("https://cdn.example.com/second.jpg".to_string()),
                        MediaMeasurements::default(),
                    ),
                ],
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("a local image child cannot be published");

    assert!(matches!(
        error,
        PublishError::Refused(refusal) if refusal.code == "instagram.image.needs_public_url"
    ));
    assert_eq!(transport.request_count(), 0);
}

/// `M-03`: a missing local file is caught before child 0, so no orphaned child
/// containers are created.
#[tokio::test]
async fn a_missing_local_carousel_file_is_refused_before_the_first_child() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let missing = std::env::temp_dir().join("xpst-ig-missing-carousel-child.mp4");
    std::fs::remove_file(&missing).ok();

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Carousel {
                items: vec![
                    CarouselItem::new(
                        MediaSource::PublicUrl("https://cdn.example.com/one.jpg".to_string()),
                        MediaMeasurements::default(),
                    ),
                    CarouselItem::new(
                        MediaSource::LocalFile(missing),
                        MediaMeasurements::default(),
                    ),
                ],
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("a missing local child must be refused");

    assert!(
        matches!(
            &error,
            PublishError::Refused(refusal) if refusal.code == "instagram.media.missing"
        ),
        "got {error:?}"
    );
    assert_eq!(
        transport.request_count(),
        0,
        "no child container may be created for a post that cannot complete"
    );
}

// ── the image path ──────────────────────────────────────────────────────────

#[tokio::test]
async fn an_image_without_a_public_url_is_refused_with_the_alternative() {
    let path = std::env::temp_dir().join(format!("xpst-ig-image-{}.jpg", std::process::id()));
    std::fs::write(&path, b"not really a jpeg").expect("write temp image");

    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let request = PublishRequest {
        caption: caption(),
        post: InstagramPost::Image {
            source: MediaSource::LocalFile(path.clone()),
            measurements: MediaMeasurements::default(),
        },
        posts_in_last_24h: 0,
    };

    // The preflight answer and the publish answer are the same refusal: a caller
    // that asks first never reaches the transport.
    let preflight = publisher
        .preflight(&request)
        .expect_err("preflight refuses");
    assert_eq!(preflight.code, "instagram.image.needs_public_url");

    let error = publisher
        .publish(request)
        .await
        .expect_err("publish refuses");
    match error {
        PublishError::Refused(refusal) => {
            assert_eq!(refusal.code, "instagram.image.needs_public_url");
            assert!(
                refusal.message.contains("public URL"),
                "the refusal must name the requirement: {}",
                refusal.message
            );
            assert!(
                refusal.message.contains("Instagram app"),
                "the refusal must name a way forward: {}",
                refusal.message
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(transport.request_count(), 0, "no request may be attempted");
    std::fs::remove_file(path).ok();
}

/// `M-03`: a public URL Meta cannot fetch is refused before any request.
#[tokio::test]
async fn an_image_at_a_loopback_url_is_refused_before_any_request() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("http://localhost:8080/photo.jpg".to_string()),
                measurements: MediaMeasurements::default(),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("Meta cannot fetch a loopback URL");

    assert!(
        matches!(
            &error,
            PublishError::Refused(refusal) if refusal.code == "instagram.image.needs_public_url"
        ),
        "got {error:?}"
    );
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn an_image_with_a_public_url_publishes_without_a_media_type() {
    let transport = FakeTransport::new(vec![
        container_created("image-container"),
        status("FINISHED"),
        published("media-3"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let receipt = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
                measurements: MediaMeasurements {
                    bytes: Some(1024),
                    width: Some(1080),
                    height: Some(1350),
                    duration_seconds: None,
                },
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect("a public image URL is publishable");

    assert_eq!(receipt.media_id.as_deref(), Some("media-3"));
    let sent = transport.requests();
    let create = &sent[0];
    assert_eq!(
        create.form_value("image_url"),
        Some("https://cdn.example.com/photo.jpg")
    );
    assert_eq!(create.form_value("media_type"), None);
}

#[tokio::test]
async fn an_image_outside_the_aspect_ratio_is_refused_locally() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("https://cdn.example.com/tall.jpg".to_string()),
                measurements: MediaMeasurements {
                    bytes: Some(1024),
                    width: Some(1080),
                    height: Some(1920),
                    duration_seconds: None,
                },
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("a 9:16 still is outside Instagram's feed range");

    assert!(matches!(
        error,
        PublishError::Refused(refusal) if refusal.code == "instagram.image.aspect"
    ));
    assert_eq!(transport.request_count(), 0);
}

// ── dishonest-looking answers ───────────────────────────────────────────────

#[tokio::test]
async fn an_html_body_on_200_is_a_login_wall_not_a_publish() {
    let transport = FakeTransport::new(vec![html_login_page()]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
                measurements: MediaMeasurements::default(),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("an HTML page is not a container");

    match error {
        PublishError::Response { stage, outcome } => {
            assert_eq!(stage, Stage::CreateContainer);
            assert!(matches!(outcome, ResponseOutcome::LoginWall { .. }));
            assert_eq!(outcome.label(), "login_wall");
            assert!(outcome.user_message().contains("login page"));
        }
        other => panic!("expected a classified provider response, got {other:?}"),
    }
    assert_eq!(transport.request_count(), 1);
}

#[tokio::test]
async fn a_429_with_retry_after_keeps_the_declared_window() {
    let response = HttpResponse::new(
        429,
        vec![("Retry-After".to_string(), "900".to_string())],
        r#"{"error":{"message":"Application request limit reached","type":"OAuthException","code":4}}"#,
    );
    let transport = FakeTransport::new(vec![response]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
                measurements: MediaMeasurements::default(),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("a throttle is not a publish");

    match error {
        PublishError::Response { outcome, .. } => {
            assert!(matches!(
                outcome,
                ResponseOutcome::RateLimited {
                    retry_after_seconds: Some(900),
                    ..
                }
            ));
            assert!(outcome.user_message().contains("900"));
        }
        other => panic!("expected a rate limit, got {other:?}"),
    }
    assert_eq!(transport.request_count(), 1);
}

#[tokio::test]
async fn a_container_that_reports_error_is_a_processing_failure() {
    let transport = FakeTransport::new(vec![
        container_created_with_uri("container-9", "https://rupload.example/9"),
        upload_ok(),
        status("ERROR"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let bytes = b"bytes".to_vec();
    let (path, source) = video_file("processing-error", &bytes);
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Reel {
                source,
                measurements: MediaMeasurements::from_bytes(bytes.len() as u64),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("ERROR is not a publish");

    assert!(matches!(error, PublishError::ContainerFailed { .. }));
    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn a_container_that_is_already_published_is_not_published_twice() {
    let transport = FakeTransport::new(vec![
        container_created_with_uri("container-4", "https://rupload.example/4"),
        upload_ok(),
        status("PUBLISHED"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let bytes = b"bytes".to_vec();
    let (path, source) = video_file("already-published", &bytes);
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Reel {
                source,
                measurements: MediaMeasurements::from_bytes(bytes.len() as u64),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("PUBLISHED means publishing again would duplicate the post");

    assert!(matches!(error, PublishError::AlreadyPublished { .. }));
    assert_eq!(
        transport.request_count(),
        3,
        "no media_publish was attempted"
    );
    std::fs::remove_file(path).ok();
}

// ── bounded polling ────────────────────────────────────────────────────────

fn poll_policy(interval_ms: u64, max_attempts: u32, max_total_ms: u64) -> Policy {
    Policy {
        poll: PollPolicy {
            interval_ms,
            max_attempts,
            max_total_ms,
        },
        ..Policy::default()
    }
}

#[tokio::test]
async fn status_polling_stops_at_its_attempt_budget() {
    let mut script = vec![
        container_created_with_uri("container-2", "https://rupload.example/2"),
        upload_ok(),
    ];
    for _ in 0..5 {
        script.push(status("IN_PROGRESS"));
    }

    let transport = FakeTransport::new(script);
    let clock = FakeClock::default();
    let credentials = credentials();
    let bytes = b"bytes".to_vec();
    let (path, source) = video_file("attempt-budget", &bytes);
    let publisher = Publisher::new(&transport, &clock, &credentials)
        .with_policy(poll_policy(60_000, 5, 300_000));

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Reel {
                source,
                measurements: MediaMeasurements::from_bytes(bytes.len() as u64),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("an unfinished container must time out, not loop");

    match error {
        PublishError::StatusPollTimeout {
            attempts,
            elapsed_ms,
            container_id,
        } => {
            assert_eq!(attempts, 5, "the attempt budget is five checks");
            assert_eq!(elapsed_ms, 240_000, "four waits between five checks");
            assert_eq!(
                container_id, "container-2",
                "the timeout must name the container so it can be resumed"
            );
        }
        other => panic!("expected a distinct timeout outcome, got {other:?}"),
    }
    assert_eq!(clock.sleeps(), vec![60_000, 60_000, 60_000, 60_000]);
    assert_eq!(
        transport.request_count(),
        7,
        "create + upload + five checks"
    );
    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn the_wall_clock_cap_can_stop_polling_before_the_attempt_budget() {
    let mut script = vec![
        container_created_with_uri("container-3", "https://rupload.example/3"),
        upload_ok(),
    ];
    for _ in 0..4 {
        script.push(status("IN_PROGRESS"));
    }

    let transport = FakeTransport::new(script);
    let clock = FakeClock::default();
    let credentials = credentials();
    let bytes = b"bytes".to_vec();
    let (path, source) = video_file("wall-clock-cap", &bytes);
    let publisher = Publisher::new(&transport, &clock, &credentials)
        .with_policy(poll_policy(60_000, 10, 120_000));

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Reel {
                source,
                measurements: MediaMeasurements::from_bytes(bytes.len() as u64),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("the two-minute cap must stop the loop");

    match error {
        PublishError::StatusPollTimeout {
            attempts,
            elapsed_ms,
            ..
        } => {
            assert_eq!(attempts, 3);
            assert_eq!(elapsed_ms, 120_000);
            assert!(elapsed_ms <= 120_000);
        }
        other => panic!("expected a timeout, got {other:?}"),
    }
    assert_eq!(
        transport.request_count(),
        5,
        "create + upload + three checks"
    );
    std::fs::remove_file(path).ok();
}

/// `C-12`: the five-minute poll is a cancellable `tokio::time::sleep`, so a
/// `tokio::time::timeout` ends it immediately instead of waiting it out.
///
/// The real [`xpst_provider_instagram::SystemClock`] is used on purpose: a fake
/// clock cannot prove cancellability, because a fake sleep returns at once.
#[tokio::test]
async fn a_five_minute_poll_cancels_cleanly_under_a_timeout() {
    use std::time::Duration;

    let transport = FakeTransport::new(vec![
        container_created_with_uri("container-slow", "https://rupload.example/slow"),
        upload_ok(),
        // Every status check says "still working", so the loop would sleep the
        // full 60 s interval before its next check.
        status("IN_PROGRESS"),
        status("IN_PROGRESS"),
        status("IN_PROGRESS"),
        status("IN_PROGRESS"),
        status("IN_PROGRESS"),
    ]);
    let clock = xpst_provider_instagram::SystemClock::new();
    let credentials = credentials();
    let bytes = b"bytes".to_vec();
    let (path, source) = video_file("cancellable", &bytes);
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_millis(250),
        publisher.publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Reel {
                source,
                measurements: MediaMeasurements::from_bytes(bytes.len() as u64),
            },
            posts_in_last_24h: 0,
        }),
    )
    .await;

    assert!(
        outcome.is_err(),
        "the poll must still be waiting when the timeout fires"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "the wait must be cancelled promptly, not run to its 60 s interval: {elapsed:?}"
    );
    // create + upload + exactly one status check: the sleep after it was cut.
    assert_eq!(
        transport.request_count(),
        3,
        "the loop must be parked in the sleep, not spinning"
    );
    std::fs::remove_file(path).ok();
}

// ── limits that are decided locally ────────────────────────────────────────

#[tokio::test]
async fn the_daily_cap_refuses_at_fifty() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
                measurements: MediaMeasurements::default(),
            },
            posts_in_last_24h: 50,
        })
        .await
        .expect_err("the fifty-post gate must refuse");

    match error {
        PublishError::Refused(refusal) => {
            assert_eq!(refusal.code, "instagram.daily_cap.reached");
            assert!(refusal.message.contains("50"));
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_caption_over_the_limit_is_refused_rather_than_truncated() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: "x".repeat(2201),
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
                measurements: MediaMeasurements::default(),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("2201 characters is over Instagram's caption limit");

    assert!(matches!(
        error,
        PublishError::Refused(refusal) if refusal.code == "instagram.caption.too_long"
    ));
    assert_eq!(transport.request_count(), 0);
}

/// `H-10`: the caption limit is counted in UTF-16 code units, so 1,200 emoji are
/// 2,400 units and over the limit.
#[tokio::test]
async fn a_caption_of_emoji_is_refused_the_way_meta_counts_it() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: "🎬".repeat(1_200),
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
                measurements: MediaMeasurements::default(),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("2,400 UTF-16 units is over the 2,200 limit");

    assert!(matches!(
        error,
        PublishError::Refused(refusal) if refusal.code == "instagram.caption.too_long"
    ));
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn thirty_one_hashtags_are_refused() {
    let transport = FakeTransport::new(vec![]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let tags = (0..31)
        .map(|index| format!("#tag{index}"))
        .collect::<Vec<_>>()
        .join(" ");
    let error = publisher
        .publish(PublishRequest {
            caption: tags,
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
                measurements: MediaMeasurements::default(),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("31 hashtags are over the limit");

    assert!(matches!(
        error,
        PublishError::Refused(refusal) if refusal.code == "instagram.hashtag.too_many"
    ));
}

#[tokio::test]
async fn the_capability_declaration_states_the_refusal_before_any_publish() {
    let declaration: CapabilityDeclaration = xpst_provider_instagram::declaration();
    assert_eq!(declaration.max_carousel_children, 10);
    assert_eq!(declaration.max_posts_per_day, 50);
    assert_eq!(declaration.max_caption_chars, 2200);
    assert!(
        declaration.note.contains("professional account"),
        "the declaration must say the access gate out loud"
    );
}

// ── Meta's own counter ─────────────────────────────────────────────────────

#[tokio::test]
async fn publishing_usage_reads_the_platform_quota() {
    let transport = FakeTransport::new(vec![json(
        200,
        r#"{"data":[{"quota_usage":49,"config":{"quota_total":50,"quota_duration":86400}}]}"#,
    )]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let usage = publisher
        .publishing_usage()
        .await
        .expect("the quota read must parse");
    assert_eq!(usage.quota_usage, 49);
    assert_eq!(usage.quota_total, 50);
    assert_eq!(usage.quota_duration_seconds, 86_400);

    let sent = transport.requests();
    let request = &sent[0];
    assert!(request.url.ends_with("/content_publishing_limit"));
}

// ── the resumable upload endpoint ──────────────────────────────────────────

/// `C-12`: a 2xx carrying `debug_info` is a rejection, not a success.
#[tokio::test]
async fn a_2xx_with_debug_info_is_an_upload_rejection() {
    let bytes = b"fake mp4 bytes".to_vec();
    let (path, source) = video_file("debug-info", &bytes);

    let transport = FakeTransport::new(vec![
        container_created_with_uri("container-d", "https://rupload.example/d"),
        // Meta's documented rejection shape: HTTP 200, `success` absent, the
        // reason in `debug_info`.
        json(
            200,
            r#"{"debug_info":{"type":"ProcessingFailed","message":"the video is corrupt","retriable":false}}"#,
        ),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Reel {
                source,
                measurements: MediaMeasurements::from_bytes(bytes.len() as u64),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("a 2xx with debug_info is a rejection");

    match error {
        PublishError::UploadRejected { detail, retriable } => {
            assert!(!retriable, "Meta said the rejection is not retriable");
            assert!(detail.contains("corrupt"), "{detail}");
        }
        other => panic!("expected an upload rejection, got {other:?}"),
    }
    // create + one rejected chunk; no status poll, no publish.
    assert_eq!(transport.request_count(), 2);
    std::fs::remove_file(path).ok();
}

/// `C-12`/`H-05`: a retriable chunk failure is recovered by asking the endpoint
/// for its own offset, and the upload resumes from there rather than from a
/// guess.
#[tokio::test]
async fn a_retriable_chunk_failure_resumes_from_the_server_offset() {
    // Two chunks: 8 MiB each is the default, so use a small chunk size and a
    // file of three chunks.
    let bytes = vec![0xABu8; 30];
    let (path, source) = video_file("offset-resume", &bytes);

    let transport = FakeTransport::with_steps(vec![
        Ok(container_created_with_uri(
            "container-r",
            "https://rupload.example/r",
        )),
        // Chunk 0 (offset 0, 10 bytes) is accepted.
        Ok(upload_ok()),
        // Chunk 1 (offset 10) fails at the transport.
        Err(TransportError::post_send("connection reset by peer")),
        // The offset probe says the server has 20 bytes: chunk 1 did land.
        Ok(json(200, r#"{"offset":20}"#)),
        // Chunk 2 (offset 20, 10 bytes) is accepted.
        Ok(upload_ok()),
        // Status, then publish.
        Ok(status("FINISHED")),
        Ok(published("media-r")),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials).with_policy(Policy {
        chunk_bytes: 10,
        ..Policy::default()
    });

    let receipt = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Reel {
                source,
                measurements: MediaMeasurements::from_bytes(bytes.len() as u64),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect("the upload must recover from the server's offset");

    assert_eq!(receipt.media_id.as_deref(), Some("media-r"));

    let sent = transport.requests();
    let offsets: Vec<&str> = sent
        .iter()
        .filter(|request| request.method == xpst_provider_instagram::Method::PostBytes)
        .filter_map(|request| request.header("offset"))
        .collect();
    assert_eq!(
        offsets,
        vec!["0", "10", "20"],
        "the retry must resume at the server's offset, not resend chunk 1"
    );
    // The probe is a GET with the OAuth header and no query string.
    let probe = sent
        .iter()
        .find(|request| {
            request.method == xpst_provider_instagram::Method::Get
                && request.url.contains("rupload.example")
        })
        .expect("the offset probe must be sent");
    assert_eq!(probe.header("Authorization"), Some("OAuth test-token"));
    assert!(probe.query.is_empty());
    // The backoff was a cancellable sleep, not a thread sleep.
    assert_eq!(clock.sleeps(), vec![1_000]);
    std::fs::remove_file(path).ok();
}

/// `H-11`: the file is read from a held descriptor, so a file that shrinks
/// mid-upload is a clean failure rather than a 0-byte `APPEND` loop.
#[tokio::test]
async fn a_truncated_file_is_a_clean_failure_not_a_zero_byte_append() {
    let bytes = vec![0xCDu8; 20];
    let (path, source) = video_file("truncated", &bytes);

    // The file is truncated the moment the first chunk is on the wire, so the
    // second read comes up short. A hook makes that deterministic: a timer would
    // race the upload.
    let truncate = path.clone();
    let transport = FakeTransport::with_steps(vec![
        Ok(container_created_with_uri(
            "container-t",
            "https://rupload.example/t",
        )),
        // Chunk 0 (offset 0, 10 bytes) is accepted.
        Ok(upload_ok()),
        // Chunk 1 (offset 10) fails at the transport.
        Err(TransportError::post_send("connection reset")),
        // The server says it has 10 bytes, so chunk 1 must be resent…
        Ok(json(200, r#"{"offset":10}"#)),
    ])
    .with_hook(move |request| {
        if request.method == xpst_provider_instagram::Method::PostBytes
            && request.header("offset") == Some("0")
        {
            std::fs::write(&truncate, vec![0xCDu8; 12]).expect("truncate");
        }
    });
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials).with_policy(Policy {
        chunk_bytes: 10,
        ..Policy::default()
    });

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Reel {
                source,
                measurements: MediaMeasurements::from_bytes(bytes.len() as u64),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("a truncated file must fail cleanly");

    let PublishError::MediaIo { detail } = &error else {
        panic!("expected a media I/O failure, got {error:?}");
    };
    assert!(
        detail.contains("ended after") || detail.contains("truncated"),
        "the failure must name the truncation: {detail}"
    );
    // No 0-byte APPEND was ever sent.
    let sent = transport.requests();
    for request in &sent {
        if request.method == xpst_provider_instagram::Method::PostBytes {
            assert!(
                !request.body.is_empty(),
                "a 0-byte APPEND must never be sent"
            );
        }
    }
    std::fs::remove_file(path).ok();
}

/// `H-05`: a chunk that keeps failing is bounded, and the failure names the
/// offset so the operator can see where it stopped.
#[tokio::test]
async fn a_chunk_that_keeps_failing_is_bounded() {
    let bytes = vec![0xEFu8; 10];
    let (path, source) = video_file("bounded-retry", &bytes);

    let mut steps: Vec<Result<HttpResponse, TransportError>> = vec![Ok(
        container_created_with_uri("container-b", "https://rupload.example/b"),
    )];
    // Five failures, each followed by an offset probe that says "still at 0".
    for _ in 0..xpst_provider_instagram::MAX_CHUNK_RETRIES {
        steps.push(Err(TransportError::post_send("connection reset")));
        steps.push(Ok(json(200, r#"{"offset":0}"#)));
    }

    let transport = FakeTransport::with_steps(steps);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials).with_policy(Policy {
        chunk_bytes: 10,
        ..Policy::default()
    });

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Reel {
                source,
                measurements: MediaMeasurements::from_bytes(bytes.len() as u64),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("a chunk that never lands must be abandoned");

    match error {
        PublishError::UploadRejected { detail, retriable } => {
            assert!(retriable, "a transport failure is worth another attempt");
            assert!(detail.contains("offset 0"), "{detail}");
        }
        other => panic!("expected an upload rejection, got {other:?}"),
    }
    std::fs::remove_file(path).ok();
}

/// `H-11`: a 1 GB file is never held in memory — the upload reads one chunk at a
/// time from the descriptor.
#[tokio::test]
async fn a_large_file_is_streamed_in_chunks() {
    // 3 chunks of 4 bytes each; the assertion is about the request bodies, not
    // the size, but the shape is the same for a 1 GB file.
    let bytes = vec![0x11u8; 12];
    let (path, source) = video_file("streamed", &bytes);

    let transport = FakeTransport::new(vec![
        container_created_with_uri("container-s", "https://rupload.example/s"),
        upload_ok(),
        upload_ok(),
        upload_ok(),
        status("FINISHED"),
        published("media-s"),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials).with_policy(Policy {
        chunk_bytes: 4,
        ..Policy::default()
    });

    publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Reel {
                source,
                measurements: MediaMeasurements::from_bytes(bytes.len() as u64),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect("the streamed upload must succeed");

    let sent = transport.requests();
    let chunks: Vec<(String, usize)> = sent
        .iter()
        .filter(|request| request.method == xpst_provider_instagram::Method::PostBytes)
        .map(|request| {
            (
                request.header("offset").unwrap_or_default().to_string(),
                request.body.len(),
            )
        })
        .collect();
    assert_eq!(
        chunks,
        vec![
            ("0".to_string(), 4),
            ("4".to_string(), 4),
            ("8".to_string(), 4)
        ],
        "each chunk is read from the descriptor at its own offset"
    );
    std::fs::remove_file(path).ok();
}

// ── the failure kind survives to the caller ────────────────────────────────

/// `H-03`: a pre-send failure on `media_publish` is a plain transport failure
/// (nothing was delivered), while a post-send one is `Unconfirmed`.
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
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
                measurements: MediaMeasurements::default(),
            },
            posts_in_last_24h: 0,
        })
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

/// `H-03`: a 5xx on `media_publish` may have committed, so it is `Unconfirmed`
/// carrying the container id.
#[tokio::test]
async fn a_5xx_on_media_publish_is_unconfirmed_with_the_container() {
    let transport = FakeTransport::new(vec![
        container_created("container-5"),
        status("FINISHED"),
        json(502, r#"{"error":{"message":"Bad gateway"}}"#),
    ]);
    let clock = FakeClock::default();
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &clock, &credentials);

    let error = publisher
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
                measurements: MediaMeasurements::default(),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("a 502 may have committed");

    match error {
        PublishError::Unconfirmed(unconfirmed) => {
            assert_eq!(unconfirmed.container_id(), Some("container-5"));
        }
        other => panic!("a 5xx on media_publish must be unconfirmed, got {other:?}"),
    }
}

/// `H-03`: a 2xx without an `id` may have committed too.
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
        .publish(PublishRequest {
            caption: caption(),
            post: InstagramPost::Image {
                source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
                measurements: MediaMeasurements::default(),
            },
            posts_in_last_24h: 0,
        })
        .await
        .expect_err("a 2xx without an id cannot be a success");

    assert!(
        matches!(error, PublishError::Unconfirmed(_)),
        "got {error:?}"
    );
}
