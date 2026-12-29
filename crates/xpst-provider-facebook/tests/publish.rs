//! Publishing tests against a fake transport.
//!
//! Nothing here touches the network: [`FakeTransport`] replays scripted
//! responses and records the requests it saw, so every assertion is about the
//! request sequence and the classified outcome.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;

use xpst_provider::contract::{DeleteOutcome, ReconcileOutcome};
use xpst_provider_facebook::classify::ResponseOutcome;
use xpst_provider_facebook::{
    provider_capabilities, select_page, Credentials, HttpRequest, HttpResponse, MediaMeasurements,
    MediaSource, Method, Page, PagePost, PublishError, Publisher, Stage, Transport, TransportError,
    TransportErrorKind, Unconfirmed,
};

// ── the seam's fake ─────────────────────────────────────────────────────────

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

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().expect("requests lock").clone()
    }

    fn request_count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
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

// ── response fixtures ───────────────────────────────────────────────────────

fn json(status: u16, body: &str) -> HttpResponse {
    HttpResponse::new(
        status,
        vec![("content-type".to_string(), "application/json".to_string())],
        body,
    )
}

fn page_entry(id: &str, name: &str, token: &str) -> String {
    format!(
        r#"{{"id":"{id}","name":"{name}","category":"Software","tasks":["MANAGE","CREATE_CONTENT"],"link":"https://www.facebook.com/{id}","access_token":"{token}"}}"#
    )
}

fn credentials() -> Credentials {
    Credentials::new("111111111111111", "EAAG-page-token-not-a-real-secret")
}

fn video_url_request() -> PagePost {
    PagePost::Video {
        source: MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string()),
        measurements: MediaMeasurements::default(),
        caption: "hello page".to_string(),
        title: None,
    }
}

fn temp_file(name: &str, bytes: &[u8]) -> PathBuf {
    // A per-test directory keeps the file's own name (`clip.mp4`), which is
    // what the multipart part reports to the server.
    let dir = std::env::temp_dir().join(format!(
        "xpst-facebook-test-{}-{}",
        std::process::id(),
        name.replace('.', "-")
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join(name);
    std::fs::write(&path, bytes).expect("write temp file");
    path
}

// ── Page discovery ──────────────────────────────────────────────────────────

#[tokio::test]
async fn list_pages_parses_me_accounts_including_page_tokens() {
    let transport = FakeTransport::new(vec![json(
        200,
        &format!(
            r#"{{"data":[{}]}}"#,
            page_entry(
                "111111111111111",
                "Page A",
                "EAAG-page-token-not-a-real-secret"
            )
        ),
    )]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let pages = publisher
        .list_pages("EAAG-user-token-not-a-real-secret")
        .await
        .expect("the script lists one Page");
    assert_eq!(pages.len(), 1);
    assert_eq!(pages[0].id, "111111111111111");
    assert_eq!(pages[0].name, "Page A");
    assert_eq!(pages[0].access_token, "EAAG-page-token-not-a-real-secret");
    assert!(pages[0].can_publish());

    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::Get);
    assert_eq!(sent[0].url, "https://graph.facebook.com/v26.0/me/accounts");
    assert_eq!(
        sent[0].query_value("fields"),
        Some("id,name,category,tasks,link,access_token")
    );
    assert_eq!(sent[0].query_value("limit"), Some("100"));
    assert_eq!(
        sent[0].query_value("access_token"),
        Some("EAAG-user-token-not-a-real-secret")
    );
}

#[tokio::test]
async fn list_pages_follows_paging_next_and_is_bounded() {
    // Ten responses, each advertising another page: the loop must stop at
    // MAX_PAGE_LIST_REQUESTS (10) rather than following the cursor forever.
    let mut script = Vec::new();
    for index in 0..12 {
        let next = format!(
            "https://graph.facebook.com/v26.0/me/accounts?after=CURSOR{index}&access_token=EAAG-user-token-not-a-real-secret"
        );
        script.push(json(
            200,
            &format!(
                r#"{{"data":[{}],"paging":{{"next":"{next}"}}}}"#,
                page_entry(
                    &format!("{}", 100_000_000_000_000_u64 + index),
                    &format!("Page {index}"),
                    "EAAG-page-token-not-a-real-secret"
                )
            ),
        ));
    }
    let transport = FakeTransport::new(script);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let pages = publisher
        .list_pages("EAAG-user-token-not-a-real-secret")
        .await
        .expect("the script lists Pages");
    assert_eq!(
        transport.request_count(),
        10,
        "the Page list must stop at MAX_PAGE_LIST_REQUESTS"
    );
    assert_eq!(pages.len(), 10, "one Page per request, ten requests");
    let sent = transport.requests();
    assert_eq!(sent[0].url, "https://graph.facebook.com/v26.0/me/accounts");
    assert_eq!(
        sent[1].url,
        "https://graph.facebook.com/v26.0/me/accounts?after=CURSOR0&access_token=EAAG-user-token-not-a-real-secret"
    );
    assert!(sent[1].query.is_empty(), "paging.next is followed verbatim");
}

#[tokio::test]
async fn list_pages_with_no_pages_requires_a_page_never_a_profile() {
    let transport = FakeTransport::new(vec![json(200, r#"{"data":[]}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .list_pages("EAAG-user-token-not-a-real-secret")
        .await
        .expect_err("no Pages must be refused");
    assert_eq!(error.code(), "FACEBOOK_PAGE_REQUIRED");
    let message = error.to_string();
    assert!(message.starts_with("FACEBOOK_PAGE_REQUIRED"), "{message}");
    assert!(message.contains("personal profile"), "{message}");
    assert!(message.contains("no publishing API"), "{message}");
}

#[tokio::test]
async fn list_pages_without_a_token_is_not_configured() {
    let transport = FakeTransport::new(Vec::new());
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .list_pages("")
        .await
        .expect_err("no token must be refused");
    assert_eq!(error.code(), "FACEBOOK_NOT_CONFIGURED");
    assert_eq!(transport.request_count(), 0, "no request without a token");
}

// ── Page selection ──────────────────────────────────────────────────────────

fn page(id: &str, name: &str) -> Page {
    Page {
        id: id.to_string(),
        name: name.to_string(),
        access_token: "EAAG-page-token-not-a-real-secret".to_string(),
        category: "Software".to_string(),
        link: format!("https://www.facebook.com/{id}"),
        tasks: vec!["MANAGE".to_string()],
    }
}

#[test]
fn select_page_uses_the_only_page() {
    let pages = [page("111111111111111", "Only Page")];
    assert_eq!(
        select_page(&pages, None).expect("one page").id,
        "111111111111111"
    );
}

#[test]
fn select_page_honours_an_explicit_id() {
    let pages = [page("111111111111111", "A"), page("222222222222222", "B")];
    assert_eq!(
        select_page(&pages, Some("222222222222222"))
            .expect("explicit id")
            .id,
        "222222222222222"
    );
}

#[test]
fn select_page_rejects_an_unknown_id_and_lists_the_available_pages() {
    let pages = [page("111111111111111", "A")];
    let refusal = select_page(&pages, Some("555")).expect_err("unknown id");
    assert_eq!(refusal.code, "FACEBOOK_PAGE_NOT_FOUND");
    assert!(refusal.message.contains("111111111111111"));
    assert!(refusal
        .message
        .contains("never publishes as a personal profile"));
}

#[test]
fn select_page_refuses_to_guess_between_several_pages() {
    let pages = [page("111111111111111", "A"), page("222222222222222", "B")];
    let refusal = select_page(&pages, None).expect_err("ambiguous");
    assert_eq!(refusal.code, "FACEBOOK_PAGE_REQUIRED");
    assert!(refusal.message.contains("administers 2 Pages"));
    assert!(refusal.message.contains("never guesses"));
}

#[test]
fn select_page_with_no_pages_is_an_explicit_requirement() {
    let refusal = select_page(&[], None).expect_err("no pages");
    assert_eq!(refusal.code, "FACEBOOK_PAGE_REQUIRED");
}

// ── Video publish ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_local_video_is_a_multipart_source_on_the_video_host() {
    let path = temp_file("clip.mp4", b"not-a-real-video");
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"video-1"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let receipt = publisher
        .publish(PagePost::Video {
            source: MediaSource::LocalFile(path.clone()),
            measurements: MediaMeasurements::default(),
            caption: "hello page".to_string(),
            title: None,
        })
        .await
        .expect("the script publishes");
    assert_eq!(receipt.post_id, "video-1");
    assert_eq!(
        receipt.post_url,
        "https://www.facebook.com/111111111111111/videos/video-1"
    );
    assert_eq!(receipt.content_type, "video");

    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, Method::PostMultipart);
    assert_eq!(
        sent[0].url,
        "https://graph-video.facebook.com/v26.0/111111111111111/videos"
    );
    assert_eq!(sent[0].form_value("description"), Some("hello page"));
    assert_eq!(sent[0].form_value("published"), Some("true"));
    assert_eq!(
        sent[0].form_value("access_token"),
        Some("EAAG-page-token-not-a-real-secret")
    );
    assert!(
        sent[0].form_value("title").is_none(),
        "no title when none given"
    );
    let file = sent[0].file.as_ref().expect("a multipart file");
    assert_eq!(file.field, "source");
    assert_eq!(file.file_name, "clip.mp4");
    assert_eq!(file.content_type, "video/mp4");
    assert_eq!(file.bytes, b"not-a-real-video");
    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn a_video_url_is_a_form_post_with_file_url() {
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"video-1"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let receipt = publisher
        .publish(video_url_request())
        .await
        .expect("the script publishes");
    assert_eq!(receipt.post_id, "video-1");

    let sent = transport.requests();
    assert_eq!(sent[0].method, Method::PostForm);
    assert_eq!(
        sent[0].url,
        "https://graph-video.facebook.com/v26.0/111111111111111/videos"
    );
    assert_eq!(
        sent[0].form_value("file_url"),
        Some("https://cdn.example.com/clip.mp4")
    );
    assert_eq!(sent[0].form_value("description"), Some("hello page"));
    assert_eq!(sent[0].form_value("published"), Some("true"));
    assert!(sent[0].file.is_none());
}

#[tokio::test]
async fn a_video_title_is_sent_when_given() {
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"video-1"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    publisher
        .publish(PagePost::Video {
            source: MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string()),
            measurements: MediaMeasurements::default(),
            caption: "hello page".to_string(),
            title: Some("My title".to_string()),
        })
        .await
        .expect("the script publishes");
    assert_eq!(
        transport.requests()[0].form_value("title"),
        Some("My title")
    );
}

#[tokio::test]
async fn a_video_caption_is_truncated_at_the_python_limit() {
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"video-1"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let caption = "a".repeat(63_206 + 1);
    publisher
        .publish(PagePost::Video {
            source: MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string()),
            measurements: MediaMeasurements::default(),
            caption,
            title: None,
        })
        .await
        .expect("the script publishes");
    let sent = transport.requests();
    let description = sent[0].form_value("description").expect("a description");
    assert_eq!(description.chars().count(), 63_206);
}

#[tokio::test]
async fn a_video_without_an_id_is_unconfirmed_not_a_silent_success() {
    let transport = FakeTransport::new(vec![json(200, r#"{"success":true}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .publish(video_url_request())
        .await
        .expect_err("no id must not be a success");
    assert!(
        matches!(error, PublishError::Unconfirmed(_)),
        "a 2xx without an id may have created the post: {error:?}"
    );
    assert_eq!(error.code(), "FACEBOOK_PUBLISH_UNCONFIRMED");
}

// ── Photo publish ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_local_photo_is_a_multipart_source_on_the_graph_host() {
    let path = temp_file("photo.jpg", b"not-a-real-photo");
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"photo-1","post_id":"post-1"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let receipt = publisher
        .publish(PagePost::Photo {
            source: MediaSource::LocalFile(path.clone()),
            caption: "a photo".to_string(),
        })
        .await
        .expect("the script publishes");
    assert_eq!(receipt.post_id, "post-1");
    assert_eq!(receipt.post_url, "https://www.facebook.com/post-1");
    assert_eq!(receipt.content_type, "image");

    let sent = transport.requests();
    assert_eq!(sent[0].method, Method::PostMultipart);
    assert_eq!(
        sent[0].url,
        "https://graph.facebook.com/v26.0/111111111111111/photos"
    );
    assert_eq!(sent[0].form_value("caption"), Some("a photo"));
    assert_eq!(sent[0].form_value("published"), Some("true"));
    let file = sent[0].file.as_ref().expect("a multipart file");
    assert_eq!(file.field, "source");
    assert_eq!(file.file_name, "photo.jpg");
    assert_eq!(file.content_type, "application/octet-stream");
    std::fs::remove_file(path).ok();
}

#[tokio::test]
async fn a_photo_url_is_a_form_post_with_url() {
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"photo-1","post_id":"post-1"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    publisher
        .publish(PagePost::Photo {
            source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
            caption: "a photo".to_string(),
        })
        .await
        .expect("the script publishes");
    let sent = transport.requests();
    assert_eq!(sent[0].method, Method::PostForm);
    assert_eq!(
        sent[0].form_value("url"),
        Some("https://cdn.example.com/photo.jpg")
    );
    assert_eq!(sent[0].form_value("caption"), Some("a photo"));
}

#[tokio::test]
async fn a_photo_response_with_only_an_id_uses_it_as_the_post_id() {
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"photo-1"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let receipt = publisher
        .publish(PagePost::Photo {
            source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
            caption: "a photo".to_string(),
        })
        .await
        .expect("the script publishes");
    assert_eq!(receipt.post_id, "photo-1");
    assert_eq!(receipt.post_url, "https://www.facebook.com/photo-1");
}

// ── Text publish ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_text_post_is_a_feed_message() {
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"post-1"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let receipt = publisher
        .publish(PagePost::Text {
            message: "hello from the page".to_string(),
            link: None,
        })
        .await
        .expect("the script publishes");
    assert_eq!(receipt.post_id, "post-1");
    assert_eq!(receipt.post_url, "https://www.facebook.com/post-1");
    assert_eq!(receipt.content_type, "text");

    let sent = transport.requests();
    assert_eq!(sent[0].method, Method::PostForm);
    assert_eq!(
        sent[0].url,
        "https://graph.facebook.com/v26.0/111111111111111/feed"
    );
    assert_eq!(sent[0].form_value("message"), Some("hello from the page"));
    assert!(sent[0].form_value("link").is_none());
}

#[tokio::test]
async fn a_text_post_carries_its_link_when_given() {
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"post-1"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    publisher
        .publish(PagePost::Text {
            message: "hello from the page".to_string(),
            link: Some("https://example.com".to_string()),
        })
        .await
        .expect("the script publishes");
    assert_eq!(
        transport.requests()[0].form_value("link"),
        Some("https://example.com")
    );
}

#[tokio::test]
async fn a_text_message_is_truncated_at_the_python_limit() {
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"post-1"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    publisher
        .publish(PagePost::Text {
            message: "b".repeat(63_206 + 5),
            link: None,
        })
        .await
        .expect("the script publishes");
    let sent = transport.requests();
    assert_eq!(
        sent[0]
            .form_value("message")
            .expect("a message")
            .chars()
            .count(),
        63_206
    );
}

// ── Delete ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn delete_hard_deletes_a_page_post() {
    let transport = FakeTransport::new(vec![json(200, r#"{"success":true}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let report = publisher.delete("post-1").await;
    assert_eq!(report.outcome, DeleteOutcome::Deleted);
    assert!(report.outcome.is_deleted());

    let sent = transport.requests();
    assert_eq!(sent[0].method, Method::Delete);
    assert_eq!(sent[0].url, "https://graph.facebook.com/v26.0/post-1");
    assert_eq!(
        sent[0].query_value("access_token"),
        Some("EAAG-page-token-not-a-real-secret")
    );
}

#[tokio::test]
async fn delete_failure_is_pending_not_a_fake_success() {
    let transport = FakeTransport::new(vec![json(
        403,
        r#"{"error":{"message":"Permissions error","code":200}}"#,
    )]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let report = publisher.delete("post-1").await;
    assert_eq!(report.outcome, DeleteOutcome::Pending);
    assert!(!report.outcome.is_deleted());
    assert!(report
        .detail
        .as_deref()
        .is_some_and(|detail| detail.contains("permission_denied")));
}

#[tokio::test]
async fn delete_of_a_missing_post_is_deleted() {
    let transport = FakeTransport::new(vec![json(
        404,
        r#"{"error":{"message":"Unsupported delete request","code":803}}"#,
    )]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let report = publisher.delete("post-1").await;
    assert_eq!(
        report.outcome,
        DeleteOutcome::Deleted,
        "a 404 is the same fact: the post is gone"
    );
}

// ── Identity / health ───────────────────────────────────────────────────────

#[tokio::test]
async fn identity_reads_the_page_and_verifies_its_id() {
    let transport = FakeTransport::new(vec![json(
        200,
        r#"{"id":"111111111111111","name":"Example Test Page","category":"Software","link":"https://www.facebook.com/111111111111111","username":"examplepage","followers_count":42}"#,
    )]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let identity = publisher.identity().await.expect("the script answers");
    assert_eq!(identity.id, "111111111111111");
    assert_eq!(identity.name, "Example Test Page");
    assert_eq!(identity.username.as_deref(), Some("examplepage"));
    assert_eq!(identity.followers_count, Some(42));

    let sent = transport.requests();
    assert_eq!(sent[0].method, Method::Get);
    assert_eq!(
        sent[0].url,
        "https://graph.facebook.com/v26.0/111111111111111"
    );
    assert_eq!(
        sent[0].query_value("fields"),
        Some("id,name,category,link,username,followers_count")
    );
    assert_eq!(
        sent[0].query_value("access_token"),
        Some("EAAG-page-token-not-a-real-secret")
    );
}

#[tokio::test]
async fn identity_flags_a_page_token_mismatch() {
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"777777777777","name":"Other"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher.identity().await.expect_err("a different Page id");
    assert_eq!(error.code(), "FACEBOOK_PAGE_MISMATCH");
    let message = error.to_string();
    assert!(message.contains("FACEBOOK_PAGE_MISMATCH"), "{message}");
    assert!(message.contains("777777777777"), "{message}");
    assert!(message.contains("111111111111111"), "{message}");
}

// ── Error classification ────────────────────────────────────────────────────

#[tokio::test]
async fn the_error_codes_map_to_the_python_tokens() {
    for (code, expected) in [
        (190, "FACEBOOK_INVALID_TOKEN"),
        (102, "FACEBOOK_SESSION_INVALID"),
        (10, "FACEBOOK_PERMISSION_DENIED"),
        (200, "FACEBOOK_PERMISSION_DENIED"),
        (803, "FACEBOOK_OBJECT_NOT_FOUND"),
        (4, "FACEBOOK_RATE_LIMITED"),
        (17, "FACEBOOK_RATE_LIMITED"),
        (32, "FACEBOOK_RATE_LIMITED"),
        (613, "FACEBOOK_RATE_LIMITED"),
        (999, "FACEBOOK_ERROR"),
    ] {
        let body = format!(r#"{{"error":{{"message":"nope","code":{code}}}}}"#);
        let transport = FakeTransport::new(vec![json(400, &body)]);
        let credentials = credentials();
        let publisher = Publisher::new(&transport, &credentials);
        let error = publisher.identity().await.expect_err("the script errors");
        assert_eq!(
            error.code(),
            expected,
            "code {code} must map to {expected}, got {error:?}"
        );
    }
}

#[tokio::test]
async fn a_190_carries_facebooks_own_message_and_code() {
    let transport = FakeTransport::new(vec![json(
        400,
        r#"{"error":{"message":"Invalid OAuth access token.","code":190}}"#,
    )]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher.identity().await.expect_err("the script errors");
    let message = error.to_string();
    assert!(message.contains("Invalid OAuth access token."), "{message}");
    assert!(message.contains("invalid_token"), "{message}");
    assert!(error.needs_human());
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn a_429_carries_the_retry_after_window_into_the_error_text() {
    let transport = FakeTransport::new(vec![HttpResponse::new(
        429,
        vec![("Retry-After".to_string(), "900".to_string())],
        r#"{"error":{"message":"Application request limit reached","code":4}}"#,
    )]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .identity()
        .await
        .expect_err("the script throttles");
    assert_eq!(error.code(), "FACEBOOK_RATE_LIMITED");
    let message = error.to_string();
    assert!(message.contains("FACEBOOK_RATE_LIMITED"), "{message}");
    assert!(message.contains("Retry-After: 900"), "{message}");
    assert!(message.contains("900s"), "{message}");
    assert!(error.is_retryable());
    match &error {
        PublishError::Response { outcome, .. } => {
            assert_eq!(outcome.retry_after_seconds(), Some(900));
            assert!(matches!(outcome, ResponseOutcome::RateLimited { .. }));
        }
        other => panic!("expected a classified response, got {other:?}"),
    }
}

#[tokio::test]
async fn a_5xx_on_a_publish_is_unconfirmed_not_a_clean_failure() {
    let transport = FakeTransport::new(vec![json(503, "upstream unavailable")]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .publish(video_url_request())
        .await
        .expect_err("a 5xx may have committed");
    assert!(
        matches!(error, PublishError::Unconfirmed(_)),
        "a 5xx after a publish POST may have created the post: {error:?}"
    );
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn a_429_on_a_publish_is_a_classified_rate_limit_not_unconfirmed() {
    let transport = FakeTransport::new(vec![HttpResponse::new(
        429,
        vec![("Retry-After".to_string(), "60".to_string())],
        r#"{"error":{"message":"Application request limit reached","code":4}}"#,
    )]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .publish(video_url_request())
        .await
        .expect_err("the script throttles");
    assert!(
        matches!(error, PublishError::Response { .. }),
        "a 429 is a refusal, not an unconfirmed post: {error:?}"
    );
    assert_eq!(error.code(), "FACEBOOK_RATE_LIMITED");
    assert!(error.is_retryable());
}

// ── Unconfirmed on a lost answer ────────────────────────────────────────────

#[tokio::test]
async fn a_lost_publish_answer_is_unconfirmed_and_names_the_page_feed() {
    let transport = FakeTransport::with_steps(vec![Err(TransportError::new(
        TransportErrorKind::Timeout,
        "no answer inside the deadline",
    ))]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .publish(video_url_request())
        .await
        .expect_err("a lost answer may have published");
    let PublishError::Unconfirmed(unconfirmed) = &error else {
        panic!("expected Unconfirmed, got {error:?}");
    };
    assert_eq!(unconfirmed.platform, xpst_provider::Platform::Meta);
    assert_eq!(
        unconfirmed.operation,
        xpst_provider::Operation::CreatePagePost
    );
    assert_eq!(unconfirmed.primary_candidate(), Some("111111111111111"));
    assert_eq!(
        unconfirmed.candidates[0].kind,
        xpst_provider::CandidateKind::PageId
    );
    assert!(matches!(
        &unconfirmed.reconciliation,
        xpst_provider::Reconciliation::ReadPageFeed { page_id, url }
            if page_id == "111111111111111"
                && url.starts_with("https://graph.facebook.com/v26.0/111111111111111/feed")
    ));
    assert!(
        !error.is_retryable(),
        "an unconfirmed post must be reconciled first"
    );
    assert_eq!(error.code(), "FACEBOOK_PUBLISH_UNCONFIRMED");
}

#[tokio::test]
async fn a_pre_send_failure_is_a_plain_transport_error_not_unconfirmed() {
    let transport = FakeTransport::with_steps(vec![Err(TransportError::new(
        TransportErrorKind::PreSend,
        "connection refused",
    ))]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .publish(video_url_request())
        .await
        .expect_err("the script fails");
    assert!(
        matches!(
            error,
            PublishError::Transport {
                stage: Stage::PublishVideo,
                ..
            }
        ),
        "a pre-send failure proves nothing was delivered: {error:?}"
    );
    assert!(error.is_retryable());
}

#[tokio::test]
async fn a_truncated_2xx_on_a_publish_is_unconfirmed() {
    let transport = FakeTransport::new(vec![HttpResponse::new(200, Vec::new(), "not json")]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .publish(video_url_request())
        .await
        .expect_err("a truncated 2xx may have published");
    assert!(matches!(error, PublishError::Unconfirmed(_)), "{error:?}");
}

#[tokio::test]
async fn reconcile_finds_the_post_in_the_page_feed() {
    let transport = FakeTransport::new(vec![json(
        200,
        r#"{"data":[{"id":"111111111111111_999","message":"hello page","created_time":"2026-12-29T00:00:00+0000","permalink_url":"https://www.facebook.com/111111111111111/posts/999"}]}"#,
    )]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let unconfirmed = Unconfirmed::new(
        xpst_provider::Platform::Meta,
        xpst_provider::Operation::CreatePagePost,
        vec![xpst_provider::Candidate::page("111111111111111")],
        xpst_provider::Reconciliation::ReadPageFeed {
            page_id: "111111111111111".to_string(),
            url: "https://graph.facebook.com/v26.0/111111111111111/feed".to_string(),
        },
        "the answer was lost",
    );
    let outcome = publisher
        .reconcile(&unconfirmed, "hello page")
        .await
        .expect("the feed answers");
    match outcome {
        ReconcileOutcome::Found { post_id, url } => {
            assert_eq!(post_id, "111111111111111_999");
            assert_eq!(
                url.as_deref(),
                Some("https://www.facebook.com/111111111111111/posts/999")
            );
        }
        other => panic!("expected Found, got {other:?}"),
    }
    let sent = transport.requests();
    assert_eq!(sent[0].method, Method::Get);
    assert_eq!(
        sent[0].url,
        "https://graph.facebook.com/v26.0/111111111111111/feed"
    );
    assert_eq!(sent[0].query_value("limit"), Some("25"));
}

#[tokio::test]
async fn reconcile_never_claims_absence_from_a_feed_page() {
    let transport = FakeTransport::new(vec![json(
        200,
        r#"{"data":[{"id":"111111111111111_1","message":"something else"}]}"#,
    )]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let unconfirmed = Unconfirmed::new(
        xpst_provider::Platform::Meta,
        xpst_provider::Operation::CreatePagePost,
        vec![xpst_provider::Candidate::page("111111111111111")],
        xpst_provider::Reconciliation::ReadPageFeed {
            page_id: "111111111111111".to_string(),
            url: "https://graph.facebook.com/v26.0/111111111111111/feed".to_string(),
        },
        "the answer was lost",
    );
    let outcome = publisher
        .reconcile(&unconfirmed, "hello page")
        .await
        .expect("the feed answers");
    assert!(
        matches!(outcome, ReconcileOutcome::Unknown { .. }),
        "a feed page that does not contain the post is not proof of absence: {outcome:?}"
    );
    assert!(!outcome.is_absent());
}

#[tokio::test]
async fn reconcile_refuses_an_outcome_for_another_platform() {
    let transport = FakeTransport::new(Vec::new());
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let foreign = Unconfirmed::new(
        xpst_provider::Platform::Instagram,
        xpst_provider::Operation::PublishContainer,
        vec![xpst_provider::Candidate::container("c1")],
        xpst_provider::Reconciliation::ReadContainerStatus {
            container_id: "c1".to_string(),
            url: "https://graph.facebook.com/v26.0/c1".to_string(),
        },
        "the answer was lost",
    );
    let error = publisher
        .reconcile(&foreign, "hello")
        .await
        .expect_err("a foreign outcome cannot be reconciled here");
    assert!(matches!(error, PublishError::CannotReconcile { .. }));
    assert_eq!(transport.request_count(), 0);
}

// ── Preflight refusals ──────────────────────────────────────────────────────

#[tokio::test]
async fn a_missing_page_token_is_not_configured_before_any_request() {
    let transport = FakeTransport::new(Vec::new());
    let credentials = Credentials::new("111111111111111", "");
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .publish(video_url_request())
        .await
        .expect_err("no token must be refused");
    assert_eq!(error.code(), "FACEBOOK_NOT_CONFIGURED");
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_missing_local_file_is_refused_before_any_request() {
    let transport = FakeTransport::new(Vec::new());
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .publish(PagePost::Video {
            source: MediaSource::LocalFile(PathBuf::from("/nonexistent/xpst-facebook/clip.mp4")),
            measurements: MediaMeasurements::default(),
            caption: "hello".to_string(),
            title: None,
        })
        .await
        .expect_err("a missing file must be refused");
    assert_eq!(error.code(), "FACEBOOK_MEDIA_NOT_FOUND");
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn a_private_url_is_refused_before_any_request() {
    let transport = FakeTransport::new(Vec::new());
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .publish(PagePost::Video {
            source: MediaSource::PublicUrl("https://192.168.1.4/clip.mp4".to_string()), // public-safety: allow-private-ip
            measurements: MediaMeasurements::default(),
            caption: "hello".to_string(),
            title: None,
        })
        .await
        .expect_err("a private URL must be refused");
    assert_eq!(error.code(), "facebook.media.invalid_public_url");
    assert_eq!(transport.request_count(), 0);
}

#[tokio::test]
async fn identity_without_credentials_is_not_configured_before_any_request() {
    for (page_id, token) in [
        ("", "EAAG-page-token-not-a-real-secret"),
        ("111111111111111", ""),
        ("", ""),
        ("   ", "   "),
    ] {
        let transport = FakeTransport::new(Vec::new());
        let credentials = Credentials::new(page_id, token);
        let publisher = Publisher::new(&transport, &credentials);

        let error = publisher
            .identity()
            .await
            .expect_err("an incomplete credential must be refused");
        assert_eq!(error.code(), "FACEBOOK_NOT_CONFIGURED");
        assert!(
            matches!(error, PublishError::Refused(_)),
            "a refusal, not a transport failure: {error:?}"
        );
        assert_eq!(
            transport.request_count(),
            0,
            "no request may be sent for page_id={page_id:?} token_empty={}",
            token.is_empty()
        );
    }
}

#[tokio::test]
async fn delete_without_credentials_is_pending_not_configured_before_any_request() {
    for (page_id, token) in [
        ("", "EAAG-page-token-not-a-real-secret"),
        ("111111111111111", ""),
        ("", ""),
    ] {
        let transport = FakeTransport::new(Vec::new());
        let credentials = Credentials::new(page_id, token);
        let publisher = Publisher::new(&transport, &credentials);

        let report = publisher.delete("post-1").await;
        assert_eq!(report.outcome, DeleteOutcome::Pending);
        assert_eq!(report.post_id, "post-1");
        assert!(
            report
                .detail
                .as_deref()
                .is_some_and(|detail| detail.starts_with("FACEBOOK_NOT_CONFIGURED")),
            "detail names the refusal: {:?}",
            report.detail
        );
        assert_eq!(
            transport.request_count(),
            0,
            "no request may be sent for page_id={page_id:?} token_empty={}",
            token.is_empty()
        );
    }
}

#[tokio::test]
async fn reconcile_without_credentials_is_not_configured_before_any_request() {
    let transport = FakeTransport::new(Vec::new());
    let credentials = Credentials::new("111111111111111", "");
    let publisher = Publisher::new(&transport, &credentials);
    let unconfirmed = Unconfirmed::new(
        xpst_provider::Platform::Meta,
        xpst_provider::Operation::CreatePagePost,
        vec![xpst_provider::Candidate::page("111111111111111")],
        xpst_provider::Reconciliation::ReadPageFeed {
            page_id: "111111111111111".to_string(),
            url: "https://graph.facebook.com/v26.0/111111111111111/feed".to_string(),
        },
        "the answer was lost",
    );

    let error = publisher
        .reconcile(&unconfirmed, "hello page")
        .await
        .expect_err("an incomplete credential must be refused");
    assert_eq!(error.code(), "FACEBOOK_NOT_CONFIGURED");
    assert!(matches!(error, PublishError::Refused(_)), "{error:?}");
    assert_eq!(transport.request_count(), 0);
}

// ── Capability declaration ──────────────────────────────────────────────────

#[test]
fn the_capability_declaration_is_page_scoped_video_only_and_restricted() {
    let capabilities = provider_capabilities();
    assert_eq!(
        capabilities.platform,
        xpst_provider::contract::PlatformId::Facebook
    );
    assert_eq!(
        capabilities.access_class,
        xpst_provider::contract::AccessClass::RestrictedApi
    );
    assert!(capabilities.supports(xpst_provider::contract::ContentKind::Video));
    assert!(!capabilities.supports(xpst_provider::contract::ContentKind::Image));
    assert!(!capabilities.supports(xpst_provider::contract::ContentKind::Text));
    assert!(capabilities.supports_readback);
    assert!(capabilities.supports_delete);
    assert!(capabilities.gate_note.contains("pages_manage_posts"));
    assert!(capabilities.gate_note.contains("app review"));
    assert!(capabilities.gate_note.contains("personal profiles"));
}

// ── Graph scalar shapes ─────────────────────────────────────────────────────

#[tokio::test]
async fn a_numeric_page_id_is_read_as_its_decimal_string() {
    // The Graph API returns ids as strings, but a numeric id must not be
    // dropped: Python's `str(payload.get("id", ""))` accepts both.
    let transport = FakeTransport::new(vec![json(
        200,
        r#"{"data":[{"id":111111111111111,"name":"Page A","access_token":"EAAG-page-token-not-a-real-secret"}]}"#,
    )]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let pages = publisher
        .list_pages("EAAG-user-token-not-a-real-secret")
        .await
        .expect("the script lists one Page");
    assert_eq!(pages.len(), 1);
    assert_eq!(pages[0].id, "111111111111111");
}

#[tokio::test]
async fn a_non_object_json_payload_is_malformed_not_a_success() {
    let transport = FakeTransport::new(vec![json(200, r#"["not","an","object"]"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher
        .identity()
        .await
        .expect_err("a list is not a Graph answer");
    assert!(
        matches!(error, PublishError::MalformedBody { .. }),
        "a non-object payload is malformed: {error:?}"
    );
}

#[tokio::test]
async fn an_identity_payload_without_an_id_is_a_page_mismatch() {
    let transport = FakeTransport::new(vec![json(200, r#"{"name":"No id"}"#)]);
    let credentials = credentials();
    let publisher = Publisher::new(&transport, &credentials);

    let error = publisher.identity().await.expect_err("no id is a mismatch");
    assert_eq!(error.code(), "FACEBOOK_PAGE_MISMATCH");
}
