//! Parity against the shipped Python `TikTokUploader` request shapes.
//!
//! The fixture `fixtures/tiktok_shapes.json` was captured by driving the real
//! `xpst.platforms.tiktok.TikTokUploader` (a throwaway script, not committed)
//! through a scripted `httpx.AsyncClient` and recording every request it sent:
//! method, URL, query parameters, headers, JSON body and upload length. This
//! test replays the same scenarios against the Rust publisher and asserts the
//! requests match.
//!
//! # Recorded divergences
//!
//! Eight outcomes differ from the Python reference on purpose, and each is
//! asserted here rather than hidden:
//!
//! * **A status still processing is `Unconfirmed`, not a one-shot `PENDING`.**
//!   The Python uploader fetches the status once and returns `PENDING` with
//!   `TIKTOK_PUBLISH_PENDING`; the Rust crate polls with a bounded backoff
//!   ladder and, when the budget runs out, reports
//!   [`PublishError::Unconfirmed`] carrying the `publish_id` so the caller
//!   reconciles instead of re-uploading. The first status fetch is the same
//!   request; the extra polls are the ladder.
//! * **An error envelope on HTTP 200 is a typed error.** Python reports
//!   `TIKTOK_INIT_ERROR: <message>`; the Rust crate classifies the envelope
//!   (`TIKTOK_API_ERROR`, `TIKTOK_POLICY_BLOCKED`, …) and keeps the platform
//!   message as the provider detail.
//! * **A 403 unaudited-client refusal is `TIKTOK_UNAUDITED_CLIENT`.** Python
//!   collapses it into `TIKTOK_HTTP_ERROR`; the Rust crate names the class so a
//!   surface can say "get the app audited or use an inbox draft".
//! * **An inbox draft is a typed `DraftReceipt`, not a failed `UploadResult`.**
//!   Python returns `success=False, outcome=PENDING, error="TIKTOK_DRAFT_PENDING:
//!   …"`; the Rust crate returns `Ok(DraftReceipt)` with the `publish_id` and
//!   the sentence "Draft delivered to TikTok — finish in the app". The requests
//!   are identical.
//! * **An unlisted visibility is refused before any request.** The Python
//!   uploader queries `creator_info/query` first and then refuses `unlisted`;
//!   the Rust crate refuses it at preflight, so zero requests are sent.
//! * **Identity and followers call `/v2/user/info/` and read `data.user`.**
//!   The Python `check_health`/`get_followers` call
//!   `https://open.tiktokapis.com/user/info/` (no `/v2`, not the Display API
//!   path) and read `data.open_id` / `data.follower_count` at the top level,
//!   which the Display API does not return (it nests them under `data.user`).
//!   The Rust crate calls the documented `/v2/user/info/` and reads
//!   `data.user`; the `fields` list and the `Authorization` header match.
//! * **A draft upload refusal is `TIKTOK_DRAFT_UPLOAD_ERROR`, not
//!   `TIKTOK_UPLOAD_ERROR`.** The Python reference names the draft route's
//!   upload failure `TIKTOK_DRAFT_UPLOAD_ERROR`; the Rust crate's
//!   `UploadRejected` carries the stage (`Stage::DraftUpload` for a draft,
//!   `Stage::Upload` for a Direct Post) and its `code()` returns the matching
//!   token. The captured `draft_upload` scenario succeeds, so this divergence
//!   is pinned by `publish::a_draft_upload_refusal_is_the_draft_upload_error_code`
//!   rather than by a fixture row.
//!
//! Everything else — the endpoint paths, the `post_info`/`source_info` bodies,
//! the `title` cut at 150 characters, the `privacy_level` chosen from
//! `creator_info/query`, the `Content-Range`/`Content-Length` upload headers,
//! the `draft=true&upload_mode=FILE_UPLOAD` query, the `fields` lists, the
//! `Authorization: Bearer` header — is compared exactly.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;
use xpst_provider_tiktok::{
    Clock, Credentials, HttpRequest, HttpResponse, MediaSource, Method, PublishError,
    PublishRequest, Publisher, Transport, TransportError,
};

const FIXTURE: &str = include_str!("fixtures/tiktok_shapes.json");
const TOKEN: &str = "tiktok-token-not-a-real-secret";
const SCENARIO_COUNT: usize = 24;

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
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        *self.now.lock().expect("now lock")
    }

    async fn sleep_ms(&self, millis: u64) {
        *self.now.lock().expect("now lock") += millis;
    }
}

fn credentials() -> Credentials {
    Credentials::new(TOKEN)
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
#[derive(Debug, Clone, PartialEq, Eq)]
struct Call {
    method: String,
    url: String,
    params: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    json: Option<Value>,
    content_length: Option<usize>,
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
            let headers = call["headers"]
                .as_object()
                .expect("headers object")
                .iter()
                .filter(|(name, _)| {
                    matches!(
                        name.as_str(),
                        "authorization" | "content-type" | "content-range" | "content-length"
                    )
                })
                .map(|(name, value)| {
                    (
                        name.clone(),
                        value.as_str().expect("header string").to_string(),
                    )
                })
                .collect();
            Call {
                method: call["method"].as_str().expect("method").to_string(),
                url: call["url"].as_str().expect("url").to_string(),
                params,
                headers,
                json: call.get("json").and_then(|value| {
                    if value.is_null() {
                        None
                    } else {
                        Some(value.clone())
                    }
                }),
                content_length: call
                    .get("content_length")
                    .and_then(Value::as_u64)
                    .map(|value| usize::try_from(value).expect("usize")),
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
                Method::PostJson => "post",
                Method::PutBytes => "put",
            }
            .to_string();
            let params = request.query.iter().cloned().collect();
            let headers = request
                .headers
                .iter()
                .filter(|(name, _)| {
                    matches!(
                        name.to_ascii_lowercase().as_str(),
                        "authorization" | "content-type" | "content-range" | "content-length"
                    )
                })
                .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                .collect();
            let json = if request.method == Method::PostJson && !request.body.is_empty() {
                serde_json::from_slice::<Value>(&request.body).ok()
            } else {
                None
            };
            let content_length = if request.method == Method::PutBytes {
                Some(request.body.len())
            } else {
                None
            };
            Call {
                method,
                url: request.url.clone(),
                params,
                headers,
                json,
                content_length,
            }
        })
        .collect()
}

fn work_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("xpst-tiktok-parity-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create work dir");
    dir
}

fn request(video: &Path, caption: &str, visibility: Option<&str>) -> PublishRequest {
    let mut request = PublishRequest::new(MediaSource::LocalFile(video.to_path_buf()), caption);
    if let Some(visibility) = visibility {
        request = request.with_visibility(visibility);
    }
    request
}

#[tokio::test]
async fn every_captured_python_scenario_matches_the_rust_request_shapes() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let scenarios = fixture.as_object().expect("fixture is an object");
    assert_eq!(
        scenarios.len(),
        SCENARIO_COUNT,
        "the fixture must carry every captured scenario; a missing row would make this loop vacuous"
    );

    let dir = work_dir();
    let video = dir.join("clip.mp4");
    std::fs::write(&video, vec![0u8; 1024]).expect("write clip");

    let mut compared = 0usize;
    for (name, scenario) in scenarios {
        let transport = ScriptedTransport::new(responses_from(scenario));
        let clock = FakeClock::default();
        let credentials = credentials();
        let publisher = Publisher::new(&transport, &clock, &credentials);

        let outcome: Result<(), PublishError> = match name.as_str() {
            "direct_post_public" => publisher
                .publish(request(&video, "hello tiktok", Some("public")))
                .await
                .map(|_| ()),
            "direct_post_private" => publisher
                .publish(request(&video, "hello tiktok", Some("private")))
                .await
                .map(|_| ()),
            "direct_post_private_not_offered" => publisher
                .publish(request(&video, "hello tiktok", Some("private")))
                .await
                .map(|_| ()),
            "direct_post_public_not_offered" => publisher
                .publish(request(&video, "hello tiktok", Some("public")))
                .await
                .map(|_| ()),
            "direct_post_unlisted_refused" => publisher
                .publish(request(&video, "hello tiktok", Some("unlisted")))
                .await
                .map(|_| ()),
            "direct_post_unaudited_403" => publisher
                .publish(request(&video, "hello tiktok", Some("public")))
                .await
                .map(|_| ()),
            "direct_post_default_downgrade"
            | "direct_post_default_public"
            | "direct_post_creator_info_fail_open"
            | "direct_post_status_processing"
            | "direct_post_status_fail"
            | "direct_post_status_success_no_id"
            | "direct_post_401"
            | "direct_post_429_header"
            | "direct_post_429_body_hint"
            | "direct_post_init_error_envelope"
            | "direct_post_unaudited_403_fail_open" => publisher
                .publish(request(&video, "hello tiktok", None))
                .await
                .map(|_| ()),
            "direct_post_caption_too_long" => publisher
                .publish(request(&video, &"a".repeat(2201), None))
                .await
                .map(|_| ()),
            "direct_post_title_truncated" => publisher
                .publish(request(&video, &"b".repeat(200), None))
                .await
                .map(|_| ()),
            "draft_upload" => publisher
                .upload_draft(request(&video, "hello tiktok", None))
                .await
                .map(|_| ()),
            "draft_refuses_visibility" => publisher
                .upload_draft(request(&video, "hello tiktok", Some("private")))
                .await
                .map(|_| ()),
            "health" => publisher.identity().await.map(|_| ()),
            "followers" => publisher.followers().await.map(|_| ()),
            "manifest" => Ok(()),
            other => panic!("scenario {other} has no Rust driver; add one rather than skipping it"),
        };

        let expected = python_calls(scenario);
        let actual = rust_calls(&transport.requests());
        if name == "direct_post_status_processing" {
            // Recorded divergence: the Python uploader fetches the status once
            // and returns PENDING; the Rust crate polls with a bounded ladder
            // until the budget runs out. The first status fetch is the same
            // request; the extra polls are the ladder.
            assert_eq!(
                expected.len(),
                4,
                "the Python capture fetches the status exactly once"
            );
            assert!(
                actual.len() > expected.len(),
                "the Rust crate must poll past the first status fetch"
            );
            assert_eq!(
                &actual[..expected.len()],
                expected.as_slice(),
                "scenario {name}: the first requests must match the Python capture"
            );
            assert!(
                actual[expected.len()..]
                    .iter()
                    .all(|call| call == &expected[3]),
                "scenario {name}: every extra poll must be the same status fetch"
            );
        } else if name == "direct_post_unlisted_refused" {
            // Recorded divergence: the Python uploader queries creator_info
            // before it checks whether the requested level maps to a TikTok
            // level; the Rust crate refuses `unlisted` at preflight, before any
            // request. Zero requests is the stronger guarantee.
            assert_eq!(
                expected.len(),
                1,
                "the Python capture sends the creator_info probe first"
            );
            assert!(
                expected[0].url.ends_with("/creator_info/query/"),
                "the Python capture's only request is the creator_info probe"
            );
            assert!(
                actual.is_empty(),
                "the Rust crate refuses unlisted before any request"
            );
        } else if name == "health" || name == "followers" {
            // Recorded divergence: the Python uploader calls
            // `https://open.tiktokapis.com/user/info/` (no `/v2`), which is not
            // the Display API path; the Rust crate calls the documented
            // `/v2/user/info/`. Everything else about the request matches.
            assert_eq!(expected.len(), 1);
            assert_eq!(
                expected[0].url, "https://open.tiktokapis.com/user/info/",
                "the Python capture omits the /v2 segment"
            );
            let mut normalised = actual.clone();
            assert_eq!(normalised.len(), 1);
            assert_eq!(
                normalised[0].url,
                "https://open.tiktokapis.com/v2/user/info/"
            );
            normalised[0].url = "https://open.tiktokapis.com/user/info/".to_string();
            assert_eq!(
                normalised, expected,
                "scenario {name}: everything but the /v2 segment must match the Python capture"
            );
        } else {
            assert_eq!(
                actual, expected,
                "scenario {name}: the Rust request sequence must match the Python capture"
            );
        }
        compared += 1;

        // The outcome must carry the Python connector's stable code, or the
        // recorded divergence.
        let python_error = scenario["outcome"]["error"].as_str().unwrap_or_default();
        let python_code = python_error.split(':').next().unwrap_or_default();
        match name.as_str() {
            "direct_post_status_processing" => {
                assert_eq!(python_code, "TIKTOK_PUBLISH_PENDING");
                assert!(
                    matches!(&outcome, Err(PublishError::Unconfirmed(_))),
                    "{name}: a still-processing publish is Unconfirmed here, got {outcome:?}"
                );
            }
            "direct_post_init_error_envelope" => {
                assert_eq!(python_code, "TIKTOK_INIT_ERROR");
                assert!(
                    matches!(&outcome, Err(PublishError::Response { outcome, .. }) if outcome.code() == "TIKTOK_POLICY_BLOCKED"),
                    "{name}: an error envelope on 200 is a typed error here, got {outcome:?}"
                );
            }
            "direct_post_unaudited_403_fail_open" => {
                assert_eq!(python_code, "TIKTOK_HTTP_ERROR");
                assert!(
                    matches!(&outcome, Err(PublishError::Response { outcome, .. }) if outcome.code() == "TIKTOK_UNAUDITED_CLIENT"),
                    "{name}: an unaudited-client refusal is its own class here, got {outcome:?}"
                );
            }
            "draft_upload" => {
                assert_eq!(python_code, "TIKTOK_DRAFT_PENDING");
                assert!(
                    outcome.is_ok(),
                    "{name}: a draft is a typed DraftReceipt here, got {outcome:?}"
                );
            }
            "health" => {
                assert!(
                    python_error.contains("No user data returned"),
                    "the Python check_health reads data.open_id at the top level: {python_error}"
                );
                assert!(
                    outcome.is_ok(),
                    "{name}: the Rust identity reads the documented data.user shape, got {outcome:?}"
                );
            }
            "followers" => {
                assert!(
                    outcome.is_ok(),
                    "{name}: the Rust followers reads the documented data.user shape, got {outcome:?}"
                );
            }
            "manifest" => {
                let result = &scenario["outcome"];
                assert_eq!(result["name"], "tiktok");
                assert_eq!(result["display_name"], "TikTok");
                assert_eq!(result["content"], serde_json::json!(["video"]));
                assert_eq!(result["max_caption_length"].as_u64(), Some(2200));
                assert_eq!(result["rate_limit_per_min"].as_u64(), Some(6));
                assert_eq!(result["provider"], "local");
                assert_eq!(result["publish_mode"], "auto");
            }
            _ => match python_code {
                "" => assert!(outcome.is_ok(), "{name}: expected success, got {outcome:?}"),
                code => {
                    let actual_code = outcome
                        .as_ref()
                        .err()
                        .map(PublishError::code)
                        .unwrap_or("TIKTOK_OK");
                    assert_eq!(
                        actual_code, code,
                        "{name}: the Rust outcome code must match the Python capture"
                    );
                }
            },
        }
    }
    assert_eq!(compared, SCENARIO_COUNT, "every scenario must be compared");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_fixture_records_the_python_shapes_the_divergences_refer_to() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    // The Python uploader sends one chunk equal to the whole file.
    let init = &fixture["direct_post_public"]["calls"][1]["json"];
    assert_eq!(init["source_info"]["chunk_size"], 1024);
    assert_eq!(init["source_info"]["total_chunk_count"], 1);
    assert_eq!(init["post_info"]["privacy_level"], "PUBLIC_TO_EVERYONE");
    assert_eq!(init["post_info"]["title"], "hello tiktok");
    // The title is cut at 150 characters.
    let title = fixture["direct_post_title_truncated"]["calls"][1]["json"]["post_info"]["title"]
        .as_str()
        .expect("title");
    assert_eq!(title.chars().count(), 150);
    // The draft upload carries the draft query and no post_info.
    let draft = &fixture["draft_upload"]["calls"][0];
    assert_eq!(draft["params"]["draft"], "true");
    assert_eq!(draft["params"]["upload_mode"], "FILE_UPLOAD");
    assert!(draft["json"].get("post_info").is_none());
    // The upload carries Content-Range and Content-Length.
    let upload = &fixture["direct_post_public"]["calls"][2];
    assert_eq!(upload["headers"]["content-range"], "bytes 0-1023/1024");
    assert_eq!(upload["headers"]["content-length"], "1024");
    // The Python check_health reads data.open_id at the top level, which the
    // Display API does not return.
    assert!(fixture["health"]["outcome"]["error"]
        .as_str()
        .expect("error")
        .contains("No user data returned"));
    // The Python get_followers reads data.follower_count at the top level too.
    assert!(fixture["followers"]["outcome"]["error"].is_null());
}
