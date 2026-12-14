//! The document-order invariant: a writer must hand the operator's file back in
//! the order it was written.
//!
//! `state.json` and `schedule.json` are the product's memory, and the shipped
//! engine mutates the raw dict it loaded — so a key the file carried keeps its
//! POSITION through every write. That is behaviour, not cosmetics: `xpst status
//! --json` and `schedule list --json` serve the document back, and an operator
//! (or a diff) reading a file that reordered itself under them cannot tell a
//! real change from a rewrite.
//!
//! The property is carried by `serde_json`'s `preserve_order` feature, declared
//! once in the workspace `Cargo.toml`. Without it `serde_json::Map` is a
//! `BTreeMap` and every writer that round-trips a file through `serde_json`
//! silently rewrites it alphabetically at every level below the root — which is
//! exactly what happened when M0.2 dropped the feature to delete the byte-parity
//! harness. These tests are the guard that stops it happening again: they seed a
//! document whose order is deliberately NOT alphabetical, drive the real writer,
//! and assert the order survived.
//!
//! Deliberately NOT a golden snapshot and NOT a byte comparison against a
//! captured Python document (the plan forbids both): each test asserts the
//! ORDER OF THE KEYS THE WRITER ITSELF WROTE, which is the behaviour under test.
//! The assertion reads the key order through `serde_json`'s own map, so it fails
//! the moment the feature is dropped again.

mod support;

use std::collections::BTreeMap;

use support::TempDir;
use xpst_state::schedule::SCHEDULE_FILE_NAME;
use xpst_state::{PostedPost, StateManager, STATE_FILE_NAME};

/// The key order of a JSON object, read from the file's own text.
fn key_order(text: &str, path: &[&str]) -> Vec<String> {
    let mut value: serde_json::Value =
        serde_json::from_str(text).expect("the writer must leave valid JSON");
    for segment in path {
        value = value
            .get(segment)
            .unwrap_or_else(|| panic!("`{segment}` missing from {text}"))
            .clone();
    }
    value
        .as_object()
        .unwrap_or_else(|| panic!("`{}` is not an object in {text}", path.join(".")))
        .keys()
        .cloned()
        .collect()
}

fn read(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).expect("the writer must leave the file in place")
}

/// A `state.json` whose root, `health` section and video record are all in a
/// non-alphabetical order, and whose `content_hashes` sits LAST (the shape a
/// file that predates the key has after `_ensure_state_keys`'s `setdefault`).
const SEEDED_STATE: &str = r#"{
  "version": 2,
  "posted_videos": {
    "vid-1": {
      "source_url": "https://example.invalid/src",
      "source_platform": "local",
      "caption": "one",
      "posted_to": {},
      "downloaded_at": "2026-01-01T00:00:00",
      "last_attempt": "2026-01-01T00:00:00",
      "content_hash": null
    }
  },
  "health": {
    "platforms": {},
    "sources": {},
    "total_processed": 0,
    "last_check": null,
    "last_wake_check": null
  },
  "content_hashes": {}
}"#;

/// The publish path: `record_published_post` is what every successful upload
/// calls, and it must not reorder the record it fills in.
#[test]
fn recording_a_publish_keeps_the_files_own_key_order() {
    let temp = TempDir::new("order-publish");
    let path = temp.path().join(STATE_FILE_NAME);
    std::fs::write(&path, SEEDED_STATE).unwrap();

    let mut manager = StateManager::open(temp.path()).unwrap();
    let mut posted = BTreeMap::new();
    posted.insert(
        "youtube".to_string(),
        PostedPost::new("yt-1", "https://example.invalid/v/yt-1"),
    );
    manager
        .record_published_post(
            "vid-1",
            "https://example.invalid/src",
            "local",
            &posted,
            "one",
            Some("hash-1"),
        )
        .unwrap();

    let written = read(&path);
    assert_eq!(
        key_order(&written, &[]),
        ["version", "posted_videos", "health", "content_hashes"],
        "the root order must be the file's, not alphabetical: {written}"
    );
    assert_eq!(
        key_order(&written, &["health"]),
        [
            "platforms",
            "sources",
            "total_processed",
            "last_check",
            "last_wake_check"
        ],
        "the health section must keep the file's order: {written}"
    );
    assert_eq!(
        key_order(&written, &["posted_videos", "vid-1"]),
        [
            "source_url",
            "source_platform",
            "caption",
            "posted_to",
            "downloaded_at",
            "last_attempt",
            "content_hash"
        ],
        "the video record must keep the order the engine writes it in: {written}"
    );
    // The mutation still happened.
    let parsed: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(
        parsed["posted_videos"]["vid-1"]["posted_to"]["youtube"]["id"],
        "yt-1"
    );
    assert_eq!(parsed["content_hashes"]["hash-1"], "vid-1");
}

/// The health path: every `watch` tick and every `run` cycle calls
/// `update_health`, and it must not reorder the section it mutates.
#[test]
fn updating_health_keeps_the_files_own_key_order() {
    let temp = TempDir::new("order-health");
    let path = temp.path().join(STATE_FILE_NAME);
    std::fs::write(&path, SEEDED_STATE).unwrap();

    let mut manager = StateManager::open(temp.path()).unwrap();
    manager
        .update_health(|health| {
            health.total_processed = 7;
        })
        .unwrap();

    let written = read(&path);
    assert_eq!(
        key_order(&written, &["health"]),
        [
            "platforms",
            "sources",
            "total_processed",
            "last_check",
            "last_wake_check"
        ],
        "update_health must not reorder the section: {written}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(parsed["health"]["total_processed"], 7);
}

/// The schedule path: `schedule add` appends through `schedule::append`, and
/// every existing entry must keep its own key order.
#[test]
fn appending_a_schedule_entry_keeps_every_existing_entrys_order() {
    let temp = TempDir::new("order-schedule-append");
    let path = temp.path().join(SCHEDULE_FILE_NAME);
    // Deliberately not alphabetical, and not the order `new_entry` writes.
    std::fs::write(
        &path,
        r#"[{"id": "old", "video_path": "", "caption": "c", "scheduled_time": "2026-01-01T00:00:00+00:00", "timezone": "UTC", "platforms": ["youtube"], "status": "pending"}]"#,
    )
    .unwrap();

    let spec = xpst_state::schedule::NewEntry {
        id: "new".to_string(),
        operation_id: "op".to_string(),
        video_path: String::new(),
        caption: "c".to_string(),
        per_platform_captions: Vec::new(),
        platforms: vec!["youtube".to_string()],
        scheduled_time_utc: "2026-01-02T00:00:00+00:00".to_string(),
        timezone: "UTC".to_string(),
        created_at: "2026-01-01T00:00:00".to_string(),
        repeat_rule: None,
        content_type: None,
        media_paths: Vec::new(),
    };
    let entry = xpst_state::schedule::new_entry(&spec);
    xpst_state::schedule::append(temp.path(), entry, &|document| {
        xpst_config::output::python_pretty_json_utf8(document)
    })
    .unwrap();

    let written = read(&path);
    let entries: serde_json::Value = serde_json::from_str(&written).unwrap();
    let entries = entries.as_array().expect("a JSON array");
    assert_eq!(
        entries.len(),
        2,
        "the new entry must be appended: {written}"
    );
    let existing: Vec<&str> = entries[0]
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        existing,
        [
            "id",
            "video_path",
            "caption",
            "scheduled_time",
            "timezone",
            "platforms",
            "status"
        ],
        "the existing entry must keep its own order: {written}"
    );
}

/// The fire path: `claim_due` rewrites the whole store on every `schedule run`
/// tick, and must not reorder the entries it did not touch.
#[test]
fn claiming_a_due_entry_keeps_every_entrys_order() {
    let temp = TempDir::new("order-schedule-claim");
    let path = temp.path().join(SCHEDULE_FILE_NAME);
    std::fs::write(
        &path,
        r#"[{"id": "due", "video_path": "", "caption": "c", "scheduled_time": "2020-01-01T00:00:00+00:00", "timezone": "UTC", "platforms": ["youtube"], "status": "pending"}, {"id": "later", "video_path": "", "caption": "c", "scheduled_time": "2099-01-01T00:00:00+00:00", "timezone": "UTC", "platforms": ["youtube"], "status": "pending"}]"#,
    )
    .unwrap();

    let claimed = xpst_state::fire::claim_due(temp.path(), jiff::Timestamp::now()).unwrap();
    assert_eq!(claimed.len(), 1, "only the due entry is claimed");

    let written = read(&path);
    let parsed: serde_json::Value = serde_json::from_str(&written).unwrap();
    let entries = parsed.as_array().expect("a JSON array");
    assert_eq!(entries.len(), 2);
    for (index, id) in ["due", "later"].iter().enumerate() {
        let keys: Vec<&str> = entries[index]
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        // `claimed_at` is appended by the claim; everything the file carried
        // keeps its position ahead of it.
        assert_eq!(
            &keys[..7],
            [
                "id",
                "video_path",
                "caption",
                "scheduled_time",
                "timezone",
                "platforms",
                "status"
            ],
            "entry `{id}` lost its key order: {written}"
        );
    }
    assert_eq!(entries[0]["status"], "processing");
    assert_eq!(entries[1]["status"], "pending");
}
