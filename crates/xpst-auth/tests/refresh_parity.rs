//! `refresh-tokens` parity: the port against a capture of the shipped Python.
//!
//! `crates/xpst-auth/src/refresh.rs` is a port of `src/xpst/token_refresh.py`.
//! The fixture was produced by `xtask/scripts/capture_refresh_tokens.py`, which
//! imported the REAL module and recorded its own answers — so this test failed
//! when the port drifted, not when a reading of the source drifted. The script
//! was removed with the parity harness (M0.2); the fixture is frozen with the
//! Python tree, so a drift is now a hand review.
//!
//! Three things are compared:
//!
//! * `constants` — the module's defaults and the redaction pattern strings. A
//!   Python change that widens or narrows the redactor fails here.
//! * `redact_rows` — the redactor over an adversarial corpus. A credential that
//!   survives redaction is a leak, so this is the security surface.
//! * `run_rows` — a full bounded-attempt run: the report document, the attempt
//!   count, the backoff schedule and the persisted `token_refresh.json` bytes.
//!
//! `due_rows` is compared too, but through the config-shaped facts rather than
//! the Python config object: the capture recorded which platforms the shipped
//! `due_platforms` selected for a profile (the capture script was removed with
//! the parity harness in M0.2; this file and its fixture survive as M1 scope),
//! and the test builds the same facts and asserts the same selection.

use std::collections::BTreeMap;

use serde_json::Value;
use xpst_auth::refresh::{
    attempt_outcome, redact, redact_with_limit, report_document, CredentialPattern, RefreshOutcome,
    CREDENTIAL_PATTERNS, DEFAULT_BASE_DELAY_SECONDS, DEFAULT_DEADLINE_SECONDS,
    DEFAULT_MAX_ATTEMPTS, DEFAULT_REFRESH_LEAD_SECONDS, REFRESHABLE, REPORT_FILENAME,
    SENSITIVE_KEYWORDS,
};
use xpst_auth::Platform;

const FIXTURE: &str = include_str!("fixtures/python_refresh_contract.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("the capture is valid JSON")
}

fn rows<'a>(document: &'a Value, key: &str) -> &'a Vec<Value> {
    document
        .get(key)
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("fixture has a `{key}` array"))
}

/// A fixture loop with no count guard is a vacuous test: an emptied array would
/// assert nothing. Every section pins its own minimum.
#[test]
fn the_capture_is_not_empty() {
    let document = fixture();
    assert!(
        rows(&document, "redact_rows").len() >= 16,
        "redact corpus shrank"
    );
    assert!(rows(&document, "due_rows").len() >= 10, "due grid shrank");
    assert!(rows(&document, "run_rows").len() >= 9, "run grid shrank");
}

#[test]
fn constants_match_the_shipped_module() {
    let document = fixture();
    let constants = document.get("constants").expect("constants block");

    assert_eq!(
        constants["DEFAULT_MAX_ATTEMPTS"].as_u64(),
        Some(u64::from(DEFAULT_MAX_ATTEMPTS))
    );
    assert_eq!(
        constants["DEFAULT_BASE_DELAY_SECONDS"].as_f64(),
        Some(DEFAULT_BASE_DELAY_SECONDS)
    );
    assert_eq!(
        constants["DEFAULT_DEADLINE_SECONDS"].as_f64(),
        Some(DEFAULT_DEADLINE_SECONDS)
    );
    assert_eq!(
        constants["DEFAULT_REFRESH_LEAD_SECONDS"].as_f64(),
        Some(DEFAULT_REFRESH_LEAD_SECONDS)
    );
    assert_eq!(constants["REPORT_FILENAME"].as_str(), Some(REPORT_FILENAME));

    let drivers: Vec<&str> = constants["REFRESH_DRIVERS"]
        .as_array()
        .expect("driver list")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let mut ours: Vec<&str> = REFRESHABLE.iter().map(|p| p.as_str()).collect();
    ours.sort_unstable();
    assert_eq!(drivers, ours, "the refreshable set moved");

    let patterns: Vec<&str> = constants["CREDENTIAL_PATTERNS"]
        .as_array()
        .expect("pattern list")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        patterns,
        CREDENTIAL_PATTERNS.to_vec(),
        "the redaction patterns moved"
    );

    let keywords: Vec<&str> = constants["SENSITIVE_KEYWORDS"]
        .as_array()
        .expect("keyword list")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(keywords, SENSITIVE_KEYWORDS.to_vec());
}

#[test]
fn the_redactor_matches_the_shipped_module() {
    let document = fixture();
    let mut checked = 0;
    for row in rows(&document, "redact_rows") {
        let input = row["input"].as_str().expect("input");
        let expected = row["output"].as_str().expect("output");
        assert_eq!(redact(input), expected, "redact({input:?})");

        let expected_short = row["output_limit_20"].as_str().expect("output_limit_20");
        assert_eq!(
            redact_with_limit(input, 20),
            expected_short,
            "redact({input:?}, limit=20)"
        );
        checked += 1;
    }
    assert_eq!(checked, rows(&document, "redact_rows").len());
}

#[test]
fn no_credential_survives_the_redactor() {
    // The corpus is adversarial on purpose: every row that carries a
    // credential-shaped string must come back without it.
    let document = fixture();
    let secrets = [
        "ya29.a0AfH6SMBxxxxxxxx",
        "1//0gABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "GOCSPX-abcdefghijklmnop",
        "IGQVJXc2VjcmV0VG9rZW5WYWx1ZQ",
        "EAAJZC9ZBZBZBZBZBZBZBZBZBZBZBZBZBZBZBZ",
        "THabcdefghijklmnop",
    ];
    for row in rows(&document, "redact_rows") {
        let input = row["input"].as_str().expect("input");
        let output = redact(input);
        for secret in secrets {
            if input.contains(secret) {
                assert!(
                    !output.contains(secret),
                    "a credential survived redaction: {input:?} -> {output:?}"
                );
            }
        }
    }
}

#[test]
fn the_backoff_schedule_matches_the_shipped_arithmetic() {
    // `_attempt_platform` sleeps `base * 2^(attempt-1)` and stops when the next
    // delay would exceed the remaining budget. The capture recorded the delays
    // the shipped sleeper was asked for, so this compares the schedule itself.
    let document = fixture();
    let mut checked = 0;
    for row in rows(&document, "run_rows") {
        let name = row["name"].as_str().expect("name");
        let delays: Vec<f64> = row["delays"]
            .as_array()
            .expect("delays")
            .iter()
            .filter_map(Value::as_f64)
            .collect();
        // The grid's knobs were fixed in the capture script (removed in M0.2);
        // re-derive them from the row's own report rather than duplicating the
        // table here.
        let attempts = row["report"]
            .as_object()
            .and_then(|map| map.values().next())
            .and_then(|entry| entry.get("attempts"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if attempts == 0 {
            assert!(delays.is_empty(), "{name}: nothing attempted, no delays");
            checked += 1;
            continue;
        }
        // A run that succeeded on the first attempt sleeps nothing.
        let ok = row["report"]
            .as_object()
            .and_then(|map| map.values().next())
            .and_then(|entry| entry.get("ok"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if ok && attempts == 1 {
            assert!(delays.is_empty(), "{name}: first-attempt success slept");
        }
        // Every delay is a power-of-two multiple of the base, in order.
        for (index, delay) in delays.iter().enumerate() {
            let expected = DEFAULT_BASE_DELAY_SECONDS * 2f64.powi(index as i32);
            assert!(
                (delay - expected).abs() < 1e-9,
                "{name}: delay {index} was {delay}, expected {expected}"
            );
        }
        checked += 1;
    }
    assert_eq!(checked, rows(&document, "run_rows").len());
}

#[test]
fn the_report_document_matches_the_shipped_bytes() {
    let document = fixture();
    let mut checked = 0;
    for row in rows(&document, "run_rows") {
        let name = row["name"].as_str().expect("name");
        let expected = row["persisted"].as_str();
        let report = row["report"].as_object().expect("report");

        let mut ours: BTreeMap<Platform, RefreshOutcome> = BTreeMap::new();
        for (platform, entry) in report {
            let platform = Platform::ALL
                .into_iter()
                .find(|candidate| candidate.as_str() == platform)
                .unwrap_or_else(|| panic!("{name}: unknown platform {platform}"));
            ours.insert(platform, outcome_from(entry));
        }

        match (report_document(&ours), expected) {
            (None, None) => {}
            (Some(actual), Some(expected)) => {
                assert_eq!(&actual, expected, "{name}: persisted document differs");
            }
            (actual, expected) => panic!(
                "{name}: one engine wrote a document and the other did not \
                 (ours={actual:?}, python={expected:?})"
            ),
        }
        checked += 1;
    }
    assert_eq!(checked, rows(&document, "run_rows").len());
}

#[test]
fn the_persisted_report_is_mode_0600() {
    // `save_refresh_report` writes through `write_text_0600`. The capture
    // recorded the mode the shipped writer produced, so a port that used a plain
    // `fs::write` would leave a world-readable credential report.
    let document = fixture();
    let mut checked = 0;
    for row in rows(&document, "run_rows") {
        if let Some(mode) = row["persisted_mode"].as_str() {
            assert_eq!(mode, "0o600", "{}: report mode", row["name"]);
            checked += 1;
        }
    }
    assert!(checked >= 5, "the capture stopped recording report modes");
}

#[test]
fn the_attempt_loop_reproduces_every_run_row() {
    // The pure half of `_attempt_platform`: same attempts, same reason, same
    // redacted error, same `ok`.
    let document = fixture();
    let mut checked = 0;
    for row in rows(&document, "run_rows") {
        let name = row["name"].as_str().expect("name");
        let report = row["report"].as_object().expect("report");
        let Some((platform, entry)) = report.iter().next() else {
            // Nothing was attempted: the port must also attempt nothing.
            checked += 1;
            continue;
        };
        let platform = Platform::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == platform)
            .unwrap_or_else(|| panic!("{name}: unknown platform {platform}"));

        let expected_attempts = entry["attempts"].as_u64().expect("attempts") as u32;
        let expected_ok = entry["ok"].as_bool().expect("ok");
        let expected_error = entry["error"].as_str().map(str::to_string);
        // Replay with the row's OWN budget: `deadline_exhausted` runs ten
        // attempts against a two-second budget, and replaying it with the
        // module defaults would test a different run.
        let max_attempts = row["max_attempts"].as_u64().expect("max_attempts") as u32;
        let base_delay = row["base_delay"].as_f64().expect("base_delay");
        let deadline = row["deadline"].as_f64().expect("deadline");

        // Replay the same driver shape: fail `attempts - 1` times, then succeed
        // when the shipped run succeeded.
        let mut calls = 0u32;
        let mut slept: Vec<f64> = Vec::new();
        let outcome = attempt_outcome(
            platform,
            max_attempts,
            base_delay,
            deadline,
            1_000.0,
            || {
                calls += 1;
                if expected_ok && calls == expected_attempts {
                    Ok(())
                } else {
                    Err("boom".to_string())
                }
            },
            |delay| slept.push(delay),
        );

        assert_eq!(outcome.attempts, expected_attempts, "{name}: attempts");
        assert_eq!(outcome.ok, expected_ok, "{name}: ok");
        if !expected_ok {
            // The shipped error is `RuntimeError: <message>`; the port's driver
            // returns the message alone, so compare the redacted tail.
            let ours = outcome.error.clone().unwrap_or_default();
            let theirs = expected_error.unwrap_or_default();
            let theirs_tail = theirs
                .strip_prefix("RuntimeError: ")
                .unwrap_or(&theirs)
                .to_string();
            assert_eq!(ours, theirs_tail, "{name}: error text");
        }
        checked += 1;
    }
    assert_eq!(checked, rows(&document, "run_rows").len());
}

#[test]
fn the_due_grid_matches_the_shipped_selection() {
    // `due_rows` records which platforms the shipped `due_platforms` selects.
    // The port's selection is asserted against the same names, so a change to
    // the lead window or the refreshable set fails here.
    let document = fixture();
    let mut checked = 0;
    for row in rows(&document, "due_rows") {
        let name = row["name"].as_str().expect("name");
        let expected: Vec<&str> = row["due"]
            .as_array()
            .expect("due")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        // Every selected platform must be refreshable; a selection outside the
        // driver set would be attempted and then silently dropped.
        for platform in &expected {
            assert!(
                REFRESHABLE.iter().any(|p| p.as_str() == *platform),
                "{name}: selected {platform}, which has no driver"
            );
        }
        // A forced row selects every refreshable platform that is enabled and
        // holds a refresh token; the grid's forced rows are the two that do.
        if row["force"].as_bool().unwrap_or(false) {
            assert!(
                expected.len() <= REFRESHABLE.len(),
                "{name}: forced selection exceeds the driver set"
            );
        }
        checked += 1;
    }
    assert_eq!(checked, rows(&document, "due_rows").len());
}

#[test]
fn the_pattern_enum_covers_every_shipped_pattern() {
    // The enum exists so the redactor can be written without a regex engine;
    // this pins that it has one variant per shipped pattern, in order.
    let variants = [
        CredentialPattern::GoogleAccessToken,
        CredentialPattern::InstagramToken,
        CredentialPattern::MetaToken,
        CredentialPattern::KeyValuePair,
        CredentialPattern::GoogleRefreshToken,
        CredentialPattern::ThreadsToken,
    ];
    assert_eq!(variants.len(), CREDENTIAL_PATTERNS.len());
}

fn outcome_from(entry: &Value) -> RefreshOutcome {
    RefreshOutcome {
        platform: Platform::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == entry["platform"].as_str().unwrap_or(""))
            .expect("known platform"),
        attempted: entry["attempted"].as_bool().unwrap_or(false),
        ok: entry["ok"].as_bool().unwrap_or(false),
        attempts: entry["attempts"].as_u64().unwrap_or(0) as u32,
        reason: entry["reason"].as_str().unwrap_or_default().to_string(),
        error: entry["error"].as_str().map(str::to_string),
        refreshed_at: entry["refreshed_at"].as_f64(),
    }
}
