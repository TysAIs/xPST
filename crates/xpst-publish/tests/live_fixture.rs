//! The live documents, replayed from the shipped engine's own capture.
//!
//! `xtask/scripts/capture_post_live.py` drives the real `xpst post` command and
//! the real `xpst_post` MCP handler in-process against an `httpx.MockTransport`
//! that emulates the five AT Protocol endpoints, and records the document each
//! surface served plus the state it left behind. This test replays every row
//! through the Rust engine — the same request, the same pinned clock, the same
//! scripted PDS — and compares the served document byte for byte after masking
//! the values that are genuinely per-run (the schedule entry's uuid, the clock
//! stamps).
//!
//! **Why this file exists.** The seam tests (`publish_seam.rs`) prove the
//! pipeline's *outcomes*; they never look at the document a surface serves. A
//! report field could be wrong — `skipped_unconnected` folded into
//! `unsupported_format`, an unconfirmed run exiting 0 — and every seam test would
//! stay green. This is the test that holds the document.
//!
//! **The one deliberate divergence.** Python's `_result_to_dict` reports
//! `post_id: null` for a Bluesky post (its normalizer drops an AT-URI) and lets
//! the PDS mint the record key; this engine reports the AT-URI and derives the
//! key from content. Both are recorded in the ledger, and both are masked here so
//! the rest of the document is compared exactly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use xpst_provider_bluesky::fake::FakeTransport;
use xpst_provider_bluesky::{BlueskyCredentials, TransportError};
use xpst_publish::bluesky::BlueskyPublisher;
use xpst_publish::live::{LiveContext, LiveOutcome};
use xpst_publish::report::{live_cli, live_exit_code, live_mcp};
use xpst_publish::request::PostRequest;
use xpst_surface::config_view::ConfigView;
use xpst_surface::preflight::Host;

/// The captured fixture, parsed.
fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/python_post_live.json");
    let text = std::fs::read_to_string(&path).expect("the live fixture is checked in");
    serde_json::from_str(&text).expect("the live fixture is JSON")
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
    if let Some(credentials) = scenario["seed"]["credentials"].as_array() {
        // An empty list is "no credential stored": the store must not be created
        // at all, or the run would find an (empty) store and publish.
        if !credentials.is_empty() {
            let store = xpst_auth::credentials::CredentialStore::new(&dir);
            for name in credentials {
                let name = name.as_str().unwrap_or_default();
                let value = match name {
                    "bluesky_identifier" => "xpst-fake.example",
                    "bluesky_app_password" => "app-password-for-tests",
                    _ => continue,
                };
                store.store(name, value).expect("store credential");
            }
        }
    }
    if scenario["seed"]["rate_cooldowns.json"] == json!(true) {
        // A cooldown already on disk, anchored to the real clock: the shipped
        // `CooldownStore` measures against `time.time()`, so a stamp derived from
        // the pinned instant would already be in the past.
        let now = jiff::Timestamp::now();
        let until = now
            .checked_add(jiff::Span::new().hours(1))
            .expect("an hour later");
        let document = json!({
            "bluesky": {
                "strikes": 1,
                "until_iso": isoformat(until),
                "last_hit_iso": isoformat(now),
                "last_reason": "earlier throttle",
                "clean_publishes_since_hit": 0,
            }
        });
        std::fs::write(
            dir.join("rate_cooldowns.json"),
            serde_json::to_string_pretty(&document).expect("render"),
        )
        .expect("seed cooldown");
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

/// `datetime.isoformat()` for a zoned value: six fractional digits only when
/// there are microseconds, and the offset with a colon.
fn isoformat(stamp: jiff::Timestamp) -> String {
    let zoned = stamp.to_zoned_datetime(jiff::tz::TimeZone::system());
    if zoned.subsec_nanosecond() / 1_000 == 0 {
        zoned.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
    } else {
        zoned.strftime("%Y-%m-%dT%H:%M:%S%.6f%:z").to_string()
    }
}

fn view(dir: &Path) -> ConfigView {
    let document = xpst_config::ConfigDocument::read(&dir.join("config.yaml"))
        .expect("read config")
        .raw()
        .clone();
    let env = |_: &str| None;
    ConfigView::load(&document, dir, &env).expect("config view")
}

fn account(_: &str) -> String {
    "default".to_owned()
}

/// The zone the window is evaluated in — the capture pinned `TZ`.
fn denver() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get("America/Denver").expect("zone")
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
            "--caption-for" => {
                let pair = &argv[index + 1];
                let (platform, text) = pair.split_once('=').expect("platform=text");
                request.caption_for.insert(
                    platform.trim().to_lowercase(),
                    xpst_surface::content_request::DestinationOverride {
                        text: Some(text.to_owned()),
                        content_type: None,
                    },
                );
                index += 2;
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
    if let Some(platforms) = arguments.get("platforms").and_then(Value::as_array) {
        request.platforms = Some(
            platforms
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        );
    }
    if let Some(overrides) = arguments.get("overrides").and_then(Value::as_object) {
        for (platform, payload) in overrides {
            let text = payload
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| payload.as_str());
            if let Some(text) = text {
                request.caption_for.insert(
                    platform.to_lowercase(),
                    xpst_surface::content_request::DestinationOverride {
                        text: Some(text.to_owned()),
                        content_type: None,
                    },
                );
            }
        }
    }
    let _ = dir;
    request
}

/// The scripted PDS a scenario's flags describe.
fn transport(scenario: &Value) -> FakeTransport {
    let fake = FakeTransport::new();
    if scenario["pds"]["calls"].as_array().is_some_and(|calls| {
        calls
            .iter()
            .any(|call| call.as_str() == Some("POST com.atproto.repo.createRecord"))
    }) && scenario["pds"]["records"] == json!(0)
    {
        fake.fail_create(TransportError::RateLimited {
            retry_after_s: Some(900),
            detail: "RateLimitExceeded: Too many requests".to_owned(),
        });
    }
    if scenario["pds"]["records"] == json!(1)
        && scenario["exit_code"] == json!(1)
        && scenario["name"]
            .as_str()
            .is_some_and(|name| name.contains("lost_answer"))
    {
        // The record is committed and the client never hears about it. The
        // shipped engine's text path has no read-back for Bluesky, so it reports
        // the attempt UNVERIFIED; this engine reconciles by the content-derived
        // key and finds it. Both are the same PDS behaviour, so the scripted
        // transport is the same one.
        fake.lose_create_response(TransportError::Network {
            detail: "connection reset after the request was written".to_owned(),
        });
    }
    fake
}

/// Mask the values that are genuinely per-run, on both sides.
///
/// The schedule entry's uuid and every clock stamp are minted at run time; the
/// AT-URI is the one recorded divergence (Python reports `null` and lets the PDS
/// mint the key, this engine reports the URI and derives the key from content).
fn mask(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, item) in map {
                let masked = match key.as_str() {
                    "id" | "operation_id" | "idempotency_key" => json!("<ID>"),
                    "post_id" => json!("<POST_ID>"),
                    // The record key and its cid are derived from content here
                    // and minted by the PDS in Python (design risk #10).
                    "rkey" => json!("<RKEY>"),
                    "cid" => json!("<CID>"),
                    _ => mask(item),
                };
                out.insert(key.clone(), masked);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(mask).collect()),
        Value::String(text) => {
            if is_stamp(text) {
                json!("<STAMP>")
            } else if text.contains("schedule entry ") {
                json!(mask_entry_id(text))
            } else {
                // A `bsky.app` permalink ends in the record key. Python lets the
                // PDS mint it; this engine derives it from content (design risk
                // #10), so the key is the one recorded divergence in the URL.
                json!(mask_permalink(text))
            }
        }
        other => other.clone(),
    }
}

fn is_stamp(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 19
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
}

/// Replace the record key at the end of a `bsky.app` permalink.
fn mask_permalink(text: &str) -> String {
    if let Some(index) = text.rfind("/post/") {
        let (head, tail) = text.split_at(index + "/post/".len());
        if !tail.is_empty() && tail.chars().all(|ch| ch.is_ascii_alphanumeric()) {
            return format!("{head}<RKEY>");
        }
    }
    text.to_owned()
}

fn mask_entry_id(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(index) = rest.find("schedule entry ") {
        out.push_str(&rest[..index]);
        out.push_str("schedule entry <ID>");
        rest = &rest[index + "schedule entry ".len()..];
        // The capture already replaced the id with `<ID>`; a live run's sentence
        // carries the raw 8-hex id. Skip whichever is there.
        if let Some(tail) = rest.strip_prefix("<ID>") {
            rest = tail;
        } else {
            let skip = rest
                .char_indices()
                .take_while(|(_, ch)| ch.is_ascii_hexdigit())
                .map(|(index, ch)| index + ch.len_utf8())
                .last()
                .unwrap_or(0);
            if skip == 8 {
                rest = &rest[skip..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The document a scenario's surface serves, and the exit code / error flag.
fn serve(scenario: &Value, dir: &Path, root: &Path) -> (Value, i32, bool) {
    let config = view(dir);
    // The scenario's own environment: `XPST_POSTING_PAUSED` is what makes the
    // paused row a refusal, and `TZ` is what makes the window, the schedule
    // entry's zone and every rendered offset the capture's — the capture pins
    // `TZ=America/Denver`, and a CI runner is `Etc/UTC`.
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
    // sets it for the duration of the run and restores it afterwards.
    //
    // The lock is CRATE-WIDE, not per-test: `every_captured_live_document_is_
    // reproduced` and `only_a_run_that_reaches_a_provider_journals_a_plan` both
    // replay the whole fixture, and a per-test lock let them interleave — one
    // test's `TZ` restore landed inside the other's run, so the second test
    // replayed a document in the wrong zone and failed with a diff that named
    // nothing. A `static` inside a function is one item for the whole crate, so
    // this is the crate-wide lock the card's lessons ask for.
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
    let fake = transport(scenario);
    let publisher = BlueskyPublisher::with_transport(
        fake,
        BlueskyCredentials::new("xpst-fake.example", "app-password-for-tests"),
    );
    // The adapter is built lazily, exactly as both surfaces build it: a profile
    // with no stored app password must fail the build, not publish. The factory
    // answers `None` for Bluesky in that case, which the composition root turns
    // into the uploader's own `BLUESKY_NOT_CONFIGURED` failure.
    let no_credential = scenario["seed"]["credentials"]
        .as_array()
        .is_some_and(|credentials| credentials.is_empty());
    let adapters =
        |platform: &str| -> Option<Box<dyn xpst_pipeline::provider::DestinationPublisher>> {
            if platform != "bluesky" || no_credential {
                return None;
            }
            Some(Box::new(publisher.clone()))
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
        owner: "fixture-replay",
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
    let _ = root;
    let code = live_exit_code(&outcome);
    let is_error = matches!(&outcome, LiveOutcome::Window(verdict) if verdict.is_refusal());
    let document = if scenario["surface"] == json!("mcp") {
        live_mcp(&outcome)
    } else {
        live_cli(&outcome, code)
    };
    match previous_tz {
        Some(value) => std::env::set_var("TZ", value),
        None => std::env::remove_var("TZ"),
    }
    (document, code, is_error)
}

fn request_for(scenario: &Value, dir: &Path) -> PostRequest {
    if scenario["surface"] == json!("mcp") {
        mcp_request(scenario, dir)
    } else {
        cli_request(scenario, dir)
    }
}

/// Every scenario in the fixture, replayed.
#[test]
fn every_captured_live_document_is_reproduced() {
    let fixture = fixture();
    let scenarios = fixture["scenarios"]
        .as_array()
        .expect("the fixture carries scenarios");
    assert!(
        scenarios.len() >= 20,
        "the fixture must carry every scenario (found {})",
        scenarios.len()
    );
    // The replay must actually compare the rows it claims to. A `continue` that
    // grows to cover a row is how a document stops being held, so the skip list
    // is pinned here: exactly the three recorded-divergence rows, and every
    // other row — the two 429s included — is compared.
    let skipped: Vec<&str> = scenarios
        .iter()
        .filter_map(|scenario| scenario["name"].as_str())
        .filter(|name| {
            matches!(
                *name,
                "post_live_text_lost_answer"
                    | "post_live_mcp_text_lost_answer"
                    | "post_live_text_cooldown"
            )
        })
        .collect();
    assert_eq!(
        skipped.len(),
        3,
        "the skip list is the three recorded divergences, not {skipped:?}"
    );
    for name in [
        "post_live_text_rate_limited",
        "post_live_mcp_text_rate_limited",
    ] {
        assert!(
            scenarios
                .iter()
                .any(|scenario| scenario["name"] == json!(name)),
            "{name} must be in the fixture"
        );
    }
    // A scratch root of this test's own: the journal test replays the same
    // fixture, and a shared root let one test's `remove_dir_all` delete the
    // other's profile mid-run (a `config.yaml` that vanished under a replay).
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("live-fixture-documents");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch root");

    let mut failures: Vec<String> = Vec::new();
    for scenario in scenarios {
        let name = scenario["name"].as_str().expect("a name");
        // The rows whose *outcome* is a recorded divergence, not a document
        // difference: the shipped text path has no read-back for Bluesky, so a
        // lost answer is UNVERIFIED there and reconciled here, and its text path
        // has no cooldown gate, so a seeded cooldown publishes there and defers
        // here. Both are pinned by `publish_seam.rs` and named in the ledger; the
        // replay compares everything else — including the two 429 rows, whose
        // document is the uploader's own failure on both sides.
        if matches!(
            name,
            "post_live_text_lost_answer"
                | "post_live_mcp_text_lost_answer"
                | "post_live_text_cooldown"
        ) {
            continue;
        }
        let dir = profile(&root, scenario);
        let (actual, code, is_error) = serve(scenario, &dir, &root);
        let expected = &scenario["stdout"];
        let expected = mask(expected);
        let actual = mask(&actual);
        if actual != expected {
            failures.push(format!(
                "{name}: document differs\n  expected: {}\n  actual:   {}",
                serde_json::to_string(&expected).unwrap_or_default(),
                serde_json::to_string(&actual).unwrap_or_default()
            ));
        }
        if scenario["surface"] == json!("mcp") {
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
    }
    assert!(
        failures.is_empty(),
        "{} of {} live documents diverged:\n{}",
        failures.len(),
        scenarios.len(),
        failures.join("\n\n")
    );
}

/// The fixture's own count guard: an emptied array must not pass.
#[test]
fn the_fixture_carries_both_surfaces() {
    let fixture = fixture();
    let scenarios = fixture["scenarios"].as_array().expect("scenarios");
    let cli = scenarios
        .iter()
        .filter(|scenario| scenario["surface"] == json!("cli"))
        .count();
    let mcp = scenarios
        .iter()
        .filter(|scenario| scenario["surface"] == json!("mcp"))
        .count();
    assert!(cli >= 12, "the CLI surface has {cli} rows");
    assert!(mcp >= 8, "the MCP surface has {mcp} rows");
}

/// The state a run leaves behind, for the rows that write one.
#[test]
fn a_published_run_writes_the_state_row_the_shipped_engine_writes() {
    let fixture = fixture();
    let scenario = fixture["scenarios"]
        .as_array()
        .expect("scenarios")
        .iter()
        .find(|scenario| scenario["name"] == json!("post_live_text_published"))
        .expect("the published row");
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("live-fixture-state");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch root");
    let dir = profile(&root, scenario);
    let (_document, code, _) = serve(scenario, &dir, &root);
    assert_eq!(code, 0);
    let state = std::fs::read_to_string(dir.join("state.json")).expect("state.json");
    let state: Value = serde_json::from_str(&state).expect("state JSON");
    let expected = &scenario["state"];
    let video_id = expected["posted_videos"]
        .as_object()
        .and_then(|videos| videos.keys().next())
        .expect("the shipped row's video id");
    let row = &state["posted_videos"][video_id];
    // The permalink's record key is the recorded divergence (content-derived here,
    // PDS-minted in Python), so compare the profile prefix and the fact that a
    // key is present.
    let actual_url = row["posted_to"]["bluesky"]["url"]
        .as_str()
        .expect("a permalink");
    let expected_url = expected["posted_videos"][video_id]["posted_to"]["bluesky"]["url"]
        .as_str()
        .expect("a permalink");
    assert_eq!(
        actual_url.rsplit_once("/post/").map(|(head, _)| head),
        expected_url.rsplit_once("/post/").map(|(head, _)| head),
        "the permalink names the same account"
    );
    assert!(
        actual_url
            .rsplit_once("/post/")
            .is_some_and(|(_, key)| !key.is_empty()),
        "the permalink carries a record key: {actual_url}"
    );
    assert_eq!(
        row["caption"],
        expected["posted_videos"][video_id]["caption"]
    );
    assert_eq!(
        row["source_platform"],
        expected["posted_videos"][video_id]["source_platform"]
    );
}

/// The plan ids a run journals, for the rows that reach a provider.
#[test]
fn only_a_run_that_reaches_a_provider_journals_a_plan() {
    let fixture = fixture();
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("live-fixture-journal");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch root");
    let mut journaled: BTreeMap<String, usize> = BTreeMap::new();
    for scenario in fixture["scenarios"].as_array().expect("scenarios") {
        let name = scenario["name"].as_str().expect("a name").to_owned();
        let dir = profile(&root, scenario);
        let _ = serve(scenario, &dir, &root);
        let count = std::fs::read_dir(dir.join("plans"))
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| {
                        entry
                            .path()
                            .extension()
                            .is_some_and(|extension| extension == "json")
                    })
                    .count()
            })
            .unwrap_or(0);
        journaled.insert(name, count);
    }
    // The shipped engine writes no journal at all; this engine writes one only
    // when a destination is about to be attempted. The rows that never reach a
    // provider must leave none behind — a stale record is what a later run
    // resumes from.
    for name in [
        "post_live_text_unconnected",
        "post_live_text_unconnected_at_three_am",
        "post_live_video_at_three_am",
        "post_live_video_refused",
        "post_live_text_deferred",
        "post_live_text_paused",
        "post_live_mcp_text_unconnected",
        "post_live_mcp_text_deferred",
        "post_live_mcp_text_paused",
    ] {
        assert_eq!(
            journaled.get(name).copied().unwrap_or(0),
            0,
            "{name} journalled a plan it never attempted"
        );
    }
    // And the rows that do attempt one journal exactly one.
    for name in [
        "post_live_text_published",
        "post_live_text_rate_limited",
        "post_live_text_lost_answer",
        "post_live_text_no_credential",
        "post_live_mcp_text_published",
    ] {
        assert_eq!(
            journaled.get(name).copied().unwrap_or(0),
            1,
            "{name} did not journal its plan"
        );
    }
}
