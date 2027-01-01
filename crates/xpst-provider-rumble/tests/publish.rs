//! Publishing tests against a fake transport.
//!
//! Nothing here touches the network: [`FakeTransport`] replays scripted
//! responses and records the requests it saw, so every assertion is about the
//! request shape and the outcome.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;

use xpst_provider::contract::DeleteOutcome;
use xpst_provider_rumble::{
    declaration, manifest, provider_capabilities, split_caption, visibility_advisory,
    visibility_refusal, HttpRequest, HttpResponse, MediaMeasurements, MediaSource, Mode,
    PublishRequest, Publisher, RumbleConfig, Transport, TransportError, TransportErrorKind,
    DEFAULT_API_URL, DEFAULT_UPLOAD_PAGE_URL, LIVE_VERIFIED, RUMBLE_HANDOFF_CODE,
    RUMBLE_UPLOAD_CODE, RUMBLE_UPLOAD_UNVERIFIED_CODE,
};

// ── the seam's fake ─────────────────────────────────────────────────────────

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

fn json(status: u16, body: &str) -> HttpResponse {
    HttpResponse::new(
        status,
        vec![("content-type".to_string(), "application/json".to_string())],
        body,
    )
}

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("xpst-rumble-test-{}-{}", std::process::id(), name));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).ok();
    }
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn temp_video(dir: &std::path::Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).expect("write temp video");
    path
}

fn api_config(dir: &std::path::Path) -> RumbleConfig {
    RumbleConfig::from_fields(
        "partner-key-not-a-real-secret",
        DEFAULT_API_URL,
        dir.join("handoff").display().to_string(),
        DEFAULT_UPLOAD_PAGE_URL,
    )
}

fn handoff_config(dir: &std::path::Path) -> RumbleConfig {
    RumbleConfig::from_fields(
        "",
        DEFAULT_API_URL,
        dir.join("handoff").display().to_string(),
        DEFAULT_UPLOAD_PAGE_URL,
    )
}

// ── the api path ────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_api_path_posts_one_multipart_request_with_the_bearer_key() {
    let dir = temp_dir("api-request");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    let transport = FakeTransport::new(vec![json(
        200,
        r#"{"id":"abc123","url":"https://rumble.com/vabc123.html"}"#,
    )]);
    let publisher = Publisher::new(&transport, api_config(&dir));

    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video),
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
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.retryable, None);
    assert_eq!(outcome.metadata["integration"], "integration_uncertain");
    assert_eq!(outcome.metadata["mode"], "api");
    assert_eq!(outcome.metadata["raw"]["id"], "abc123");

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.url, DEFAULT_API_URL);
    assert_eq!(
        request.header("Authorization"),
        Some("Bearer partner-key-not-a-real-secret")
    );
    assert_eq!(request.form_value("title"), Some("Episode title"));
    assert_eq!(request.form_value("description"), Some("body copy"));
    assert_eq!(request.form_value("visibility"), Some("public"));
    let file = request.file.as_ref().expect("a file part");
    assert_eq!(file.field, "video");
    assert_eq!(file.file_name, "episode.mp4");
    assert_eq!(file.content_type, "video/mp4");
    assert_eq!(file.bytes, b"rendition bytes");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn the_id_falls_back_to_video_id_then_slug_and_the_url_to_the_rumble_pattern() {
    let dir = temp_dir("id-fallback");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    for (body, expected_id) in [
        (r#"{"video_id":"vid-9"}"#, "vid-9"),
        (r#"{"slug":"my-slug"}"#, "my-slug"),
        (r#"{"id":"","video_id":"v2"}"#, "v2"),
    ] {
        let transport = FakeTransport::new(vec![json(200, body)]);
        let publisher = Publisher::new(&transport, api_config(&dir));
        let outcome = publisher
            .publish(PublishRequest::new(
                MediaSource::LocalFile(video.clone()),
                "Episode",
            ))
            .await
            .expect("the script publishes");
        assert!(outcome.success, "{body}");
        assert_eq!(outcome.post_id.as_deref(), Some(expected_id), "{body}");
        assert_eq!(
            outcome.post_url.as_deref(),
            Some(format!("https://rumble.com/v{expected_id}.html").as_str()),
            "{body}"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_video_url_field_wins_over_the_rumble_pattern() {
    let dir = temp_dir("video-url");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    let transport = FakeTransport::new(vec![json(
        200,
        r#"{"id":"x1","video_url":"https://rumble.com/vx1-custom.html"}"#,
    )]);
    let publisher = Publisher::new(&transport, api_config(&dir));
    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video),
            "Episode",
        ))
        .await
        .expect("the script publishes");
    assert_eq!(
        outcome.post_url.as_deref(),
        Some("https://rumble.com/vx1-custom.html")
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_requested_visibility_is_sent_verbatim_and_empty_means_public() {
    let dir = temp_dir("visibility");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    for (requested, expected) in [
        (Some("private"), "private"),
        (Some(""), "public"),
        (None, "public"),
    ] {
        let transport = FakeTransport::new(vec![json(200, r#"{"id":"abc123"}"#)]);
        let publisher = Publisher::new(&transport, api_config(&dir));
        let mut request = PublishRequest::new(MediaSource::LocalFile(video.clone()), "Episode");
        if let Some(value) = requested {
            request = request.with_visibility(value);
        }
        publisher
            .publish(request)
            .await
            .expect("the script publishes");
        assert_eq!(
            transport.requests()[0].form_value("visibility"),
            Some(expected),
            "requested {requested:?}"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_response_without_a_usable_id_is_unverified_and_not_retryable() {
    let dir = temp_dir("missing-id");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    for body in [
        r#"{"title":"no id"}"#,
        r#"{"id":123}"#,
        r#"{"id":"   "}"#,
        r#"{"id":null}"#,
    ] {
        let transport = FakeTransport::new(vec![json(200, body)]);
        let publisher = Publisher::new(&transport, api_config(&dir));
        let outcome = publisher
            .publish(PublishRequest::new(
                MediaSource::LocalFile(video.clone()),
                "Episode",
            ))
            .await
            .expect("the script answers");
        assert!(!outcome.success, "{body}");
        assert_eq!(outcome.post_id, None, "{body}");
        assert_eq!(outcome.post_url, None, "{body}");
        assert_eq!(outcome.retryable, Some(false), "{body}");
        assert_eq!(
            outcome.code(),
            Some(RUMBLE_UPLOAD_UNVERIFIED_CODE),
            "{body}"
        );
        assert!(
            outcome
                .error
                .as_deref()
                .unwrap_or_default()
                .starts_with("RUMBLE_UPLOAD_UNVERIFIED: response had no video id ("),
            "{body}: {:?}",
            outcome.error
        );
        assert_eq!(outcome.metadata["integration"], "integration_uncertain");
        assert_eq!(outcome.metadata["mode"], "api");
        assert!(outcome.metadata.get("raw").is_none(), "{body}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_transport_error_is_a_retryable_upload_error() {
    let dir = temp_dir("transport-error");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    let transport = FakeTransport::with_steps(vec![Err(TransportError::new(
        TransportErrorKind::Timeout,
        "no answer inside the deadline",
    ))]);
    let publisher = Publisher::new(&transport, api_config(&dir));
    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video),
            "Episode",
        ))
        .await
        .expect("a transport error is an outcome, not a refusal");
    assert!(!outcome.success);
    assert_eq!(outcome.retryable, Some(true));
    assert_eq!(outcome.code(), Some(RUMBLE_UPLOAD_CODE));
    assert_eq!(
        outcome.error.as_deref(),
        Some("RUMBLE_UPLOAD_ERROR: no answer inside the deadline")
    );
    assert_eq!(outcome.metadata["mode"], "api");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_non_2xx_answer_is_a_retryable_upload_error_naming_the_status() {
    let dir = temp_dir("http-error");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    let transport = FakeTransport::new(vec![json(403, r#"{"error":"partner only"}"#)]);
    let publisher = Publisher::new(&transport, api_config(&dir));
    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video),
            "Episode",
        ))
        .await
        .expect("a 403 is an outcome");
    assert!(!outcome.success);
    assert_eq!(outcome.retryable, Some(true));
    assert_eq!(outcome.code(), Some(RUMBLE_UPLOAD_CODE));
    assert_eq!(
        outcome.error.as_deref(),
        Some("RUMBLE_UPLOAD_ERROR: HTTP 403 from https://rumble.com/-/api/v1/media")
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_2xx_body_that_is_not_json_is_a_retryable_upload_error() {
    let dir = temp_dir("non-json");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    let transport = FakeTransport::new(vec![HttpResponse::new(
        200,
        Vec::new(),
        "<html>login</html>",
    )]);
    let publisher = Publisher::new(&transport, api_config(&dir));
    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video),
            "Episode",
        ))
        .await
        .expect("a non-JSON 2xx is an outcome");
    assert!(!outcome.success);
    assert_eq!(outcome.retryable, Some(true));
    assert_eq!(outcome.code(), Some(RUMBLE_UPLOAD_CODE));
    assert!(outcome
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("response was not JSON"));
    std::fs::remove_dir_all(&dir).ok();
}

// ── the manual handoff path ─────────────────────────────────────────────────

#[tokio::test]
async fn without_a_key_the_rendition_is_exported_and_reported_as_a_handoff() {
    let dir = temp_dir("handoff");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    let transport = FakeTransport::new(Vec::new());
    let publisher = Publisher::new(&transport, handoff_config(&dir));

    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video.clone()),
            "Episode title\nbody copy",
        ))
        .await
        .expect("a handoff is an outcome");

    assert!(!outcome.success, "a handoff is not a publication");
    assert_eq!(outcome.post_id, None);
    assert_eq!(outcome.post_url, None);
    assert_eq!(outcome.retryable, Some(false));
    assert_eq!(outcome.code(), Some(RUMBLE_HANDOFF_CODE));
    assert!(outcome.is_handoff());
    assert_eq!(
        transport.request_count(),
        0,
        "the handoff path sends nothing"
    );

    let error = outcome.error.as_deref().expect("an error sentence");
    assert!(error.contains("nothing was uploaded"), "{error}");
    assert!(error.contains("https://rumble.com/upload.php"), "{error}");
    assert!(error.contains("accounts.rumble.api_key"), "{error}");

    let record = outcome.handoff().expect("the handoff record");
    let exported = PathBuf::from(record["video"].as_str().expect("video"));
    let sidecar = PathBuf::from(record["caption_file"].as_str().expect("caption_file"));
    assert_eq!(exported, dir.join("handoff").join("episode.mp4"));
    assert_eq!(sidecar, dir.join("handoff").join("episode.md"));
    assert_eq!(
        std::fs::read(&exported).expect("exported"),
        b"rendition bytes"
    );
    assert_eq!(record["upload_page_url"], "https://rumble.com/upload.php");
    assert_eq!(record["title"], "Episode title");
    assert_eq!(record["integration"], "integration_uncertain");

    let sidecar_text = std::fs::read_to_string(&sidecar).expect("sidecar");
    assert_eq!(
        sidecar_text,
        "# Episode title\n\nbody copy\n\n---\nUpload to: https://rumble.com/upload.php\n\
         Caption as given:\n\nEpisode title\nbody copy\n"
    );
    let record_text =
        std::fs::read_to_string(dir.join("handoff").join("episode.handoff.json")).expect("record");
    assert_eq!(
        record_text,
        format!(
            "{{\n  \"video\": \"{}\",\n  \"caption_file\": \"{}\",\n  \"upload_page_url\": \
             \"https://rumble.com/upload.php\",\n  \"title\": \"Episode title\",\n  \
             \"integration\": \"integration_uncertain\"\n}}\n",
            exported.display(),
            sidecar.display()
        )
    );
    assert_eq!(outcome.metadata["integration"], "integration_uncertain");
    assert_eq!(outcome.metadata["mode"], "manual_handoff");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_handoff_export_failure_is_retryable_and_names_the_directory() {
    let dir = temp_dir("handoff-failure");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    let blocker = dir.join("blocker");
    std::fs::write(&blocker, "not a directory").expect("write blocker");
    let config = RumbleConfig::from_fields(
        "",
        DEFAULT_API_URL,
        blocker.join("handoff").display().to_string(),
        DEFAULT_UPLOAD_PAGE_URL,
    );
    let transport = FakeTransport::new(Vec::new());
    let publisher = Publisher::new(&transport, config);
    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video),
            "Episode",
        ))
        .await
        .expect("an export failure is an outcome");
    assert!(!outcome.success);
    assert_eq!(outcome.retryable, Some(true));
    assert_eq!(outcome.code(), Some(RUMBLE_HANDOFF_CODE));
    let error = outcome.error.as_deref().expect("an error sentence");
    assert!(
        error.starts_with(&format!(
            "RUMBLE_MANUAL_HANDOFF: could not export the rendition to {}: ",
            blocker.join("handoff").display()
        )),
        "{error}"
    );
    assert!(outcome.handoff().is_none());
    assert_eq!(outcome.metadata["mode"], "manual_handoff");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_source_already_in_the_handoff_directory_is_not_copied_over_itself() {
    let dir = temp_dir("handoff-in-place");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    let config = RumbleConfig::from_fields(
        "",
        DEFAULT_API_URL,
        dir.display().to_string(),
        DEFAULT_UPLOAD_PAGE_URL,
    );
    let transport = FakeTransport::new(Vec::new());
    let publisher = Publisher::new(&transport, config);
    let outcome = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video.clone()),
            "Episode",
        ))
        .await
        .expect("a handoff is an outcome");
    assert!(outcome.is_handoff());
    assert_eq!(
        std::fs::read(&video).expect("still there"),
        b"rendition bytes"
    );
    assert!(dir.join("episode.md").exists());
    assert!(dir.join("episode.handoff.json").exists());
    std::fs::remove_dir_all(&dir).ok();
}

// ── preflight refusals ──────────────────────────────────────────────────────

#[tokio::test]
async fn a_missing_file_is_refused_before_any_request_or_write() {
    let dir = temp_dir("missing-file");
    let transport = FakeTransport::new(Vec::new());
    let publisher = Publisher::new(&transport, api_config(&dir));
    let refusal = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(dir.join("nope.mp4")),
            "Episode",
        ))
        .await
        .expect_err("a missing file is refused");
    assert_eq!(refusal.code, "RUMBLE_MEDIA_NOT_FOUND");
    assert_eq!(transport.request_count(), 0);
    assert!(!dir.join("handoff").exists(), "nothing was written");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn an_empty_file_is_refused_before_any_request() {
    let dir = temp_dir("empty-file");
    let video = temp_video(&dir, "episode.mp4", b"");
    let transport = FakeTransport::new(Vec::new());
    let publisher = Publisher::new(&transport, api_config(&dir));
    let refusal = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video),
            "Episode",
        ))
        .await
        .expect_err("an empty file is refused");
    assert_eq!(refusal.code, "RUMBLE_MEDIA_EMPTY");
    assert_eq!(transport.request_count(), 0);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_public_url_is_refused_before_any_request() {
    let dir = temp_dir("url-refused");
    let transport = FakeTransport::new(Vec::new());
    let publisher = Publisher::new(&transport, api_config(&dir));
    let refusal = publisher
        .publish(PublishRequest::new(
            MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string()),
            "Episode",
        ))
        .await
        .expect_err("a URL is refused");
    assert_eq!(refusal.code, "rumble.media.needs_local_file");
    assert_eq!(transport.request_count(), 0);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn an_unsupported_container_is_refused_before_any_request() {
    let dir = temp_dir("container");
    let video = temp_video(&dir, "episode.avi", b"rendition bytes");
    let transport = FakeTransport::new(Vec::new());
    let publisher = Publisher::new(&transport, api_config(&dir));
    let refusal = publisher
        .publish(PublishRequest::new(
            MediaSource::LocalFile(video),
            "Episode",
        ))
        .await
        .expect_err("avi is refused");
    assert_eq!(refusal.code, "rumble.video.unsupported_container");
    assert_eq!(transport.request_count(), 0);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_long_video_is_not_refused_on_duration_or_size() {
    let dir = temp_dir("long-video");
    let video = temp_video(&dir, "episode.mp4", b"rendition bytes");
    let transport = FakeTransport::new(vec![json(200, r#"{"id":"abc123"}"#)]);
    let publisher = Publisher::new(&transport, api_config(&dir));
    let outcome = publisher
        .publish(
            PublishRequest::new(MediaSource::LocalFile(video), "Episode").with_measurements(
                MediaMeasurements {
                    duration_s: Some(7.0 * 3600.0),
                    size_bytes: Some(50 * 1024 * 1024 * 1024),
                    ..MediaMeasurements::default()
                },
            ),
        )
        .await
        .expect("no ceiling is declared");
    assert!(outcome.success);
    std::fs::remove_dir_all(&dir).ok();
}

// ── health, delete, manifest, capability, visibility ────────────────────────

#[test]
fn health_reports_the_mode_without_a_network_call() {
    let dir = temp_dir("health");
    let transport = FakeTransport::new(Vec::new());
    let handoff = Publisher::new(&transport, handoff_config(&dir));
    let health = handoff.health();
    assert_eq!(health.platform, "rumble");
    assert!(health.authenticated);
    assert!(health.session_valid);
    assert_eq!(health.error, None);
    assert_eq!(health.details.mode, Mode::ManualHandoff);
    assert_eq!(health.details.integration, "integration_uncertain");
    assert!(!health.details.verified_live);
    assert_eq!(
        health.details.manual_handoff_dir,
        dir.join("handoff").display().to_string()
    );
    assert_eq!(
        health.details.upload_page_url,
        "https://rumble.com/upload.php"
    );

    let api = Publisher::new(&transport, api_config(&dir));
    let health = api.health();
    assert_eq!(health.details.mode, Mode::Api);
    assert!(health.authenticated);
    assert_eq!(transport.request_count(), 0, "health never dials");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn delete_is_pending_and_never_pretends_the_post_is_gone() {
    let dir = temp_dir("delete");
    let transport = FakeTransport::new(Vec::new());
    let publisher = Publisher::new(&transport, handoff_config(&dir));
    let report = publisher.delete("abc123");
    assert_eq!(report.outcome, DeleteOutcome::Pending);
    assert!(!report.outcome.is_deleted());
    assert_eq!(report.post_id, "abc123");
    assert_eq!(
        report.detail.as_deref(),
        Some("Rumble delete is a manual action in the Rumble Studio; xPST does not remove it.")
    );
    assert_eq!(transport.request_count(), 0);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_manifest_is_integration_uncertain_and_not_live_verified() {
    let dir = temp_dir("manifest");
    let no_key = manifest(&handoff_config(&dir));
    assert_eq!(no_key.name, "rumble");
    assert_eq!(no_key.display_name, "Rumble");
    assert_eq!(no_key.roles, &["video_destination"]);
    assert_eq!(no_key.capabilities, &["upload", "health"]);
    assert_eq!(no_key.auth_mode, "unknown");
    assert!(no_key.is_official_api);
    assert_eq!(no_key.docs_url, "https://rumble.com/");
    assert_eq!(no_key.content, &["video"]);
    assert_eq!(no_key.integration, "integration_uncertain");
    assert!(!no_key.verified_live);
    assert_eq!(no_key.verified_live, LIVE_VERIFIED);
    assert!(no_key.manual_handoff);
    assert_eq!(no_key.mode, Mode::ManualHandoff);
    assert_eq!(no_key.upload_page_url, "https://rumble.com/upload.php");

    let with_key = manifest(&api_config(&dir));
    assert_eq!(with_key.auth_mode, "api_v2");
    assert_eq!(with_key.mode, Mode::Api);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_capability_declaration_is_honest_about_the_gate_and_the_ceiling() {
    let declaration = declaration();
    assert_eq!(declaration.platform, "rumble");
    assert_eq!(declaration.max_title_chars, 100);
    assert_eq!(declaration.max_caption_chars, None);
    assert_eq!(declaration.max_video_duration_seconds, None);
    assert_eq!(declaration.max_video_bytes, None);
    assert_eq!(declaration.integration, "integration_uncertain");
    assert!(!declaration.verified_live);
    assert!(declaration.manual_handoff);
    assert!(declaration.note.contains("partner-gated"));
    assert!(declaration.note.contains("no self-serve developer console"));

    let capabilities = provider_capabilities();
    assert_eq!(capabilities.platform, xpst_provider::PlatformId::Rumble);
    assert_eq!(
        capabilities.access_class,
        xpst_provider::contract::AccessClass::ManualHandoff
    );
    assert!(!capabilities.supports_delete);
    assert!(!capabilities.supports_readback);
    assert_eq!(capabilities.modalities.len(), 1);
    assert_eq!(capabilities.modalities[0].max_bytes, None);
    assert_eq!(capabilities.modalities[0].max_duration_seconds, None);
}

#[test]
fn the_visibility_rule_is_the_advisory_row_of_the_python_registry() {
    assert_eq!(visibility_refusal(Some("private")), None);
    assert_eq!(visibility_refusal(Some("unlisted")), None);
    assert_eq!(visibility_refusal(Some("public")), None);
    assert_eq!(visibility_refusal(None), None);
    let advisory = visibility_advisory(Some("private")).expect("an advisory sentence");
    assert_eq!(
        advisory,
        "rumble cannot honour --visibility private: it hands the rendition off for a manual \
         upload, so xPST does not publish it at all. The post is PUBLIC there."
    );
    assert_eq!(visibility_advisory(Some("public")), None);
    let refused = visibility_refusal(Some("friends")).expect("an unknown level is refused");
    assert_eq!(
        refused,
        "'friends' is not a visibility: choose one of public, unlisted, private."
    );
}

#[test]
fn the_caption_split_is_the_python_split() {
    assert_eq!(
        split_caption("Title\nbody"),
        ("Title".to_string(), "body".to_string())
    );
    assert_eq!(split_caption(""), ("New video".to_string(), String::new()));
    assert_eq!(
        split_caption("Title"),
        ("Title".to_string(), "Title".to_string())
    );
    let (title, _) = split_caption(&"x".repeat(150));
    assert_eq!(title.chars().count(), 100);
}
