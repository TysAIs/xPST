//! Parity against the shipped Python `ThreadsUploader` request shapes.
//!
//! The fixture `fixtures/threads_shapes.json` was captured by driving the real
//! `xpst.platforms.threads.ThreadsUploader` (a throwaway script, not committed)
//! through a scripted `httpx.AsyncClient` and recording every request it sent:
//! method, URL and parameters. This test replays the same scenarios against the
//! Rust publisher and asserts the requests match.
//!
//! # Recorded divergences
//!
//! Two request shapes differ from the Python reference on purpose, and both are
//! asserted here rather than hidden:
//!
//! * **Video create sends `text`, not `caption`.** The Python uploader's video
//!   path sends `caption` as a container parameter, but Meta's Threads API
//!   documents the caption field as `text` for every media type (the same field
//!   the text path uses), and the card's endpoint contract says `video_url` +
//!   `text`. A `caption` parameter is ignored or rejected by Meta, so the Rust
//!   crate sends `text` and this test asserts the Python fixture still carries
//!   `caption` — a future Python fix will show up as a fixture diff.
//! * **Health asks for `id,username`.** The Python `check_health` asks for
//!   `id,username,threads_profile_picture_url,threads_biography`; the card's
//!   identity endpoint is `fields=id,username`, and the Rust `identity()` reads
//!   only those two fields. The extra profile fields are not part of the
//!   identity contract.
//!
//! Everything else — the endpoint paths, the `media_type` values, the
//! `creation_id` publish parameter, the `fields=status,error_message` poll, the
//! `fields=permalink` lookup, the `access_token` placement, the delete query —
//! is compared exactly.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use serde_json::Value;
use xpst_provider_threads::{
    Clock, Credentials, HttpRequest, HttpResponse, MediaMeasurements, MediaSource, Method,
    PublishError, PublishRequest, Publisher, ThreadsPost, Transport, TransportError,
};

const FIXTURE: &str = include_str!("fixtures/threads_shapes.json");
const USER_ID: &str = "17841400000000000";
const TOKEN: &str = "threads-token";
const PUBLIC_VIDEO_URL: &str = "https://cdn.example.com/clip.mp4";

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
    Credentials::new(TOKEN, USER_ID)
}

fn responses_from(scenario: &Value) -> Vec<HttpResponse> {
    scenario["responses"]
        .as_array()
        .expect("responses array")
        .iter()
        .map(|entry| {
            HttpResponse::new(
                u16::try_from(entry["status"].as_u64().expect("status")).expect("u16 status"),
                Vec::new(),
                entry["body"].as_str().expect("body").to_string(),
            )
        })
        .collect()
}

/// The fixture's calls as `(method, url, params)`.
fn python_calls(scenario: &Value) -> Vec<(String, String, BTreeMap<String, String>)> {
    scenario["calls"]
        .as_array()
        .expect("calls array")
        .iter()
        .map(|call| {
            let method = call["method"].as_str().expect("method").to_string();
            let url = call["url"].as_str().expect("url").to_string();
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
            (method, url, params)
        })
        .collect()
}

/// The Rust requests as `(method, url, params)`.
fn rust_calls(requests: &[HttpRequest]) -> Vec<(String, String, BTreeMap<String, String>)> {
    requests
        .iter()
        .map(|request| {
            let method = match request.method {
                Method::Get => "get",
                Method::PostForm => "post",
                Method::Delete => "delete",
            }
            .to_string();
            let params = match request.method {
                Method::PostForm => request.form.iter().cloned().collect(),
                Method::Get | Method::Delete => request.query.iter().cloned().collect(),
            };
            (method, request.url.clone(), params)
        })
        .collect()
}

/// Apply the two recorded divergences to the Python side so the rest can be
/// compared exactly.
fn normalise_python(scenario_name: &str, calls: &mut [(String, String, BTreeMap<String, String>)]) {
    for (method, url, params) in calls.iter_mut() {
        if method == "post"
            && url.ends_with("/threads")
            && params.get("media_type").map(String::as_str) == Some("VIDEO")
        {
            // Divergence 1: Python sends `caption`; Meta's field is `text`.
            let caption = params
                .remove("caption")
                .expect("python video create carries caption");
            params.insert("text".to_string(), caption);
        }
        if method == "get"
            && params.get("fields").map(String::as_str)
                == Some("id,username,threads_profile_picture_url,threads_biography")
        {
            // Divergence 2: the identity contract asks for id,username only.
            params.insert("fields".to_string(), "id,username".to_string());
        }
    }
    let _ = scenario_name;
}

fn video_request(text: &str) -> PublishRequest {
    PublishRequest {
        post: ThreadsPost::Video {
            source: MediaSource::PublicUrl(PUBLIC_VIDEO_URL.to_string()),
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

fn text_request(text: &str) -> PublishRequest {
    PublishRequest {
        post: ThreadsPost::Text {
            text: text.to_string(),
        },
        posts_in_last_24h: 0,
    }
}

#[tokio::test]
async fn every_captured_python_scenario_matches_the_rust_request_shapes() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let scenarios = fixture.as_object().expect("fixture is an object");
    assert_eq!(
        scenarios.len(),
        17,
        "the fixture must carry every captured scenario; a missing row would make this loop vacuous"
    );

    let mut compared = 0usize;
    for (name, scenario) in scenarios {
        let transport = ScriptedTransport::new(responses_from(scenario));
        let clock = FakeClock::default();
        let credentials = credentials();
        let publisher = Publisher::new(&transport, &clock, &credentials);

        let outcome: Result<(), PublishError> = match name.as_str() {
            "text_post" => publisher
                .publish(text_request("Hello from xPST & friends"))
                .await
                .map(|_| ()),
            "video_finished"
            | "video_in_progress_then_finished"
            | "video_error"
            | "video_expired"
            | "video_published_status"
            | "video_permalink_fallback"
            | "video_401"
            | "video_429" => publisher
                .publish(video_request("caption"))
                .await
                .map(|_| ()),
            "text_401" | "text_429" => publisher.publish(text_request("hello")).await.map(|_| ()),
            "text_empty" => publisher.publish(text_request("   ")).await.map(|_| ()),
            "text_too_long" => publisher
                .publish(text_request(&"a".repeat(501)))
                .await
                .map(|_| ()),
            "video_caption_too_long" => publisher
                .publish(video_request(&"a".repeat(501)))
                .await
                .map(|_| ()),
            "video_local_file" => publisher
                .publish(PublishRequest {
                    post: ThreadsPost::Video {
                        source: MediaSource::LocalFile("/tmp/clip.mp4".into()),
                        measurements: MediaMeasurements {
                            duration_s: None,
                            size_bytes: None,
                            width: None,
                            height: None,
                        },
                        text: "caption".to_string(),
                    },
                    posts_in_last_24h: 0,
                })
                .await
                .map(|_| ()),
            "delete" => {
                let report = publisher.delete("media-1").await;
                assert!(
                    report.outcome.is_deleted(),
                    "{name}: delete must be confirmed"
                );
                Ok(())
            }
            "health" => publisher.identity().await.map(|_| ()),
            other => panic!("scenario {other} has no Rust driver; add one rather than skipping it"),
        };

        let mut expected = python_calls(scenario);
        normalise_python(name, &mut expected);
        let actual = rust_calls(&transport.requests());
        assert_eq!(
            actual, expected,
            "scenario {name}: the Rust request sequence must match the Python capture"
        );
        compared += 1;

        // The refusal scenarios must make zero requests and carry the Python
        // error code; the auth/throttle scenarios must classify the same way.
        match name.as_str() {
            "text_empty" => {
                assert!(
                    matches!(&outcome, Err(PublishError::Refused(r)) if r.code == "THREADS_TEXT_EMPTY")
                );
                assert!(actual.is_empty());
            }
            "text_too_long" => {
                assert!(
                    matches!(&outcome, Err(PublishError::Refused(r)) if r.code == "THREADS_TEXT_TOO_LONG")
                );
                assert!(actual.is_empty());
            }
            "video_caption_too_long" => {
                assert!(
                    matches!(&outcome, Err(PublishError::Refused(r)) if r.code == "THREADS_CAPTION_TOO_LONG")
                );
                assert!(actual.is_empty());
            }
            "video_local_file" => {
                assert!(
                    matches!(&outcome, Err(PublishError::Refused(r)) if r.code == "THREADS_NEEDS_URL")
                );
                assert!(actual.is_empty());
            }
            "video_401" | "text_401" => {
                assert!(
                    matches!(&outcome, Err(PublishError::Response { outcome, .. }) if outcome.needs_human()),
                    "{name}: a 401 must be an auth refusal, got {outcome:?}"
                );
            }
            "video_429" | "text_429" => {
                assert!(
                    matches!(&outcome, Err(PublishError::Response { outcome, .. }) if outcome.is_transient()),
                    "{name}: a 429 must be a rate limit, got {outcome:?}"
                );
            }
            "video_error" => {
                assert!(
                    matches!(&outcome, Err(PublishError::ContainerFailed { detail }) if detail == "FAILED_DOWNLOADING_VIDEO"),
                    "{name}: Meta's error_message must survive, got {outcome:?}"
                );
            }
            "video_expired" => {
                assert!(matches!(
                    &outcome,
                    Err(PublishError::ContainerExpired { .. })
                ));
            }
            _ => {
                assert!(outcome.is_ok(), "{name}: expected success, got {outcome:?}");
            }
        }
    }
    assert_eq!(compared, 17, "every scenario must be compared");
}

#[test]
fn the_fixture_records_the_two_known_python_divergences() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let video = &fixture["video_finished"]["calls"][0]["params"];
    assert_eq!(
        video["caption"], "caption",
        "the Python video create still sends `caption`; if this changes, update the divergence note"
    );
    assert!(
        video.get("text").is_none(),
        "the Python video create does not send `text`; the Rust crate does"
    );
    let health = &fixture["health"]["calls"][0]["params"];
    assert_eq!(
        health["fields"], "id,username,threads_profile_picture_url,threads_biography",
        "the Python health check asks for the profile fields; the Rust identity contract asks for id,username"
    );
}
