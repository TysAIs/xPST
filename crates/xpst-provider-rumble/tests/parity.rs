//! Parity against the shipped Python `RumbleUploader` and `HttpRumbleTransport`.
//!
//! The fixture `fixtures/rumble_shapes.json` was captured by driving the real
//! `xpst.platforms.rumble` module (a throwaway script, not committed) and
//! recording what it did: the transport calls it made, the outcome it returned,
//! the handoff files it wrote, the manifest and health documents, the delete
//! report, the visibility rows and the caption split. This test replays the
//! same scenarios against the Rust crate and asserts they match.
//!
//! # Recorded divergences
//!
//! Three outcomes differ from the Python reference on purpose, and each is
//! asserted here rather than hidden:
//!
//! * **A non-2xx partner answer is `RUMBLE_UPLOAD_ERROR: HTTP <status> from
//!   <url>`.** Python lets `httpx` raise and reports `httpx`'s own sentence
//!   (`Client error '403' for url '…'`); the code and the retryable flag are
//!   the same.
//! * **An export failure carries the OS error in Rust's spelling.** Python
//!   writes `[Errno 20] Not a directory: '<path>'`; this crate writes the
//!   `std::io::Error` text (`Not a directory (os error 20)`). The code, the
//!   directory and the retryable flag are the same.
//! * **A missing or empty file is a coded refusal, not an exception.** The
//!   fixture does not carry those rows because Python raises; they are pinned
//!   by `tests/publish.rs` instead.
//!
//! Everything else — the multipart fields and file part, the bearer header, the
//! id/url mapping and the `https://rumble.com/v{id}.html` fallback, the
//! `RUMBLE_UPLOAD_UNVERIFIED` sentence with Python's `repr()` of the payload,
//! the handoff sidecar and record bytes, the manifest, health, delete and
//! visibility documents — is compared exactly.

#[cfg(feature = "live-http")]
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;
use xpst_provider::contract::DeleteOutcome;
use xpst_provider_rumble::{
    declaration, manifest, provider_capabilities, split_caption, visibility_advisory,
    visibility_plan_entry, visibility_receipt_entry, visibility_refusal, visibility_support,
    HttpRequest, HttpResponse, MediaSource, Mode, PublishOutcome, PublishRequest, Publisher,
    RumbleConfig, Transport, TransportError,
};

const FIXTURE: &str = include_str!("fixtures/rumble_shapes.json");
const UPLOADER_SCENARIOS: usize = 20;
#[cfg(feature = "live-http")]
const HTTP_SCENARIOS: usize = 3;
const VISIBILITY_ROWS: usize = 7;
const CAPTION_ROWS: usize = 13;
const PATH_ROWS: usize = 9;
const REPR_ROWS: usize = 23;
const API_KEY: &str = "partner-key-not-a-real-secret";
const API_URL: &str = "https://rumble.com/-/api/v1/media";
const UPLOAD_PAGE: &str = "https://rumble.com/upload.php";
const PLACEHOLDER: &str = "<HANDOFF>";

struct RecordingTransport {
    response: Mutex<Option<Result<HttpResponse, TransportError>>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl RecordingTransport {
    fn answering(response: Result<HttpResponse, TransportError>) -> Self {
        Self {
            response: Mutex::new(Some(response)),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl Transport for RecordingTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        self.response
            .lock()
            .expect("response lock")
            .take()
            .unwrap_or_else(|| Err(TransportError::post_send("no response scripted")))
    }
}

fn work_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "xpst-rumble-parity-{}-{}",
        std::process::id(),
        name
    ));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).ok();
    }
    std::fs::create_dir_all(&dir).expect("create work dir");
    dir
}

fn config_for(root: &Path, api_key: &str, handoff_mode: &str) -> RumbleConfig {
    let handoff = match handoff_mode {
        "source_dir" => root.to_path_buf(),
        "blocker" => {
            let blocker = root.join("blocker");
            std::fs::write(&blocker, "not a directory").expect("write blocker");
            blocker.join("handoff")
        }
        _ => root.join("handoff"),
    };
    RumbleConfig::from_fields(api_key, API_URL, handoff.display().to_string(), UPLOAD_PAGE)
}

fn substitute(value: &Value, root: &Path) -> Value {
    let root_text = root.display().to_string();
    match value {
        Value::String(text) => Value::String(text.replace(PLACEHOLDER, &root_text)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| substitute(item, root)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), substitute(item, root)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn outcome_value(outcome: &PublishOutcome, root: &Path) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("success".to_string(), Value::Bool(outcome.success));
    map.insert(
        "post_id".to_string(),
        outcome.post_id.clone().map_or(Value::Null, Value::String),
    );
    map.insert(
        "post_url".to_string(),
        outcome.post_url.clone().map_or(Value::Null, Value::String),
    );
    map.insert(
        "error".to_string(),
        outcome.error.clone().map_or(Value::Null, Value::String),
    );
    map.insert(
        "retryable".to_string(),
        outcome.retryable.map_or(Value::Null, Value::Bool),
    );
    map.insert("metadata".to_string(), outcome.metadata.clone());
    substitute(&Value::Object(map), root)
}

fn transport_call_value(request: &HttpRequest) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(
        "video_name".to_string(),
        Value::String(
            request
                .file
                .as_ref()
                .map(|file| file.file_name.clone())
                .unwrap_or_default(),
        ),
    );
    map.insert(
        "title".to_string(),
        Value::String(request.form_value("title").unwrap_or_default().to_string()),
    );
    map.insert(
        "description".to_string(),
        Value::String(
            request
                .form_value("description")
                .unwrap_or_default()
                .to_string(),
        ),
    );
    map.insert("api_url".to_string(), Value::String(request.url.clone()));
    map.insert(
        "api_key".to_string(),
        Value::String(
            request
                .header("Authorization")
                .unwrap_or_default()
                .trim_start_matches("Bearer ")
                .to_string(),
        ),
    );
    map.insert(
        "visibility".to_string(),
        Value::String(
            request
                .form_value("visibility")
                .unwrap_or_default()
                .to_string(),
        ),
    );
    Value::Object(map)
}

#[tokio::test]
async fn every_captured_uploader_scenario_matches_the_rust_publisher() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let scenarios = fixture["uploader"].as_object().expect("uploader object");
    assert_eq!(
        scenarios.len(),
        UPLOADER_SCENARIOS,
        "the fixture must carry every captured scenario; a missing row would make this loop vacuous"
    );

    let mut compared = 0usize;
    for (name, scenario) in scenarios {
        let root = work_dir(name);
        let video_name = scenario["video_name"].as_str().expect("video_name");
        let video_bytes = scenario["video_bytes"].as_str().expect("video_bytes");
        let video = root.join(video_name);
        std::fs::write(&video, video_bytes.as_bytes()).expect("write video");

        let api_key = scenario["api_key"].as_str().expect("api_key");
        let handoff_mode = scenario["handoff_mode"].as_str().unwrap_or("default");
        let config = config_for(&root, api_key, handoff_mode);
        let transport = match scenario["error"].as_str() {
            Some(error) => RecordingTransport::answering(Err(TransportError::post_send(error))),
            None => {
                let payload = scenario["payload"].clone();
                let body = if payload.is_null() {
                    "{}".to_string()
                } else {
                    serde_json::to_string(&payload).expect("payload serialises")
                };
                RecordingTransport::answering(Ok(HttpResponse::new(200, Vec::new(), body)))
            }
        };
        let publisher = Publisher::new(&transport, config);
        let mut request = PublishRequest::new(
            MediaSource::LocalFile(video.clone()),
            scenario["caption"].as_str().expect("caption"),
        );
        if let Some(visibility) = scenario["visibility"].as_str() {
            request = request.with_visibility(visibility);
        }
        let outcome = publisher
            .publish(request)
            .await
            .unwrap_or_else(|refusal| panic!("scenario {name}: refused locally: {refusal}"));

        // The transport calls: the Python capture records one call per API
        // attempt; the handoff path makes none.
        let expected_calls = scenario["transport_calls"].as_array().expect("calls");
        let actual_calls: Vec<Value> = transport
            .requests()
            .iter()
            .map(transport_call_value)
            .collect();
        assert_eq!(
            actual_calls.len(),
            expected_calls.len(),
            "scenario {name}: transport call count"
        );
        for (index, (actual, expected)) in actual_calls.iter().zip(expected_calls).enumerate() {
            assert_eq!(
                actual, expected,
                "scenario {name}: transport call {index} must match the Python capture"
            );
        }

        // The outcome, with the handoff root substituted.
        let expected_outcome = substitute(&scenario["outcome"], &root);
        let actual_outcome = outcome_value(&outcome, &root);
        if name == "handoff_export_failure" {
            // Recorded divergence: the OS error text is Rust's spelling.
            let expected_error = expected_outcome["error"].as_str().expect("error");
            let actual_error = actual_outcome["error"].as_str().expect("error");
            let prefix = format!(
                "RUMBLE_MANUAL_HANDOFF: could not export the rendition to {}: ",
                root.join("blocker").join("handoff").display()
            );
            assert!(
                expected_error.starts_with(&prefix),
                "the Python capture must carry the same prefix: {expected_error}"
            );
            assert!(
                actual_error.starts_with(&prefix),
                "scenario {name}: {actual_error}"
            );
            assert!(
                actual_error.contains("Not a directory") && actual_error.contains("os error 20"),
                "scenario {name}: the Rust OS error must name the cause: {actual_error}"
            );
            assert_eq!(actual_outcome["success"], expected_outcome["success"]);
            assert_eq!(actual_outcome["retryable"], expected_outcome["retryable"]);
            assert_eq!(actual_outcome["metadata"], expected_outcome["metadata"]);
        } else {
            assert_eq!(
                actual_outcome, expected_outcome,
                "scenario {name}: the outcome must match the Python capture"
            );
        }

        // The handoff files, byte for byte.
        if let Some(expected_files) = scenario.get("handoff_files") {
            let record = outcome
                .handoff()
                .unwrap_or_else(|| panic!("scenario {name}: a handoff must carry its record"));
            let exported = PathBuf::from(record["video"].as_str().expect("video"));
            let sidecar = PathBuf::from(record["caption_file"].as_str().expect("caption_file"));
            let record_path = exported.parent().expect("parent").join(format!(
                "{}.handoff.json",
                exported.file_stem().expect("stem").to_string_lossy()
            ));
            let exported_bytes = std::fs::read_to_string(&exported).expect("exported readable");
            let sidecar_bytes = std::fs::read_to_string(&sidecar).expect("sidecar readable");
            let record_bytes = std::fs::read_to_string(&record_path).expect("record readable");
            let root_text = root.display().to_string();
            assert_eq!(
                exported_bytes,
                expected_files["exported_bytes"].as_str().expect("exported"),
                "scenario {name}: exported rendition bytes"
            );
            assert_eq!(
                sidecar_bytes.replace(&root_text, PLACEHOLDER),
                expected_files["sidecar_bytes"].as_str().expect("sidecar"),
                "scenario {name}: caption sidecar bytes"
            );
            assert_eq!(
                record_bytes.replace(&root_text, PLACEHOLDER),
                expected_files["record_bytes"].as_str().expect("record"),
                "scenario {name}: handoff record bytes"
            );
        }
        compared += 1;
        std::fs::remove_dir_all(&root).ok();
    }
    assert_eq!(
        compared, UPLOADER_SCENARIOS,
        "every scenario must be compared"
    );
}

/// One binary part of a multipart body: `(field, filename, content_type, bytes)`.
#[cfg(feature = "live-http")]
type MultipartPart = (String, String, String, Vec<u8>);

/// Parse a `multipart/form-data` body into its text fields and file part.
#[cfg(feature = "live-http")]
fn parse_multipart(
    body: &[u8],
    boundary: &str,
) -> (BTreeMap<String, String>, Option<MultipartPart>) {
    let text = String::from_utf8_lossy(body).into_owned();
    let delimiter = format!("--{boundary}");
    let mut fields = BTreeMap::new();
    let mut file = None;
    for part in text.split(&delimiter).skip(1) {
        let part = part.strip_prefix("\r\n").unwrap_or(part);
        if part.starts_with("--") {
            continue;
        }
        let Some((headers, content)) = part.split_once("\r\n\r\n") else {
            continue;
        };
        let content = content.strip_suffix("\r\n").unwrap_or(content);
        let disposition = headers
            .lines()
            .find(|line| {
                line.to_ascii_lowercase()
                    .starts_with("content-disposition:")
            })
            .unwrap_or_default();
        let name = disposition
            .split("name=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_default()
            .to_string();
        if let Some(filename) = disposition
            .split("filename=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
        {
            let content_type = headers
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("content-type:"))
                .and_then(|line| line.split_once(':'))
                .map(|(_, value)| value.trim().to_string())
                .unwrap_or_default();
            file = Some((
                name,
                filename.to_string(),
                content_type,
                content.as_bytes().to_vec(),
            ));
        } else {
            fields.insert(name, content.to_string());
        }
    }
    (fields, file)
}

#[cfg(feature = "live-http")]
#[tokio::test]
async fn every_captured_http_transport_scenario_matches_the_live_mapping() {
    use xpst_provider::http::fake::{reply, RecordingAdapter};
    use xpst_provider::http::HttpMethod;
    use xpst_provider_rumble::HttpTransport;

    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let scenarios = fixture["http_transport"]
        .as_object()
        .expect("http_transport object");
    assert_eq!(
        scenarios.len(),
        HTTP_SCENARIOS,
        "the fixture must carry every captured HTTP scenario"
    );

    let mut compared = 0usize;
    for (name, scenario) in scenarios {
        let root = work_dir(&format!("http-{name}"));
        let video = root.join("episode.mp4");
        std::fs::write(&video, b"rendition bytes").expect("write video");
        let status = u16::try_from(scenario["status"].as_u64().expect("status")).expect("u16");
        let body = scenario["body"].as_str().expect("body").as_bytes().to_vec();
        let adapter = RecordingAdapter::scripted(vec![Ok(reply(status, body))]);
        let transport = HttpTransport::new(adapter);
        let config = RumbleConfig::from_fields(
            API_KEY,
            API_URL,
            root.join("handoff").display().to_string(),
            UPLOAD_PAGE,
        );
        let publisher = Publisher::new(&transport, config);
        let outcome = publisher
            .publish(PublishRequest::new(
                MediaSource::LocalFile(video),
                "Episode title\nbody copy",
            ))
            .await
            .expect("the scripted answer is not a local refusal");

        // The request the live mapping put on the wire. The capture recorded
        // the direct transport call first and the uploader's call second; the
        // uploader's call is the one this test drives.
        let sent = transport.adapter().requests();
        let expected_calls = scenario["calls"].as_array().expect("calls");
        assert_eq!(sent.len(), 1, "scenario {name}: one uploader request");
        let expected_call = expected_calls.last().expect("a captured call");
        assert_eq!(sent[0].method, HttpMethod::Post);
        assert_eq!(sent[0].url, expected_call["url"].as_str().expect("url"));
        assert_eq!(
            sent[0].header("authorization"),
            expected_call["headers"]["Authorization"].as_str()
        );
        let content_type = sent[0].header("content-type").expect("a content type");
        let boundary = content_type
            .split("boundary=")
            .nth(1)
            .unwrap_or_else(|| panic!("scenario {name}: no boundary in {content_type}"));
        let (fields, file) = parse_multipart(&sent[0].body, boundary);
        let expected_data = expected_call["data"].as_object().expect("data");
        assert_eq!(
            fields.len(),
            expected_data.len(),
            "scenario {name}: field count"
        );
        for (key, value) in expected_data {
            assert_eq!(
                fields.get(key).map(String::as_str),
                value.as_str(),
                "scenario {name}: field {key}"
            );
        }
        let expected_file = &expected_call["files"]["video"];
        let (field, filename, file_type, bytes) = file.expect("a file part");
        assert_eq!(field, "video");
        assert_eq!(
            filename,
            expected_file["filename"].as_str().expect("filename")
        );
        assert_eq!(
            file_type,
            expected_file["content_type"]
                .as_str()
                .expect("content_type")
        );
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            expected_file["bytes"].as_str().expect("bytes")
        );

        // The outcome the uploader reported for that answer.
        let expected_outcome = substitute(&scenario["uploader_outcome"], &root);
        let actual_outcome = outcome_value(&outcome, &root);
        if name == "http_transport_http_error" {
            // Recorded divergence: the sentence is this crate's own; the code
            // and the retryable flag are the Python capture's.
            assert_eq!(outcome.code(), Some("RUMBLE_UPLOAD_ERROR"));
            assert_eq!(outcome.retryable, Some(true));
            assert!(!outcome.success);
            assert_eq!(actual_outcome["metadata"], expected_outcome["metadata"]);
            assert!(
                outcome
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .contains("HTTP 403"),
                "{:?}",
                outcome.error
            );
        } else {
            assert_eq!(
                actual_outcome, expected_outcome,
                "scenario {name}: the outcome must match the Python capture"
            );
        }
        compared += 1;
        std::fs::remove_dir_all(&root).ok();
    }
    assert_eq!(
        compared, HTTP_SCENARIOS,
        "every HTTP scenario must be compared"
    );
}

#[test]
fn the_contract_documents_match_the_python_capture() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let contract = &fixture["contract"];
    let root = work_dir("contract");
    let no_key = RumbleConfig::from_fields(
        "",
        API_URL,
        root.join("handoff").display().to_string(),
        UPLOAD_PAGE,
    );
    let with_key = RumbleConfig::from_fields(
        API_KEY,
        API_URL,
        root.join("handoff").display().to_string(),
        UPLOAD_PAGE,
    );
    let transport = RecordingTransport::answering(Ok(HttpResponse::new(200, Vec::new(), "{}")));

    for (label, config) in [
        ("manifest_no_key", &no_key),
        ("manifest_with_key", &with_key),
    ] {
        let manifest = manifest(config);
        let expected = &contract[label];
        assert_eq!(manifest.name, expected["name"].as_str().expect("name"));
        assert_eq!(
            manifest.display_name,
            expected["display_name"].as_str().expect("display_name")
        );
        assert_eq!(
            manifest.roles,
            expected["roles"]
                .as_array()
                .expect("roles")
                .iter()
                .map(|role| role.as_str().expect("role"))
                .collect::<Vec<_>>()
                .as_slice()
        );
        assert_eq!(
            manifest.capabilities,
            expected["capabilities"]
                .as_array()
                .expect("capabilities")
                .iter()
                .map(|capability| capability.as_str().expect("capability"))
                .collect::<Vec<_>>()
                .as_slice()
        );
        assert_eq!(
            manifest.auth_mode,
            expected["auth_mode"].as_str().expect("auth_mode")
        );
        assert_eq!(
            manifest.is_official_api,
            expected["is_official_api"].as_bool().expect("official")
        );
        assert_eq!(
            manifest.docs_url,
            expected["docs_url"].as_str().expect("docs_url")
        );
        assert_eq!(manifest.notes, expected["notes"].as_str().expect("notes"));
        assert_eq!(
            manifest.content,
            expected["extra"]["content"]
                .as_array()
                .expect("content")
                .iter()
                .map(|item| item.as_str().expect("item"))
                .collect::<Vec<_>>()
                .as_slice()
        );
        assert_eq!(
            manifest.integration,
            expected["extra"]["integration"]
                .as_str()
                .expect("integration")
        );
        assert_eq!(
            manifest.verified_live,
            expected["extra"]["verified_live"]
                .as_bool()
                .expect("verified_live")
        );
        assert_eq!(
            manifest.mode.as_str(),
            expected["extra"]["mode"].as_str().expect("mode")
        );
        assert_eq!(
            manifest.manual_handoff,
            expected["extra"]["manual_handoff"]
                .as_bool()
                .expect("handoff")
        );
        assert_eq!(
            manifest.upload_page_url,
            expected["extra"]["upload_page_url"]
                .as_str()
                .expect("upload_page_url")
        );
    }

    for (label, config) in [("health_no_key", &no_key), ("health_with_key", &with_key)] {
        let publisher = Publisher::new(&transport, config.clone());
        let health = publisher.health();
        let expected = &contract[label];
        assert_eq!(
            health.platform,
            expected["platform"].as_str().expect("platform")
        );
        assert_eq!(
            health.authenticated,
            expected["authenticated"].as_bool().expect("authenticated")
        );
        assert_eq!(
            health.session_valid,
            expected["session_valid"].as_bool().expect("session_valid")
        );
        assert_eq!(
            health.error,
            expected["error"].as_str().map(ToString::to_string)
        );
        assert_eq!(
            health.details.to_value(),
            substitute(&expected["details"], &root),
            "{label}: health details"
        );
    }

    let publisher = Publisher::new(&transport, no_key.clone());
    let delete = publisher.delete("abc123");
    assert_eq!(delete.outcome, DeleteOutcome::Pending);
    assert_eq!(
        delete.outcome.as_str(),
        contract["delete"]["outcome"].as_str().expect("outcome")
    );
    assert_eq!(
        delete.post_id,
        contract["delete"]["post_id"].as_str().expect("post_id")
    );
    assert_eq!(
        delete.detail.as_deref(),
        contract["delete"]["detail"].as_str()
    );
    assert_eq!(
        xpst_provider_rumble::RUMBLE_HANDOFF_CODE,
        contract["codes"]["handoff"].as_str().expect("handoff")
    );
    assert_eq!(
        xpst_provider_rumble::RUMBLE_UPLOAD_CODE,
        contract["codes"]["upload"].as_str().expect("upload")
    );
    assert_eq!(
        xpst_provider_rumble::RUMBLE_UPLOAD_UNVERIFIED_CODE,
        contract["codes"]["unverified"]
            .as_str()
            .expect("unverified")
    );
    assert_eq!(no_key.mode(), Mode::ManualHandoff);
    assert_eq!(with_key.mode(), Mode::Api);
    assert_eq!(
        no_key.mode().as_str(),
        contract["defaults"]["mode_no_key"].as_str().expect("mode")
    );
    assert_eq!(
        with_key.mode().as_str(),
        contract["defaults"]["mode_with_key"]
            .as_str()
            .expect("mode")
    );
    assert_eq!(
        no_key.upload_page_url,
        contract["defaults"]["upload_page_url"]
            .as_str()
            .expect("upload_page_url")
    );
    assert_eq!(
        xpst_provider_rumble::DEFAULT_API_URL,
        contract["defaults"]["api_url"].as_str().expect("api_url")
    );
    assert_eq!(
        xpst_provider_rumble::DEFAULT_HANDOFF_DIR,
        contract["defaults"]["manual_handoff_dir_raw"]
            .as_str()
            .expect("raw dir")
    );
    assert_eq!(
        no_key.manual_handoff_dir,
        contract["defaults"]["manual_handoff_dir"]
            .as_str()
            .expect("dir")
            .replace(PLACEHOLDER, &root.display().to_string())
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn every_captured_visibility_row_matches_the_rust_registry() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let rows = fixture["visibility"]
        .as_object()
        .expect("visibility object");
    assert_eq!(rows.len(), VISIBILITY_ROWS, "every captured visibility row");
    let mut compared = 0usize;
    for (key, row) in rows {
        let requested = row["requested"].as_str();
        let support = visibility_support().expect("the shared registry has a rumble row");
        let expected_support = &row["support"];
        assert_eq!(
            support.platform,
            expected_support["platform"].as_str().expect("platform")
        );
        assert_eq!(
            support.route,
            expected_support["route"].as_str().expect("route")
        );
        assert_eq!(
            support.default_level,
            expected_support["default_level"].as_str()
        );
        assert_eq!(
            support.policy.as_str(),
            expected_support["policy"].as_str().expect("policy")
        );
        assert_eq!(
            support.note,
            expected_support["note"].as_str().expect("note")
        );
        assert_eq!(
            support.levels.len(),
            expected_support["levels"]
                .as_object()
                .expect("levels")
                .len()
        );
        for (level, native) in expected_support["levels"].as_object().expect("levels") {
            assert_eq!(
                support.level_for(Some(level)),
                native.as_str(),
                "{key}: level {level}"
            );
        }
        assert_eq!(
            visibility_refusal(requested).as_deref(),
            row["refusal"].as_str(),
            "{key}: refusal"
        );
        assert_eq!(
            visibility_advisory(requested).as_deref(),
            row["advisory"].as_str(),
            "{key}: advisory"
        );
        match visibility_plan_entry(requested) {
            None => assert!(
                row["plan_entry"].is_null(),
                "{key}: plan_entry must be null"
            ),
            Some(plan) => {
                let expected = &row["plan_entry"];
                assert_eq!(
                    plan.requested,
                    expected["requested"].as_str().expect("requested")
                );
                assert_eq!(plan.level.as_deref(), expected["level"].as_str());
                assert_eq!(
                    plan.honoured,
                    expected["honoured"].as_bool().expect("honoured")
                );
                assert_eq!(plan.route, expected["route"].as_str().expect("route"));
                assert_eq!(
                    plan.enforced,
                    expected["enforced"].as_str().expect("enforced")
                );
                assert_eq!(plan.note.as_deref(), expected["note"].as_str());
            }
        }
        for (label, level) in [("receipt_public", Some("public")), ("receipt_none", None)] {
            let receipt = visibility_receipt_entry(requested, level);
            let expected = &row[label];
            assert_eq!(
                receipt.requested.as_deref(),
                expected["requested"].as_str(),
                "{key}: {label}"
            );
            assert_eq!(
                receipt.level.as_deref(),
                expected["level"].as_str(),
                "{key}: {label}"
            );
            assert_eq!(
                receipt.honoured,
                expected["honoured"].as_bool().expect("honoured"),
                "{key}: {label}"
            );
            assert_eq!(
                receipt.route,
                expected["route"].as_str().expect("route"),
                "{key}: {label}"
            );
            assert_eq!(
                receipt.source,
                expected["source"].as_str().expect("source"),
                "{key}: {label}"
            );
        }
        compared += 1;
    }
    assert_eq!(
        compared, VISIBILITY_ROWS,
        "every visibility row must be compared"
    );
}

#[test]
fn every_captured_caption_split_row_matches_the_rust_split() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let rows = fixture["caption_split"]
        .as_array()
        .expect("caption_split array");
    assert_eq!(rows.len(), CAPTION_ROWS, "every captured caption row");
    for row in rows {
        let caption = row["caption"].as_str().expect("caption");
        let (title, description) = split_caption(caption);
        assert_eq!(
            title,
            row["title"].as_str().expect("title"),
            "caption {caption:?}"
        );
        assert_eq!(
            description,
            row["description"].as_str().expect("description"),
            "caption {caption:?}"
        );
    }
}

#[test]
fn every_captured_path_row_matches_the_rust_suffix_rules() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let rows = fixture["paths"].as_array().expect("paths array");
    assert_eq!(rows.len(), PATH_ROWS, "every captured path row");
    for row in rows {
        let name = row["name"].as_str().expect("name");
        assert_eq!(
            xpst_provider_rumble::publish::python_with_suffix_md(name),
            row["md"].as_str().expect("md"),
            "name {name:?}"
        );
        assert_eq!(
            xpst_provider_rumble::publish::python_stem(name),
            row["stem"].as_str().expect("stem"),
            "name {name:?}"
        );
    }
}

#[test]
fn every_captured_repr_row_matches_the_rust_python_repr() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let rows = fixture["repr_cases"].as_array().expect("repr_cases array");
    assert_eq!(rows.len(), REPR_ROWS, "every captured repr row");
    for row in rows {
        let value: Value =
            serde_json::from_str(row["value_json"].as_str().expect("value_json")).expect("json");
        assert_eq!(
            xpst_provider_rumble::pyrepr::repr(&value),
            row["repr"].as_str().expect("repr"),
            "value {value}"
        );
        assert_eq!(
            xpst_provider_rumble::pyrepr::str_value(&value),
            row["str"].as_str().expect("str"),
            "value {value}"
        );
    }
}

#[test]
fn the_capability_declaration_is_consistent_with_the_contract() {
    let declaration = declaration();
    let capabilities = provider_capabilities();
    assert_eq!(capabilities.platform, xpst_provider::PlatformId::Rumble);
    assert_eq!(capabilities.access_class, declaration.handoff_access_class);
    assert!(!capabilities.supports_delete);
    assert!(!capabilities.supports_readback);
    assert_eq!(capabilities.modalities.len(), 1);
    assert_eq!(
        capabilities.modalities[0].max_bytes,
        declaration.max_video_bytes
    );
    assert_eq!(
        capabilities.modalities[0].max_duration_seconds,
        declaration.max_video_duration_seconds
    );
}
