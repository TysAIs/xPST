//! The Instagram adapter's behaviour, driven through a scripted transport.
//!
//! Nothing here touches the network. Every assertion is about the contract the
//! adapter promises the pipeline:
//!
//! * a text post, a local feed image and a local carousel image are **refused
//!   with zero HTTP calls** (`C-12`);
//! * a local Reel streams through `rupload` and publishes;
//! * a lost `media_publish` answer is `Unknown` carrying the container id, never
//!   `Failed`;
//! * a rate limit carries its declared window;
//! * an unconfigured account refuses **its own destination** and nothing else
//!   (`C-12` sibling isolation).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use xpst_pipeline::intent::{DeliveryKey, DestinationIntent, MediaRef};
use xpst_pipeline::outcome::FailureClass;
use xpst_pipeline::provider::{DestinationPublisher, ProviderOutcome};
use xpst_provider_instagram::{
    Clock, Credentials, Endpoints, HttpRequest, HttpResponse, Transport, TransportError,
    TransportErrorKind,
};
use xpst_publish::instagram::{InstagramPublisherAdapter, NOT_CONFIGURED};

// ── the seam's two fakes ───────────────────────────────────────────────────

/// Replays scripted answers and records every request.
///
/// The recording is shared with every clone, so the test keeps a handle after
/// the adapter has taken ownership — which is what lets a refusal test assert
/// **zero** HTTP calls rather than merely "no publish".
#[derive(Clone, Default)]
struct ScriptedTransport {
    steps: Arc<Mutex<VecDeque<Result<HttpResponse, TransportError>>>>,
    requests: Arc<Mutex<Vec<HttpRequest>>>,
}

impl ScriptedTransport {
    fn new(steps: Vec<Result<HttpResponse, TransportError>>) -> Self {
        Self {
            steps: Arc::new(Mutex::new(steps.into())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn replies(responses: Vec<HttpResponse>) -> Self {
        Self::new(responses.into_iter().map(Ok).collect())
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().expect("requests lock").clone()
    }

    fn count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }
}

impl Transport for ScriptedTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        self.steps
            .lock()
            .expect("steps lock")
            .pop_front()
            .unwrap_or_else(|| {
                Err(TransportError::post_send(
                    "the scripted transport had no answer scripted",
                ))
            })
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

// ── fixtures ───────────────────────────────────────────────────────────────

fn json(status: u16, body: &str) -> HttpResponse {
    HttpResponse::new(
        status,
        vec![("content-type".to_string(), "application/json".to_string())],
        body,
    )
}

fn container(id: &str) -> HttpResponse {
    json(200, &format!(r#"{{"id":"{id}"}}"#))
}

fn container_with_uri(id: &str, uri: &str) -> HttpResponse {
    json(200, &format!(r#"{{"id":"{id}","uri":"{uri}"}}"#))
}

fn upload_ok() -> HttpResponse {
    json(200, r#"{"success":true,"message":"Upload successful."}"#)
}

fn status(code: &str) -> HttpResponse {
    json(200, &format!(r#"{{"status_code":"{code}"}}"#))
}

fn published(id: &str) -> HttpResponse {
    json(200, &format!(r#"{{"id":"{id}"}}"#))
}

fn credentials() -> Credentials {
    Credentials::new("test-token", "17841400000000000")
}

fn adapter(
    transport: ScriptedTransport,
) -> InstagramPublisherAdapter<ScriptedTransport, FakeClock> {
    InstagramPublisherAdapter::new(transport, FakeClock::default(), credentials()).with_endpoints(
        Endpoints {
            graph: "https://graph.test/v26.0".to_string(),
            rupload: "https://rupload.test/v26.0".to_string(),
        },
    )
}

fn intent(
    content_type: xpst_core::content::ContentType,
    caption: &str,
    media: Vec<&str>,
) -> DestinationIntent {
    DestinationIntent {
        platform: "instagram".to_string(),
        content_type,
        mode: None,
        caption: caption.to_string(),
        media: media
            .into_iter()
            .map(|path| MediaRef::new(path, "sha256:test"))
            .collect(),
        key: DeliveryKey::new("instagram", "test"),
        visibility: None,
    }
}

fn video_file(tag: &str, bytes: &[u8]) -> String {
    let path =
        std::env::temp_dir().join(format!("xpst-ig-adapter-{}-{tag}.mp4", std::process::id()));
    std::fs::write(&path, bytes).expect("write temp video");
    path.display().to_string()
}

// ── honest refusals, with zero HTTP calls ──────────────────────────────────

/// `C-12`: a text post is refused before any request.
#[tokio::test]
async fn a_text_post_is_refused_with_zero_http_calls() {
    let transport = ScriptedTransport::new(vec![]);
    let recorder = transport.clone();
    let publisher = adapter(transport);
    let outcome = publisher
        .publish(&intent(
            xpst_core::content::ContentType::Text,
            "just words",
            vec![],
        ))
        .await;

    match outcome {
        ProviderOutcome::Refused { code, detail } => {
            assert_eq!(code, "instagram.text.unsupported");
            assert!(detail.contains("no text-only post"), "{detail}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(recorder.count(), 0, "a refusal must make no HTTP call");
}

/// `C-12`: a **local** feed image is refused with `PublicUrlRequired` and zero
/// HTTP calls — Meta fetches feed images from a public URL and cannot take bytes.
#[tokio::test]
async fn a_local_feed_image_is_refused_with_public_url_required_and_zero_calls() {
    let path = std::env::temp_dir().join(format!("xpst-ig-adapter-{}.jpg", std::process::id()));
    std::fs::write(&path, b"not really a jpeg").expect("write temp image");

    let transport = ScriptedTransport::new(vec![]);
    let recorder = transport.clone();
    let publisher = adapter(transport);
    let outcome = publisher
        .publish(&intent(
            xpst_core::content::ContentType::Image,
            "a photo",
            vec![path.to_str().expect("utf8 path")],
        ))
        .await;

    match outcome {
        ProviderOutcome::Refused { code, detail } => {
            assert_eq!(code, "instagram.image.needs_public_url");
            assert!(detail.contains("public URL"), "{detail}");
            assert!(detail.contains("Instagram app"), "{detail}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(recorder.count(), 0, "a refusal must make no HTTP call");
    std::fs::remove_file(path).ok();
}

/// `C-12`: a carousel containing a local image child is refused before child 0.
#[tokio::test]
async fn a_carousel_with_a_local_image_child_is_refused_before_child_zero() {
    let path = std::env::temp_dir().join(format!("xpst-ig-adapter-c{}.jpg", std::process::id()));
    std::fs::write(&path, b"not really a jpeg").expect("write temp image");

    let transport = ScriptedTransport::new(vec![]);
    let recorder = transport.clone();
    let publisher = adapter(transport);
    let outcome = publisher
        .publish(&intent(
            xpst_core::content::ContentType::Carousel,
            "two items",
            vec![
                "https://cdn.example.com/one.jpg",
                path.to_str().expect("utf8 path"),
            ],
        ))
        .await;

    match outcome {
        ProviderOutcome::Refused { code, .. } => {
            assert_eq!(code, "instagram.image.needs_public_url")
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(
        recorder.count(),
        0,
        "no child container may be created for a post that cannot complete"
    );
    std::fs::remove_file(path).ok();
}

/// `C-12` sibling isolation: an unconfigured account refuses **its own**
/// destination with `NotConfigured`, and the adapter still exists.
#[tokio::test]
async fn an_unconfigured_account_refuses_its_own_destination() {
    let transport = ScriptedTransport::new(vec![]);
    let recorder = transport.clone();
    let publisher =
        InstagramPublisherAdapter::unavailable(transport, FakeClock::default(), NOT_CONFIGURED);
    assert_eq!(publisher.unavailable_reason(), Some(NOT_CONFIGURED));

    let outcome = publisher
        .publish(&intent(
            xpst_core::content::ContentType::Video,
            "a reel",
            vec!["https://cdn.example.com/clip.mp4"],
        ))
        .await;

    match outcome {
        ProviderOutcome::Refused { code, detail } => {
            assert_eq!(code, "instagram.not_configured");
            assert!(detail.contains("professional account"), "{detail}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(recorder.count(), 0, "an unconfigured account dials nothing");
}

// ── the happy paths ────────────────────────────────────────────────────────

/// A public-URL Reel publishes through the container sequence.
#[tokio::test]
async fn a_public_url_reel_publishes() {
    let transport = ScriptedTransport::replies(vec![
        container("container-1"),
        status("FINISHED"),
        published("media-1"),
    ]);
    let publisher = adapter(transport);
    let outcome = publisher
        .publish(&intent(
            xpst_core::content::ContentType::Video,
            "a reel",
            vec!["https://cdn.example.com/clip.mp4"],
        ))
        .await;

    match outcome {
        ProviderOutcome::Published {
            post_id, metadata, ..
        } => {
            assert_eq!(post_id, "media-1");
            assert_eq!(metadata["container_id"], "container-1");
        }
        other => panic!("expected a publish, got {other:?}"),
    }
}

/// `C-12`: a local Reel streams through `rupload` and publishes.
#[tokio::test]
async fn a_local_reel_streams_through_rupload_and_publishes() {
    let bytes = b"fake mp4 bytes".to_vec();
    let path = video_file("stream", &bytes);

    let transport = ScriptedTransport::replies(vec![
        container_with_uri("container-2", "https://rupload.test/v26.0/container-2"),
        upload_ok(),
        status("FINISHED"),
        published("media-2"),
    ]);
    let recorder = transport.clone();
    let publisher = adapter(transport);
    let outcome = publisher
        .publish(&intent(
            xpst_core::content::ContentType::Video,
            "a local reel",
            vec![&path],
        ))
        .await;

    match outcome {
        ProviderOutcome::Published { post_id, .. } => assert_eq!(post_id, "media-2"),
        other => panic!("expected a publish, got {other:?}"),
    }

    // The bytes went to `rupload`, streamed from the file, and the container was
    // created before the upload — never the other way round.
    let sent = recorder.requests();
    let urls: Vec<&str> = sent.iter().map(|request| request.url.as_str()).collect();
    assert_eq!(
        urls,
        vec![
            "https://graph.test/v26.0/17841400000000000/media",
            "https://rupload.test/v26.0/container-2",
            "https://graph.test/v26.0/container-2",
            "https://graph.test/v26.0/17841400000000000/media_publish",
        ],
        "create, upload, poll, publish"
    );
    let upload = &sent[1];
    assert_eq!(upload.header("Authorization"), Some("OAuth test-token"));
    assert_eq!(upload.header("offset"), Some("0"));
    assert_eq!(upload.body, bytes, "the file is streamed byte for byte");
    std::fs::remove_file(path).ok();
}

// ── the ambiguous outcome ──────────────────────────────────────────────────

/// A lost `media_publish` answer is `Unknown` carrying the container id, never
/// `Failed` — a retry would duplicate the post.
#[tokio::test]
async fn a_lost_media_publish_answer_is_unknown_with_the_container_id() {
    let transport = ScriptedTransport::new(vec![
        Ok(container("container-3")),
        Ok(status("FINISHED")),
        Err(TransportError::new(
            TransportErrorKind::Timeout,
            "no answer inside 300 s",
        )),
    ]);
    let publisher = adapter(transport);
    let outcome = publisher
        .publish(&intent(
            xpst_core::content::ContentType::Video,
            "a reel",
            vec!["https://cdn.example.com/clip.mp4"],
        ))
        .await;

    match outcome {
        ProviderOutcome::Unknown { code, metadata, .. } => {
            assert_eq!(code.as_deref(), Some("INSTAGRAM_PUBLISH_UNCONFIRMED"));
            assert_eq!(metadata["container_id"], "container-3");
        }
        other => panic!("expected an unknown outcome, got {other:?}"),
    }
}

/// A status timeout is `Unknown` too: the container is still valid, so
/// re-uploading would be a second post.
#[tokio::test]
async fn a_status_timeout_is_unknown_and_names_the_container() {
    let transport = ScriptedTransport::replies(vec![
        container("container-4"),
        status("IN_PROGRESS"),
        status("IN_PROGRESS"),
        status("IN_PROGRESS"),
        status("IN_PROGRESS"),
        status("IN_PROGRESS"),
    ]);
    let publisher = adapter(transport);
    let outcome = publisher
        .publish(&intent(
            xpst_core::content::ContentType::Video,
            "a slow reel",
            vec!["https://cdn.example.com/clip.mp4"],
        ))
        .await;

    match outcome {
        ProviderOutcome::Unknown { code, metadata, .. } => {
            assert_eq!(code.as_deref(), Some("INSTAGRAM_STATUS_TIMEOUT"));
            assert_eq!(metadata["container_id"], "container-4");
        }
        other => panic!("expected an unknown outcome, got {other:?}"),
    }
}

// ── the classifier's mapping ───────────────────────────────────────────────

/// A 429 carries its declared window into `RateLimited`.
#[tokio::test]
async fn a_rate_limit_carries_its_window() {
    let transport = ScriptedTransport::replies(vec![HttpResponse::new(
        429,
        vec![("Retry-After".to_string(), "900".to_string())],
        r#"{"error":{"message":"Application request limit reached","code":4}}"#,
    )]);
    let publisher = adapter(transport);
    let outcome = publisher
        .publish(&intent(
            xpst_core::content::ContentType::Video,
            "a reel",
            vec!["https://cdn.example.com/clip.mp4"],
        ))
        .await;

    match outcome {
        ProviderOutcome::RateLimited { retry_after_ms, .. } => {
            assert_eq!(retry_after_ms, Some(900_000))
        }
        other => panic!("expected a rate limit, got {other:?}"),
    }
}

/// A challenge needs a human, and the outcome says so.
#[tokio::test]
async fn a_challenge_is_a_permanent_failure_that_needs_a_human() {
    let transport = ScriptedTransport::replies(vec![json(
        400,
        r#"{"error":{"message":"challenge_required","code":-1}}"#,
    )]);
    let publisher = adapter(transport);
    let outcome = publisher
        .publish(&intent(
            xpst_core::content::ContentType::Video,
            "a reel",
            vec!["https://cdn.example.com/clip.mp4"],
        ))
        .await;

    match outcome {
        ProviderOutcome::Failed {
            class,
            metadata,
            declared_retryable,
            ..
        } => {
            assert_eq!(class, FailureClass::Permanent);
            assert!(!declared_retryable);
            assert_eq!(metadata["needs_reauth"], true);
        }
        other => panic!("expected a failure, got {other:?}"),
    }
}

/// The adapter is a `DestinationPublisher`, so the pipeline can hold it behind
/// the trait object it actually uses.
#[tokio::test]
async fn the_adapter_is_a_destination_publisher() {
    let transport = ScriptedTransport::new(vec![]);
    let publisher: Box<dyn DestinationPublisher> = Box::new(adapter(transport));
    assert_eq!(publisher.platform(), "instagram");
}

/// The trait object is `Send + Sync`, which the pipeline's `PublisherSet`
/// requires.
#[test]
fn the_adapter_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<InstagramPublisherAdapter<ScriptedTransport, FakeClock>>();
}

/// `async_trait` is used by the pipeline's trait; this pins that the adapter
/// really is awaitable from a runtime rather than merely compiling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_adapter_runs_on_a_multi_threaded_runtime() {
    let transport = ScriptedTransport::replies(vec![
        container("container-5"),
        status("FINISHED"),
        published("media-5"),
    ]);
    let publisher = adapter(transport);
    let outcome = publisher
        .publish(&intent(
            xpst_core::content::ContentType::Video,
            "a reel",
            vec!["https://cdn.example.com/clip.mp4"],
        ))
        .await;
    assert!(matches!(outcome, ProviderOutcome::Published { .. }));
}
