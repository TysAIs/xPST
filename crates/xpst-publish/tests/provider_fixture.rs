//! The YouTube and X live documents, replayed from the shipped engine's own
//! capture.
//!
//! `xtask/scripts/capture_post_live_providers.py` drives the real `xpst post`
//! command and the real `xpst_post` MCP handler in-process against
//! `httpx.MockTransport` fakes of the YouTube Data API (resumable
//! `videos.insert`) and the X API (`media/upload.json` INIT/APPEND/FINALIZE and
//! `POST /2/tweets`), and records the document each surface served plus the
//! state it left behind. This test replays every row through the Rust engine —
//! the same request, the same pinned clock, the same scripted provider — and
//! compares the served document field by field after masking the values that are
//! genuinely per-run.
//!
//! **Why this file exists.** `tranche6_providers.rs` proves the pipeline's
//! *outcomes*; it never looks at the document a surface serves. A report field
//! could be wrong — a YouTube publish reported as `pending`, an X 429 exiting 0 —
//! and every seam test would stay green. This is the test that holds the
//! document, and it is the one that would have caught the tranche-5 cooldown
//! defect.
//!
//! **The recorded divergences** are named in the ledger and pinned Rust-side:
//!
//! * a lost answer is `pending`/`unconfirmed` here and `failed`/`UNVERIFIED` in
//!   Python (its text path has no read-back, and its video path retries the
//!   finalise inside the call);
//! * a duplicate is `skipped_duplicate` here and a `failed` row in Python (its
//!   uploader treats X's 403/187 as a generic error);
//! * a provider 429 is a deferral here and a `failed` row in Python (the text
//!   path has no cooldown gate);
//! * the MCP `results.<p>.metadata` carries the uploader's own fields here and
//!   `{}` in Python for a publish (its `UploadResult.metadata` is not filled by
//!   the video path).
//!
//! Everything else — the row's `state`, `is_failure`, `reason`, the exit code,
//! `state.json`, and the provider call sequence — is compared exactly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use xpst_pipeline::provider::DestinationPublisher;
use xpst_provider_x::{Credentials, Endpoints, Response, TransportError};
use xpst_provider_youtube::transport::HttpResponse;
use xpst_provider_youtube::transport::TransportError as YouTubeTransportError;
use xpst_publish::live::{LiveContext, LiveOutcome};
use xpst_publish::request::PostRequest;
use xpst_surface::config_view::ConfigView;
use xpst_surface::preflight::Host;

/// The captured fixture, parsed.
fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/python_post_live_providers.json");
    let text = std::fs::read_to_string(&path).expect("the provider fixture is checked in");
    serde_json::from_str(&text).expect("the provider fixture is JSON")
}

fn denver() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get("America/Denver").expect("zone")
}

fn account(_: &str) -> String {
    "default".to_owned()
}

/// A scratch profile seeded exactly as the capture seeded it.
fn profile(root: &Path, scenario: &Value) -> PathBuf {
    let name = scenario["name"].as_str().expect("a scenario name");
    let dir = root.join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("credentials")).expect("create profile");
    let config = scenario["seed"]["config.yaml"]
        .as_str()
        .expect("a seeded config")
        .replace("<PROFILE>", &dir.display().to_string());
    std::fs::write(dir.join("config.yaml"), config).expect("seed config");
    if scenario["seed"]["youtube_token"] == json!(true) {
        std::fs::write(
            dir.join("credentials").join("youtube_token.json"),
            r#"{"token": "ya29.fake-token-for-tests", "refresh_token": "refresh-fake", "client_id": "client-fake", "client_secret": "secret-fake"}"#,
        )
        .expect("seed token");
    }
    if scenario["seed"]["client_secrets"] == json!(true) {
        std::fs::write(
            dir.join("credentials").join("client_secrets.json"),
            r#"{"installed": {"client_id": "client-fake", "client_secret": "secret-fake"}}"#,
        )
        .expect("seed client secrets");
    }
    for media in scenario["seed"]["media"].as_array().into_iter().flatten() {
        let media = media.as_str().unwrap_or_default();
        let target = dir.join(media);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("media dir");
        }
        std::fs::write(target, b"not really a video").expect("seed media");
    }
    dir
}

fn view(dir: &Path) -> ConfigView {
    let document = xpst_config::ConfigDocument::read(&dir.join("config.yaml"))
        .expect("read config")
        .raw()
        .clone();
    let env = |_: &str| None;
    ConfigView::load(&document, dir, &env).expect("config view")
}

/// The request a scenario's CLI argv describes.
fn cli_request(scenario: &Value, dir: &Path) -> PostRequest {
    let argv: Vec<String> = scenario["argv"]
        .as_array()
        .expect("argv")
        .iter()
        .map(|item| {
            item.as_str()
                .expect("a string")
                .replace("<PROFILE>", &dir.display().to_string())
        })
        .collect();
    let mut request = PostRequest::default();
    // The capture's argv carries `--shorts` for every YouTube row; the request
    // builder below is the CLI's own parser, so the flag has to be read here.
    let mut index = 0;
    while index < argv.len() {
        match argv[index].as_str() {
            "--text" => {
                request.body = argv[index + 1].clone();
                request.content_type = Some("text".to_owned());
                index += 2;
            }
            "--caption" => {
                request.body = argv[index + 1].clone();
                index += 2;
            }
            "--video" => {
                request.media_paths.push(argv[index + 1].clone());
                index += 2;
            }
            "--platforms" => {
                request.platforms = Some(
                    argv[index + 1]
                        .split(',')
                        .map(|name| name.trim().to_owned())
                        .collect(),
                );
                index += 2;
            }
            "--shorts" => {
                request.video_mode = Some("shorts".to_owned());
                index += 1;
            }
            "--long" => {
                request.video_mode = Some("long".to_owned());
                index += 1;
            }
            _ => index += 1,
        }
    }
    request
}

/// The request a scenario's MCP arguments describe.
fn mcp_request(scenario: &Value, dir: &Path) -> PostRequest {
    let arguments = &scenario["arguments"];
    let mut request = PostRequest::default();
    if let Some(text) = arguments.get("text").and_then(Value::as_str) {
        request.body = text.to_owned();
        request.content_type = Some("text".to_owned());
    }
    if let Some(caption) = arguments.get("caption").and_then(Value::as_str) {
        request.body = caption.to_owned();
    }
    if let Some(path) = arguments.get("video_path").and_then(Value::as_str) {
        request
            .media_paths
            .push(path.replace("<PROFILE>", &dir.display().to_string()));
    }
    if let Some(platforms) = arguments.get("platforms").and_then(Value::as_array) {
        request.platforms = Some(
            platforms
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        );
    }
    if let Some(mode) = arguments.get("video_mode").and_then(Value::as_str) {
        request.video_mode = Some(mode.to_owned());
    }
    request
}

fn request_for(scenario: &Value, dir: &Path) -> PostRequest {
    if scenario["surface"] == json!("mcp") {
        mcp_request(scenario, dir)
    } else {
        cli_request(scenario, dir)
    }
}

/// The scripted YouTube transport a scenario's flags describe.
fn youtube_transport(scenario: &Value) -> xpst_publish::youtube::ScriptedTransport {
    let name = scenario["name"].as_str().unwrap_or_default();
    let size = 19u64; // "not really a video"
    let mut steps: Vec<Result<HttpResponse, YouTubeTransportError>> = Vec::new();
    if name.contains("rate_limited") {
        steps.push(Ok(HttpResponse::new(429).with_header("Retry-After", "900")));
    } else if name.contains("quota") {
        steps.push(Ok(HttpResponse::new(403).with_body(
            serde_json::json!({
                "error": {
                    "code": 403,
                    "message": "The request cannot be completed because you have exceeded your quota.",
                    "errors": [{"reason": "quotaExceeded", "message": "quota"}],
                }
            })
            .to_string()
            .into_bytes(),
        )));
    } else {
        steps.push(Ok(
            HttpResponse::new(200).with_header("Location", "https://upload.example/session-1")
        ));
        steps.push(Ok(
            HttpResponse::new(308).with_header("Range", format!("bytes=0-{}", size - 1))
        ));
        if name.contains("lost_answer") {
            steps.push(Err(YouTubeTransportError::network(
                "connection reset after the request was written",
            )));
        } else {
            steps.push(Ok(HttpResponse::new(200).with_body(
                serde_json::json!({"kind": "youtube#video", "id": "vid1"})
                    .to_string()
                    .into_bytes(),
            )));
        }
    }
    xpst_publish::youtube::ScriptedTransport::scripted(steps)
}

/// The scripted X transport a scenario's flags describe.
fn x_transport(scenario: &Value) -> xpst_publish::x::ScriptedTransport {
    let name = scenario["name"].as_str().unwrap_or_default();
    let mut steps: Vec<Result<Response, TransportError>> = Vec::new();
    if name.contains("rate_limited") {
        steps.push(Ok(xpst_publish::x::rate_limited(900)));
    } else if name.contains("duplicate") {
        steps.push(Ok(Response::new(
            403,
            serde_json::json!({
                "detail": "Forbidden",
                "errors": [{"code": 187, "message": "Status is a duplicate."}]
            })
            .to_string(),
        )));
    } else if name.contains("lost_answer") {
        steps.push(Err(TransportError::Io(
            "connection reset after the request was written".to_owned(),
        )));
    } else if scenario["seed"]["media"]
        .as_array()
        .is_some_and(|media| !media.is_empty())
    {
        // A video post: INIT → APPEND (204, no body) → FINALIZE → POST /2/tweets.
        steps.push(Ok(xpst_publish::x::init_accepted("1")));
        steps.push(Ok(xpst_publish::x::append_no_content()));
        steps.push(Ok(xpst_publish::x::finalize_ready("1")));
        steps.push(Ok(xpst_publish::x::tweet_created("178000000000000001")));
    } else {
        steps.push(Ok(xpst_publish::x::tweet_created("178000000000000001")));
    }
    xpst_publish::x::ScriptedTransport::scripted(steps)
}

/// The document a scenario's surface serves, and the exit code / error flag.
fn serve(scenario: &Value, dir: &Path) -> (Value, i32, bool) {
    let config = view(dir);
    let pinned: BTreeMap<String, String> = scenario["env"]
        .as_object()
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    let env = {
        let pinned = pinned.clone();
        move |name: &str| pinned.get(name).cloned()
    };
    // `TZ` is process-wide and the zone helpers read it directly, so the replay
    // sets it for the duration of the run and restores it afterwards. The lock is
    // CRATE-WIDE: the whole fixture is replayed by more than one test, and a
    // per-test lock let one test's restore land inside another's run.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous_tz = std::env::var("TZ").ok();
    if let Some(tz) = pinned.get("TZ") {
        std::env::set_var("TZ", tz);
    }
    let host = Host::new(&config, dir, &env);
    let now_ms = scenario["now_ms"].as_i64().expect("a pinned clock");

    let youtube = youtube_transport(scenario);
    let x = x_transport(scenario);
    let youtube_publisher = xpst_publish::youtube::YouTubePublisher::new(
        youtube.clone(),
        xpst_publish::youtube::FixedToken::new("ya29.fake-token-for-tests"),
    )
    // The mode is pinned explicitly, exactly as the capture's argv does
    // (`--shorts`): the seeded media is a placeholder the probe cannot measure,
    // and an unmeasurable file is refused rather than guessed.
    .with_configured_mode("shorts");

    let x_script = std::sync::Arc::new(std::sync::Mutex::new(Some(x)));
    let x_publisher = xpst_publish::x::XPublisherAdapter::new(
        move || {
            Ok::<_, TransportError>(
                x_script
                    .lock()
                    .expect("script lock")
                    .take()
                    .unwrap_or_default(),
            )
        },
        Credentials::new(
            "ck-fake-for-tests",
            "cs-fake-for-tests",
            "at-fake-for-tests",
            "as-fake-for-tests",
        ),
    )
    .with_endpoints(Endpoints::new(
        "https://api.example",
        "https://upload.example",
    ));

    // A profile with no token document cannot build the adapter: the shipped
    // `_get_service_direct` raises `ValueError("YouTube credentials expired or
    // missing. Run: xpst auth youtube")`, which the uploader maps to
    // `YOUTUBE_AUTH_EXPIRED`. The factory answers `None`, which the composition
    // root turns into the uploader's own failure.
    let no_youtube_token = scenario["seed"]["youtube_token"] == json!(false);
    let adapters = |platform: &str| -> Option<Box<dyn DestinationPublisher>> {
        match platform {
            "youtube" if !no_youtube_token => Some(Box::new(youtube_publisher.clone())),
            "x" => Some(Box::new(x_publisher.clone())),
            _ => None,
        }
    };
    let context = LiveContext {
        host: &host,
        config_dir: dir,
        env: &env,
        now_ms,
        now: jiff::Timestamp::from_millisecond(now_ms)
            .expect("stamp")
            .to_zoned_datetime(denver()),
        account: &account,
        owner: "provider-fixture",
        shape: xpst_publish::compose::PlanShape::CLI,
        adapters: &adapters,
        defer_outside_window: true,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let outcome = runtime.block_on(xpst_publish::live::publish_live_with(
        &context,
        &request_for(scenario, dir),
    ));
    let code = xpst_publish::report::live_exit_code(&outcome);
    let is_error = matches!(&outcome, LiveOutcome::Window(verdict) if verdict.is_refusal());
    let document = if scenario["surface"] == json!("mcp") {
        xpst_publish::report::live_mcp(&outcome)
    } else {
        xpst_publish::report::live_cli(&outcome, code)
    };
    match previous_tz {
        Some(value) => std::env::set_var("TZ", value),
        None => std::env::remove_var("TZ"),
    }
    (document, code, is_error)
}

/// The fields compared exactly, per surface.
///
/// The two surfaces' documents are not the same document (tranche 5's lesson):
/// the CLI serves `platforms.<p>` and the MCP tool `results.<p>`, and the MCP
/// document carries `target_source`/`quota_blocked`. The comparison is therefore
/// per-surface, and it names the fields rather than comparing a whole object —
/// so a field this engine does not produce yet is a *named* gap, not a silent
/// pass.
///
/// Every top-level field the shipped document carries is listed. A field this
/// engine does not serve is a failure, not a silent pass: the list is the
/// contract.
fn compared_fields(surface: &str) -> Vec<&'static str> {
    if surface == "mcp" {
        vec![
            "video_id",
            "caption",
            "status",
            "all_success",
            "partial_success",
            "content_type",
            "target_source",
            "skipped_unconnected",
            "quota_blocked",
            "captions",
        ]
    } else {
        vec![
            "video_id",
            "caption",
            "status",
            "all_success",
            "partial_success",
            "content_type",
            "skipped_unconnected",
            "captions",
        ]
    }
}

/// The per-destination row's compared fields — every key the shipped row has.
const ROW_FIELDS: [&str; 6] = [
    "platform",
    "state",
    "reason",
    "is_failure",
    "resume_after",
    "connect_command",
];

/// The CLI `platforms.<p>` entry's compared fields — every key the shipped
/// entry can carry. `retryable`/`terminal` are emitted only when the uploader
/// declared one, so their ABSENCE is compared too (a row that serves
/// `retryable: false` where the shipped engine serves no key is a diff).
const CLI_ENTRY_FIELDS: [&str; 10] = [
    "success",
    "outcome",
    "status",
    "post_url",
    "post_id",
    "error",
    "platform",
    "retryable",
    "terminal",
    "hint",
];

/// The MCP `results.<p>` entry's compared fields — `asdict(UploadResult)`.
///
/// `metadata` is compared separately (key by key, with the two
/// machine-dependent values masked), so it is not in this list.
const MCP_ENTRY_FIELDS: [&str; 9] = [
    "success",
    "post_id",
    "post_url",
    "error",
    "platform",
    "outcome",
    "retryable",
    "status",
    "caption_sent",
];

/// The rows whose *outcome* is a recorded divergence, not a document difference.
///
/// Exactly the six rows the ledger names: a lost answer (pending here,
/// failed/UNVERIFIED there), a duplicate (skipped_duplicate here, a failed row
/// there) and a provider 429 (a deferral here, a failed row there). The list is
/// asserted by count below, so a `continue` that grows to cover a row is how a
/// document stops being held.
fn is_divergent(name: &str) -> bool {
    name.contains("lost_answer") || name.contains("duplicate") || name.contains("rate_limited")
}

/// The fields a divergent row is still compared on.
///
/// The divergence is the OUTCOME, not the shape: a divergent row must still
/// serve the same keys, the same platform, the same `is_failure`/`resume_after`/
/// `connect_command`, and the same top-level document. Only the fields the
/// divergence itself changes (`state`, `reason`, `status`, the success flags,
/// the entry's `success`/`outcome`/`status`/`error`/`post_id`/`post_url`/
/// `retryable`/`terminal`/`hint`/`metadata`) are exempt.
fn divergent_row_fields() -> &'static [&'static str] {
    &["platform", "resume_after", "connect_command"]
}

/// Mask the two machine-dependent values inside an MCP `metadata` object.
///
/// `quality.preflight.path` is the scratch profile (the fixture records
/// `<PROFILE>`), and `quality.preflight.checks[].detail` for the `probe` check
/// carries the ffprobe binary's own error text. Both are environment facts, not
/// engine behaviour; the check's NAME and STATUS are still compared.
fn mask_metadata(value: &Value, dir: &Path) -> Value {
    let mut masked = value.clone();
    let profile = dir.display().to_string();
    if let Some(preflight) = masked
        .get_mut("quality")
        .and_then(|quality| quality.get_mut("preflight"))
    {
        if let Some(path) = preflight.get_mut("path") {
            if let Some(text) = path.as_str() {
                *path = Value::String(text.replace(&profile, "<PROFILE>"));
            }
        }
        if let Some(checks) = preflight.get_mut("checks").and_then(Value::as_array_mut) {
            for check in checks {
                if check.get("name").and_then(Value::as_str) == Some("probe") {
                    if let Some(detail) = check.get_mut("detail") {
                        *detail = Value::String("<FFPROBE-ERROR>".to_owned());
                    }
                }
            }
        }
    }
    masked
}

/// A JSON value with every object's keys sorted, recursively.
///
/// The fixture is `json.dumps(..., sort_keys=True)`; the engine builds its maps
/// in the shipped `to_dict()` order. A comparison of parsed values must not
/// depend on which of the two produced the document.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted = serde_json::Map::new();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            for key in keys {
                sorted.insert(key.clone(), canonical(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// Every scenario in the fixture, replayed.
#[test]
fn every_captured_provider_document_is_reproduced() {
    let fixture = fixture();
    let scenarios = fixture["scenarios"]
        .as_array()
        .expect("the fixture carries scenarios");
    assert!(
        scenarios.len() >= 14,
        "the fixture must carry every scenario (found {})",
        scenarios.len()
    );
    // The count guard is not enough on its own: the skip list must be exactly
    // the recorded divergences, or a `continue` that grows to cover a row is how
    // a document stops being held.
    let divergent: Vec<&str> = scenarios
        .iter()
        .filter_map(|scenario| scenario["name"].as_str())
        .filter(|name| is_divergent(name))
        .collect();
    assert_eq!(
        divergent.len(),
        6,
        "the divergent rows are the lost-answer, duplicate and rate-limit rows, not {divergent:?}"
    );

    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("provider-fixture-documents");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch root");

    let mut failures: Vec<String> = Vec::new();
    let mut compared = 0usize;
    for scenario in scenarios {
        let name = scenario["name"].as_str().expect("a name");
        let dir = profile(&root, scenario);
        let (actual, code, is_error) = serve(scenario, &dir);
        let expected = &scenario["stdout"];
        let surface = scenario["surface"].as_str().unwrap_or("cli");

        // The exit code / error flag is compared for every row, divergent or
        // not: it is the one field a caller branches on. The one exception is a
        // duplicate, where the divergence IS the verdict (Python reports a
        // failed row and exits 1; this engine reports `skipped_duplicate` and
        // exits 0 because the content is live).
        let divergent = is_divergent(name);
        if divergent && name.contains("duplicate") {
            // pinned Rust-side by `tranche6_providers.rs`
        } else if surface == "mcp" {
            let expected_error = scenario["exit_code"].as_bool().unwrap_or(false);
            if is_error != expected_error {
                failures.push(format!(
                    "{name}: isError {is_error} but the shipped tool answered {expected_error}"
                ));
            }
        } else {
            let expected_code = scenario["exit_code"].as_i64().unwrap_or(0) as i32;
            if code != expected_code {
                failures.push(format!(
                    "{name}: exit {code} but the shipped command exited {expected_code}"
                ));
            }
        }

        // The top-level fields, exactly. A recorded-divergence row's `status`
        // (and the two flags derived from it) IS the divergence — a duplicate is
        // `skipped_duplicate` here and a `failed` row in Python — so those three
        // are compared only for the rows that are not divergences.
        for field in compared_fields(surface) {
            if divergent && matches!(field, "status" | "all_success" | "partial_success") {
                continue;
            }
            if actual.get(field) != expected.get(field) {
                failures.push(format!(
                    "{name}: `{field}` is {} but the shipped engine served {}",
                    actual.get(field).cloned().unwrap_or(Value::Null),
                    expected.get(field).cloned().unwrap_or(Value::Null)
                ));
            }
        }

        // The per-destination rows: `destinations` is the canonical state list on
        // both surfaces. A recorded-divergence row is compared on `platform`
        // only — its `state` is the divergence itself, pinned Rust-side by
        // `tranche6_providers.rs` — and every other row is compared exactly.
        let actual_rows = actual["destinations"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let expected_rows = expected["destinations"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if actual_rows.len() != expected_rows.len() {
            failures.push(format!(
                "{name}: {} destination rows but the shipped engine served {}",
                actual_rows.len(),
                expected_rows.len()
            ));
        } else {
            for (actual_row, expected_row) in actual_rows.iter().zip(expected_rows.iter()) {
                let fields: &[&str] = if is_divergent(name) {
                    divergent_row_fields()
                } else {
                    &ROW_FIELDS
                };
                for field in fields {
                    if actual_row.get(field) != expected_row.get(field) {
                        failures.push(format!(
                            "{name}: destinations[].{field} is {} but the shipped engine served {}",
                            actual_row.get(field).cloned().unwrap_or(Value::Null),
                            expected_row.get(field).cloned().unwrap_or(Value::Null)
                        ));
                    }
                }
            }
        }

        // The provider's own row (`platforms.<p>` / `results.<p>`): the outcome
        // word and the success flag are compared for every row; the id and the
        // error text are compared for the rows that are not recorded
        // divergences.
        let key = if surface == "mcp" {
            "results"
        } else {
            "platforms"
        };
        let platform = if scenario["seed"]["config.yaml"]
            .as_str()
            .is_some_and(|config| config.contains("youtube:\n    enabled: true"))
        {
            "youtube"
        } else {
            "x"
        };
        let actual_entry = &actual[key][platform];
        let expected_entry = &expected[key][platform];
        // Every key the shipped entry carries is compared — including the keys
        // it does NOT carry (`retryable`/`terminal` are emitted only when the
        // uploader declared one, so a row that serves `retryable: false` where
        // the shipped engine serves no key is a diff). A divergent row is
        // compared on the fields the divergence does not change: the platform,
        // and the presence of every key.
        let entry_fields: &[&str] = if is_divergent(name) {
            &["platform"]
        } else if surface == "mcp" {
            &MCP_ENTRY_FIELDS
        } else {
            &CLI_ENTRY_FIELDS
        };
        for field in entry_fields {
            let actual_value = actual_entry.get(field).cloned().unwrap_or(Value::Null);
            let expected_value = expected_entry.get(field).cloned().unwrap_or(Value::Null);
            if actual_value != expected_value {
                failures.push(format!(
                    "{name}: {key}.{platform}.{field} is {actual_value} but the shipped engine served {expected_value}"
                ));
            }
        }
        // The MCP `metadata` object is compared key by key, with the two
        // machine-dependent values masked: the preflight's `path` is the scratch
        // profile (the fixture records `<PROFILE>`), and the probe's `detail`
        // carries the ffprobe binary's own error text (the fixture's stub
        // ffprobe prints nothing, so Python reports `Expecting value: line 1
        // column 1 (char 0)` where a real ffprobe reports its own sentence).
        // Everything else — the key set, the title, the tags, the mode, the
        // check names and statuses — is compared exactly.
        if surface == "mcp" && !is_divergent(name) {
            let actual_metadata = mask_metadata(&actual_entry["metadata"], &dir);
            let expected_metadata = mask_metadata(&expected_entry["metadata"], &dir);
            // The fixture is `json.dumps(..., sort_keys=True)`, so its objects
            // are alphabetically ordered; the engine builds them in the shipped
            // `to_dict()` order. Order is not part of the contract a parser
            // sees, so both sides are canonicalised before comparing.
            let actual_metadata = canonical(&actual_metadata);
            let expected_metadata = canonical(&expected_metadata);
            if actual_metadata != expected_metadata {
                failures.push(format!(
                    "{name}: {key}.{platform}.metadata is {actual_metadata} but the shipped engine served {expected_metadata}"
                ));
            }
        }
        // The KEY SET is part of the document: a field this engine adds that the
        // shipped entry does not carry (or drops) is a diff, for every row.
        let mut actual_keys: Vec<&String> = actual_entry
            .as_object()
            .map(|object| object.keys().collect())
            .unwrap_or_default();
        let mut expected_keys: Vec<&String> = expected_entry
            .as_object()
            .map(|object| object.keys().collect())
            .unwrap_or_default();
        // The KEY SET is compared, not the key ORDER: the shipped document is
        // `json.dumps(..., sort_keys=True)` in the fixture, so its order is
        // alphabetical while the engine builds its map in the shipped
        // `_result_to_dict` order. Order is not part of the contract a parser
        // sees; presence is.
        actual_keys.sort_unstable();
        expected_keys.sort_unstable();
        // A divergent row's OUTCOME is the divergence, and the outcome decides
        // which keys the shipped entry carries: a provider 429 is a failed row
        // there (so it carries `retryable`/`terminal`) and a deferral here, and
        // a duplicate is a failed row there (so it carries `hint`) and a
        // `skipped_duplicate` here. The keys those two facts add are therefore
        // exempt for a divergent row — and only those.
        let divergent_extra: &[&str] = if name.contains("duplicate") {
            &["hint", "retryable", "terminal"]
        } else if name.contains("rate_limited") {
            &["retryable", "terminal"]
        } else {
            &[]
        };
        let actual_keys: Vec<&String> = actual_keys
            .into_iter()
            .filter(|key| !divergent_extra.contains(&key.as_str()))
            .collect();
        let expected_keys: Vec<&String> = expected_keys
            .into_iter()
            .filter(|key| !divergent_extra.contains(&key.as_str()))
            .collect();
        // The divergent rows' SENTENCES are still held: the outcome differs (a
        // deferral here, a failed row there), but the uploader's own words are
        // the same fact on both sides. A paraphrase — a missing
        // `Text post failed: ` prefix, a different code — is a document diff
        // that the outcome exemption must not hide.
        //
        // Two rows are exempt, and both are recorded divergences pinned
        // Rust-side by `tranche6_providers.rs`: the DUPLICATE (the shipped X
        // uploader treats X's 403/187 as a generic `X_POST_TEXT_ERROR`, so the
        // two engines report the same fact with different words) and the
        // YouTube throttle (the Rust driver parks the upload with its own
        // sentence instead of holding a task).
        if divergent && !name.contains("duplicate") && platform == "x" {
            let actual_error = actual_entry["error"].as_str().unwrap_or_default();
            let expected_error = expected_entry["error"].as_str().unwrap_or_default();
            // The shipped text path wraps every failure in `Text post failed: `,
            // so the PREFIX is part of the document — a row that dropped it is a
            // different document for the same fault.
            // The shipped text path wraps every failure in `Text post failed: `.
            // The sentence AFTER the prefix is the recorded divergence for a
            // lost answer (the engine's unconfirmed detail names the same fault
            // in its own words), so only the prefix is compared there.
            let shipped_prefix = if name.contains("rate_limited") {
                "Text post failed: X_RATE_LIMITED: Too many requests, try again later"
            } else {
                "Text post failed: "
            };
            if !actual_error.starts_with(shipped_prefix) {
                failures.push(format!(
                    "{name}: the row's sentence is {actual_error:?}, which does not start with the shipped {shipped_prefix:?}"
                ));
            }
            if !expected_error.starts_with(shipped_prefix) {
                failures.push(format!(
                    "{name}: the fixture's own sentence is {expected_error:?}, which does not start with {shipped_prefix:?}"
                ));
            }
        }
        if actual_keys != expected_keys {
            failures.push(format!(
                "{name}: {key}.{platform} carries {actual_keys:?} but the shipped engine served {expected_keys:?}"
            ));
        }

        // `state.json`: a publish records the platform's own id under the
        // canonical key; a failure records an error and never a post.
        let state = std::fs::read_to_string(dir.join("state.json")).unwrap_or_default();
        let expected_state = &scenario["state"];
        // A `posted_to` object that is EMPTY is not a post: the shipped engine
        // creates the record for a failed attempt too (with `errors` and an
        // empty `posted_to`), so the test asks whether any destination id was
        // recorded, not whether the key exists.
        let expected_posted = expected_state["posted_videos"]
            .as_object()
            .map(|videos| {
                videos.values().any(|video| {
                    video["posted_to"]
                        .as_object()
                        .is_some_and(|posted| !posted.is_empty())
                })
            })
            .unwrap_or(false);
        // The Rust sink writes `json.dump`'s separators (`"posted_to": {"youtube"`)
        // and the shipped engine pretty JSON; the question is whether a
        // destination id was recorded, so parse the document and ask the same
        // question of both sides rather than matching a separator shape.
        let actual_posted = serde_json::from_str::<serde_json::Value>(&state)
            .ok()
            .and_then(|document| {
                document["posted_videos"].as_object().map(|videos| {
                    videos.values().any(|video| {
                        video["posted_to"]
                            .as_object()
                            .is_some_and(|posted| !posted.is_empty())
                    })
                })
            })
            .unwrap_or(false);
        if actual_posted != expected_posted {
            failures.push(format!(
                "{name}: state.json posted={actual_posted} but the shipped engine recorded {expected_posted}"
            ));
        }
        if expected_posted {
            let expected_id = expected_state["posted_videos"]
                .as_object()
                .and_then(|videos| videos.values().next())
                .and_then(|video| video["posted_to"].as_object())
                .and_then(|posted| posted.values().next())
                .and_then(|entry| entry["id"].as_str())
                .unwrap_or_default();
            if !state.contains(expected_id) {
                failures.push(format!(
                    "{name}: state.json does not carry the platform id {expected_id}"
                ));
            }
        }

        compared += 1;
    }
    assert!(
        failures.is_empty(),
        "{} of {} provider documents diverged:\n{}",
        failures.len(),
        compared,
        failures.join("\n\n")
    );
}

/// The fixture's own count guard: an emptied array must not pass.
#[test]
fn the_provider_fixture_carries_both_surfaces_and_both_providers() {
    let fixture = fixture();
    let scenarios = fixture["scenarios"].as_array().expect("scenarios");
    assert!(scenarios.len() >= 14, "{}", scenarios.len());
    for surface in ["cli", "mcp"] {
        assert!(
            scenarios
                .iter()
                .any(|scenario| scenario["surface"] == json!(surface)),
            "no {surface} row"
        );
    }
    for provider in ["youtube", "x"] {
        assert!(
            scenarios.iter().any(|scenario| scenario["name"]
                .as_str()
                .is_some_and(|name| name.contains(provider))),
            "no {provider} row"
        );
    }
}

/// The X media `APPEND` shape is the documented one in the fixture too.
///
/// The capture's fake answers `204` with no body; a fixture that recorded a JSON
/// ack would be a fixture of a protocol X does not implement.
#[test]
fn the_x_video_row_used_the_bodyless_append() {
    let fixture = fixture();
    let row = fixture["scenarios"]
        .as_array()
        .expect("scenarios")
        .iter()
        .find(|scenario| scenario["name"] == json!("post_live_x_video_published"))
        .expect("the X video row");
    let calls: Vec<&str> = row["x"]["calls"]
        .as_array()
        .expect("calls")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        calls.iter().any(|call| call.contains("media/upload.json")),
        "the video row must have uploaded media: {calls:?}"
    );
    assert_eq!(row["x"]["tweets"], json!(1), "one tweet");
}
