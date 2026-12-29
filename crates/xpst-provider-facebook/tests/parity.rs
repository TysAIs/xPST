//! Parity against the shipped Python `FacebookPagePublisher` request shapes.
//!
//! The fixture `fixtures/facebook_shapes.json` was captured by driving the real
//! `xpst.platforms.facebook` classes (a throwaway script, not committed) through
//! a scripted `httpx.MockTransport` and recording every request it sent: method,
//! URL, query/form parameters and multipart file parts. This test replays the
//! same scenarios against the Rust publisher and asserts the requests match.
//!
//! # Recorded divergences
//!
//! Three outcomes differ from the Python reference on purpose, and each is
//! asserted here rather than hidden:
//!
//! * **A 2xx without an id is `Unconfirmed`, not a plain error.** The Python
//!   `publish_video` raises `FacebookError("FACEBOOK_PUBLISH_ERROR: no video id
//!   in the Graph response.")`; the Rust crate reports
//!   [`PublishError::Unconfirmed`] because a 2xx that omitted the id may still
//!   have created the post, and retrying blind would duplicate it. The request
//!   shape is identical; only the outcome classification differs.
//! * **A missing local file is refused with its own code.** Python raises the
//!   base `FacebookError` (code `FACEBOOK_ERROR`) whose message starts
//!   `FACEBOOK_MEDIA_NOT_FOUND: no such file: …`; the Rust crate reports a
//!   [`Refusal`] with code `FACEBOOK_MEDIA_NOT_FOUND` and the same message
//!   prefix. The message is the contract; the code is more specific.
//! * **Error prose is the Rust crate's own.** The stable `code` tokens
//!   (`FACEBOOK_INVALID_TOKEN`, `FACEBOOK_RATE_LIMITED`, …) are compared
//!   exactly; the human sentence around them is not, because the Python
//!   connector's `action` strings (`Facebook user probe failed`) are not part of
//!   the wire contract.
//!
//! Everything else — the endpoint paths, the `fields` lists, the `limit`, the
//! `description`/`caption`/`message`/`link`/`title`/`file_url`/`url`/`published`
//! parameters, the multipart `source` part's name, filename and content type,
//! the `access_token` placement, the delete query, the pagination cursor — is
//! compared exactly.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::Value;
use xpst_provider_facebook::{
    provider_capabilities, select_page, Credentials, HttpRequest, HttpResponse, MediaMeasurements,
    MediaSource, Method, Page, PagePost, PublishError, Publisher, Transport, TransportError,
};

const FIXTURE: &str = include_str!("fixtures/facebook_shapes.json");
const PAGE_A: &str = "111111111111111";
const PAGE_B: &str = "222222222222222";
const USER_TOKEN: &str = "EAAG-user-token-not-a-real-secret";
const PAGE_TOKEN: &str = "EAAG-page-token-not-a-real-secret";

struct ScriptedTransport {
    responses: Mutex<VecDeque<HttpResponse>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl ScriptedTransport {
    fn new(responses: Vec<HttpResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl Transport for ScriptedTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        self.responses
            .lock()
            .expect("responses lock")
            .pop_front()
            .ok_or_else(|| TransportError::post_send("the fake transport had no response scripted"))
    }
}

fn credentials() -> Credentials {
    Credentials::new(PAGE_A, PAGE_TOKEN)
}

fn responses_from(scenario: &Value) -> Vec<HttpResponse> {
    scenario["responses"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .map(|entry| {
                    let headers = entry["headers"]
                        .as_object()
                        .map(|map| {
                            map.iter()
                                .map(|(name, value)| {
                                    (
                                        name.clone(),
                                        value.as_str().expect("header string").to_string(),
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    HttpResponse::new(
                        u16::try_from(entry["status"].as_u64().expect("status"))
                            .expect("u16 status"),
                        headers,
                        entry["body"].as_str().expect("body").to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One recorded call, normalised so Python and Rust can be compared.
#[derive(Debug, PartialEq, Eq)]
struct Call {
    method: String,
    url: String,
    params: BTreeMap<String, String>,
    files: Vec<(String, String, String, usize)>,
}

fn python_calls(scenario: &Value) -> Vec<Call> {
    scenario["calls"]
        .as_array()
        .expect("calls array")
        .iter()
        .map(|call| {
            let params = call["params"]
                .as_object()
                .expect("params object")
                .iter()
                .map(|(key, value)| {
                    (
                        key.clone(),
                        value.as_str().expect("param string").to_string(),
                    )
                })
                .collect();
            let files = call["files"]
                .as_array()
                .map(|entries| {
                    entries
                        .iter()
                        .map(|file| {
                            (
                                file["name"].as_str().expect("name").to_string(),
                                file["filename"].as_str().expect("filename").to_string(),
                                file["content_type"]
                                    .as_str()
                                    .expect("content_type")
                                    .to_string(),
                                usize::try_from(file["bytes"].as_u64().expect("bytes"))
                                    .expect("usize"),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            Call {
                method: call["method"].as_str().expect("method").to_string(),
                url: call["url"].as_str().expect("url").to_string(),
                params,
                files,
            }
        })
        .collect()
}

fn rust_calls(requests: &[HttpRequest]) -> Vec<Call> {
    requests
        .iter()
        .map(|request| {
            let method = match request.method {
                Method::Get => "get",
                Method::PostForm | Method::PostMultipart => "post",
                Method::Delete => "delete",
            }
            .to_string();
            // A `paging.next` URL carries its own query; fold it into `params`
            // so the comparison is about the effective request, not its spelling.
            let (url, inline_query) = match request.url.split_once('?') {
                Some((head, query)) => (head.to_string(), parse_query(query)),
                None => (request.url.clone(), BTreeMap::new()),
            };
            let mut params = inline_query;
            match request.method {
                Method::PostForm | Method::PostMultipart => {
                    params.extend(request.form.iter().cloned());
                }
                Method::Get | Method::Delete => {
                    params.extend(request.query.iter().cloned());
                }
            }
            let files = request
                .file
                .as_ref()
                .map(|file| {
                    vec![(
                        file.field.clone(),
                        file.file_name.clone(),
                        file.content_type.clone(),
                        file.bytes.len(),
                    )]
                })
                .unwrap_or_default();
            Call {
                method,
                url,
                params,
                files,
            }
        })
        .collect()
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn page(id: &str, name: &str) -> Page {
    Page {
        id: id.to_string(),
        name: name.to_string(),
        access_token: PAGE_TOKEN.to_string(),
        category: "Software".to_string(),
        link: format!("https://www.facebook.com/{id}"),
        tasks: vec!["MANAGE".to_string(), "CREATE_CONTENT".to_string()],
    }
}

fn video_url_request(caption: &str) -> PagePost {
    PagePost::Video {
        source: MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string()),
        measurements: MediaMeasurements::default(),
        caption: caption.to_string(),
        title: None,
    }
}

fn work_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("xpst-facebook-parity-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create work dir");
    dir
}

#[tokio::test]
async fn every_captured_python_scenario_matches_the_rust_request_shapes() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let scenarios = fixture.as_object().expect("fixture is an object");
    assert_eq!(
        scenarios.len(),
        37,
        "the fixture must carry every captured scenario; a missing row would make this loop vacuous"
    );

    let dir = work_dir();
    let video = dir.join("clip.mp4");
    std::fs::write(&video, b"not-a-real-video").expect("write clip");
    let photo = dir.join("photo.jpg");
    std::fs::write(&photo, b"not-a-real-photo").expect("write photo");

    let mut compared = 0usize;
    for (name, scenario) in scenarios {
        let transport = ScriptedTransport::new(responses_from(scenario));
        let credentials = credentials();
        let publisher = Publisher::new(&transport, &credentials);

        let outcome: Result<(), PublishError> = match name.as_str() {
            "list_pages" | "list_pages_paginated" => {
                publisher.list_pages(USER_TOKEN).await.map(|_| ())
            }
            "list_pages_empty" => publisher.list_pages(USER_TOKEN).await.map(|_| ()),
            "list_pages_no_token" => publisher.list_pages("").await.map(|_| ()),
            "select_single" => select_page(&[page(PAGE_A, "Only Page")], None)
                .map(|_| ())
                .map_err(PublishError::from),
            "select_explicit" => select_page(&[page(PAGE_A, "A"), page(PAGE_B, "B")], Some(PAGE_B))
                .map(|_| ())
                .map_err(PublishError::from),
            "select_not_found" => select_page(&[page(PAGE_A, "A")], Some("555"))
                .map(|_| ())
                .map_err(PublishError::from),
            "select_ambiguous" => select_page(&[page(PAGE_A, "A"), page(PAGE_B, "B")], None)
                .map(|_| ())
                .map_err(PublishError::from),
            "select_empty" => select_page(&[], None)
                .map(|_| ())
                .map_err(PublishError::from),
            "publish_video_local" => publisher
                .publish(PagePost::Video {
                    source: MediaSource::LocalFile(video.clone()),
                    measurements: MediaMeasurements::default(),
                    caption: "hello page".to_string(),
                    title: None,
                })
                .await
                .map(|_| ()),
            "publish_video_url" => publisher
                .publish(video_url_request("hello page"))
                .await
                .map(|_| ()),
            "publish_video_title" => publisher
                .publish(PagePost::Video {
                    source: MediaSource::PublicUrl("https://cdn.example.com/clip.mp4".to_string()),
                    measurements: MediaMeasurements::default(),
                    caption: "hello page".to_string(),
                    title: Some("My title".to_string()),
                })
                .await
                .map(|_| ()),
            "publish_photo_local" => publisher
                .publish(PagePost::Photo {
                    source: MediaSource::LocalFile(photo.clone()),
                    caption: "a photo".to_string(),
                })
                .await
                .map(|_| ()),
            "publish_photo_url" => publisher
                .publish(PagePost::Photo {
                    source: MediaSource::PublicUrl("https://cdn.example.com/photo.jpg".to_string()),
                    caption: "a photo".to_string(),
                })
                .await
                .map(|_| ()),
            "publish_text" => publisher
                .publish(PagePost::Text {
                    message: "hello from the page".to_string(),
                    link: None,
                })
                .await
                .map(|_| ()),
            "publish_text_link" => publisher
                .publish(PagePost::Text {
                    message: "hello from the page".to_string(),
                    link: Some("https://example.com".to_string()),
                })
                .await
                .map(|_| ()),
            "publish_video_caption_truncated" => publisher
                .publish(video_url_request(&"a".repeat(63_206 + 1)))
                .await
                .map(|_| ()),
            "publish_text_truncated" => publisher
                .publish(PagePost::Text {
                    message: "b".repeat(63_206 + 5),
                    link: None,
                })
                .await
                .map(|_| ()),
            "publish_video_missing_file" => publisher
                .publish(PagePost::Video {
                    source: MediaSource::LocalFile(PathBuf::from("missing.mp4")),
                    measurements: MediaMeasurements::default(),
                    caption: "hello".to_string(),
                    title: None,
                })
                .await
                .map(|_| ()),
            "publish_video_no_id" => publisher
                .publish(video_url_request("hello"))
                .await
                .map(|_| ()),
            "delete_post" => {
                let report = publisher.delete("post-1").await;
                assert!(
                    report.outcome.is_deleted(),
                    "{name}: delete must be confirmed"
                );
                Ok(())
            }
            "fetch_page" => publisher.identity().await.map(|_| ()),
            "error_code_190"
            | "error_code_102"
            | "error_code_10"
            | "error_code_200"
            | "error_code_803"
            | "error_code_4"
            | "error_code_17"
            | "error_code_32"
            | "error_code_613"
            | "error_code_999"
            | "error_message_carries_code"
            | "error_retry_after"
            | "error_rate_limited_prefix"
            | "error_non_json" => publisher.identity().await.map(|_| ()),
            "manifest" => Ok(()),
            other => panic!("scenario {other} has no Rust driver; add one rather than skipping it"),
        };

        let expected = python_calls(scenario);
        let actual = rust_calls(&transport.requests());
        assert_eq!(
            actual, expected,
            "scenario {name}: the Rust request sequence must match the Python capture"
        );
        compared += 1;

        // The outcome must carry the Python connector's stable code, or the
        // recorded divergence.
        let python_code = scenario["outcome"]["code"].as_str();
        match name.as_str() {
            "publish_video_no_id" => {
                assert!(
                    matches!(&outcome, Err(PublishError::Unconfirmed(_))),
                    "{name}: a 2xx without an id is Unconfirmed here, got {outcome:?}"
                );
            }
            "publish_video_missing_file" => {
                assert!(
                    matches!(&outcome, Err(PublishError::Refused(r)) if r.code == "FACEBOOK_MEDIA_NOT_FOUND"),
                    "{name}: a missing file is refused with its own code, got {outcome:?}"
                );
                assert_eq!(python_code, Some("FACEBOOK_ERROR"));
            }
            "manifest" => {
                let capabilities = provider_capabilities();
                let result = &scenario["outcome"]["result"];
                assert_eq!(result["name"], "facebook");
                assert_eq!(result["display_name"], capabilities.display_name);
                assert_eq!(result["content"], serde_json::json!(["video"]));
                assert_eq!(result["page_scoped"], true);
                assert_eq!(
                    result["max_caption_length"].as_u64(),
                    Some(capabilities.max_caption_chars as u64)
                );
                assert_eq!(result["publish_endpoint"], "/{page_id}/videos");
                assert!(capabilities.supports(xpst_provider::contract::ContentKind::Video));
                assert!(!capabilities.supports(xpst_provider::contract::ContentKind::Image));
                assert!(!capabilities.supports(xpst_provider::contract::ContentKind::Text));
            }
            _ => match python_code {
                Some(code) => {
                    let actual_code = outcome
                        .as_ref()
                        .err()
                        .map(PublishError::code)
                        .unwrap_or("FACEBOOK_OK");
                    assert_eq!(
                        actual_code, code,
                        "{name}: the Rust outcome code must match the Python capture"
                    );
                }
                None => assert!(outcome.is_ok(), "{name}: expected success, got {outcome:?}"),
            },
        }
    }
    assert_eq!(compared, 37, "every scenario must be compared");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_fixture_records_the_python_shapes_the_divergences_refer_to() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    // The 2xx-without-id scenario is the one the Unconfirmed divergence names.
    assert_eq!(
        fixture["publish_video_no_id"]["outcome"]["code"],
        "FACEBOOK_ERROR"
    );
    assert!(fixture["publish_video_no_id"]["outcome"]["message"]
        .as_str()
        .expect("message")
        .starts_with("FACEBOOK_PUBLISH_ERROR: no video id"));
    // The missing-file scenario is the one the refusal-code divergence names.
    assert!(fixture["publish_video_missing_file"]["outcome"]["message"]
        .as_str()
        .expect("message")
        .starts_with("FACEBOOK_MEDIA_NOT_FOUND: no such file:"));
    // The video host is the separate graph-video host, not graph.facebook.com.
    assert_eq!(
        fixture["publish_video_url"]["calls"][0]["url"],
        "https://graph-video.facebook.com/v26.0/111111111111111/videos"
    );
    // The photo and text endpoints are on the plain host.
    assert_eq!(
        fixture["publish_photo_url"]["calls"][0]["url"],
        "https://graph.facebook.com/v26.0/111111111111111/photos"
    );
    assert_eq!(
        fixture["publish_text"]["calls"][0]["url"],
        "https://graph.facebook.com/v26.0/111111111111111/feed"
    );
    // The caption limit is the Python constant, not a hand-typed number.
    let description = fixture["publish_video_caption_truncated"]["calls"][0]["params"]
        ["description"]
        .as_str()
        .expect("description");
    assert_eq!(description.chars().count(), 63_206);
}
