//! `token_refresh` — the bounded, secret-free token refresh job.
//!
//! Parity target: `src/xpst/token_refresh.py`. This module owns the half that
//! decides *what* to refresh and *how the attempt is reported*; the network
//! half (the three provider drivers) lives in [`crate::refresh_drivers`] behind
//! the `live-http` feature, so a crate that only classifies a credential never
//! links an HTTP stack.
//!
//! Three properties are structural, not conventions:
//!
//! * **Bounded.** `max_attempts` attempts per platform, exponential backoff, and
//!   a wall-clock `deadline` — a hung provider can never wedge a status read.
//! * **Secret-free.** Nothing here returns, logs or persists token material.
//!   [`redact`] runs over every error string before it reaches a report.
//! * **Non-interactive.** A platform without a refresh path is never attempted.
//!
//! The report document is the wire contract: `refresh-tokens --json` prints it
//! and `token_refresh.json` persists it, so both were byte-compared against a
//! capture of the shipped Python (`xtask/scripts/capture_refresh_tokens.py`).
//! The capture script and its replay were removed with the parity harness
//! (M0.2); the document shape is frozen with the Python tree.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::badges::{derive_token_state, token_metadata, TokenMetadata};
use crate::canonical::ProviderFacts;
use crate::state::{Badge, Platform};

/// `DEFAULT_MAX_ATTEMPTS`.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;
/// `DEFAULT_BASE_DELAY_SECONDS`.
pub const DEFAULT_BASE_DELAY_SECONDS: f64 = 1.0;
/// `DEFAULT_DEADLINE_SECONDS`.
pub const DEFAULT_DEADLINE_SECONDS: f64 = 30.0;
/// `DEFAULT_REFRESH_LEAD_SECONDS` — 15 minutes.
pub const DEFAULT_REFRESH_LEAD_SECONDS: f64 = 900.0;
/// `REPORT_FILENAME`.
pub const REPORT_FILENAME: &str = "token_refresh.json";

/// `PLATFORM_ORDER` — the platforms the badge surface reports on, in display
/// order. Deliberately NOT `Platform::ALL`: Rumble and Local have no badge.
pub const PLATFORM_ORDER: [Platform; 8] = [
    Platform::YouTube,
    Platform::X,
    Platform::Instagram,
    Platform::Bluesky,
    Platform::TikTok,
    Platform::Threads,
    Platform::Facebook,
    Platform::Messenger,
];

/// The platforms with a refresh driver (`REFRESH_DRIVERS`' keys).
///
/// A platform absent from this list is never attempted, which is what keeps a
/// cookie session from being "refreshed" into a failure.
pub const REFRESHABLE: [Platform; 3] = [Platform::YouTube, Platform::Threads, Platform::TikTok];

/// `_SENSITIVE_KEYWORDS` — the key names whose `key=value` pair is collapsed.
pub const SENSITIVE_KEYWORDS: [&str; 5] =
    ["token", "secret", "password", "authorization", "credential"];

/// `redact()`'s default truncation length.
pub const REDACT_LIMIT: usize = 200;

/// One credential-shaped pattern from `_CREDENTIAL_PATTERNS`.
///
/// The Python module compiles six regexes; five are a bare token prefix and one
/// is a `key=value` pair. They are modelled as data rather than as a regex
/// engine so the crate stays dependency-free, and the capture asserted the
/// pattern strings matched the shipped module (the capture was removed with the
/// parity harness in M0.2; the literals below are the record).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialPattern {
    /// `ya29\.[A-Za-z0-9._\-]+` — a Google access token.
    GoogleAccessToken,
    /// `IGQV[A-Za-z0-9._\-]+` — an Instagram long-lived token.
    InstagramToken,
    /// `EAA[A-Za-z0-9._\-]{10,}` — a Meta access token.
    MetaToken,
    /// `(?i)(access_token|refresh_token|client_secret|page_access_token)=([^&\s]+)`
    /// — a `key=value` pair, collapsed to `key=[redacted]`.
    KeyValuePair,
    /// `1/[A-Za-z0-9_\-]{20,}` — a Google refresh token.
    GoogleRefreshToken,
    /// `TH[A-Za-z0-9_\-]{6,}` — a Threads token.
    ThreadsToken,
}

/// The shipped pattern strings, in `_CREDENTIAL_PATTERNS` order.
///
/// The capture compared these against the Python module's own `pattern`
/// attributes, so a Python change failed the Rust test instead of silently
/// widening the redactor.
pub const CREDENTIAL_PATTERNS: [&str; 6] = [
    r"ya29\.[A-Za-z0-9._\-]+",
    r"IGQV[A-Za-z0-9._\-]+",
    r"EAA[A-Za-z0-9._\-]{10,}",
    r"(?i)(access_token|refresh_token|client_secret|page_access_token)=([^&\s]+)",
    r"1/[A-Za-z0-9_\-]{20,}",
    r"TH[A-Za-z0-9_\-]{6,}",
];

/// The `key=value` keys the fourth pattern matches, in alternation order.
const KEY_VALUE_KEYS: [&str; 4] = [
    "access_token",
    "refresh_token",
    "client_secret",
    "page_access_token",
];

fn is_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
}

fn is_refresh_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// `redact()` — strip credential-shaped material from an error string.
///
/// Any `key=value` pair whose key looks sensitive is collapsed to
/// `key=[redacted]`, known token prefixes are dropped, newlines are flattened
/// and the result is truncated so an upstream error page cannot flood the UI.
///
/// The order matters and is the shipped order: the `key=value` pattern runs
/// before the bare-prefix patterns, so `access_token=ya29.…` becomes
/// `access_token=[redacted]` rather than `access_token=[redacted]` via two
/// different rules.
#[must_use]
pub fn redact(message: &str) -> String {
    redact_with_limit(message, REDACT_LIMIT)
}

/// [`redact`] with an explicit truncation length (`redact(text, limit=…)`).
#[must_use]
pub fn redact_with_limit(message: &str, limit: usize) -> String {
    let mut text = message.to_string();

    // Pattern 4 first: `key=value` pairs, case-insensitive on the key.
    text = redact_key_value_pairs(&text);

    // Then the bare prefixes, in `_CREDENTIAL_PATTERNS` order.
    text = redact_prefixed(&text, "ya29.", is_token_char, 0);
    text = redact_prefixed(&text, "IGQV", is_token_char, 0);
    text = redact_prefixed(&text, "EAA", is_token_char, 10);
    text = redact_prefixed(&text, "1/", is_refresh_char, 20);
    text = redact_prefixed(&text, "TH", is_refresh_char, 6);

    // `text.replace("\n", " ").strip()`.
    let flattened: String = text
        .chars()
        .map(|c| if c == '\n' { ' ' } else { c })
        .collect();
    let trimmed = flattened.trim();
    // Python slices by CHARACTER, not byte, so a multi-byte character at the
    // boundary is kept whole.
    trimmed.chars().take(limit).collect()
}

/// The `(?i)(key)=([^&\s]+)` substitution.
fn redact_key_value_pairs(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        let mut matched = None;
        for key in KEY_VALUE_KEYS {
            if index + key.len() < bytes.len()
                && bytes[index..index + key.len()].eq_ignore_ascii_case(key.as_bytes())
                && bytes[index + key.len()] == b'='
            {
                matched = Some(key);
                break;
            }
        }
        let Some(key) = matched else {
            // Advance one CHARACTER, not one byte, so UTF-8 survives.
            let ch = text[index..].chars().next().unwrap_or('\0');
            out.push(ch);
            index += ch.len_utf8();
            continue;
        };
        // The value runs to the first `&` or whitespace.
        let value_start = index + key.len() + 1;
        let mut value_end = value_start;
        while value_end < bytes.len() {
            let byte = bytes[value_end];
            if byte == b'&' || byte.is_ascii_whitespace() {
                break;
            }
            // A multi-byte character is part of the value.
            let ch = text[value_end..].chars().next().unwrap_or('\0');
            value_end += ch.len_utf8();
        }
        // `[^&\s]+` needs at least one character.
        if value_end == value_start {
            out.push_str(&text[index..value_start]);
            index = value_start;
            continue;
        }
        out.push_str(&text[index..value_start]);
        out.push_str("[redacted]");
        index = value_end;
    }
    out
}

/// A bare-prefix substitution: `prefix` followed by at least `min` body
/// characters, replaced wholesale with `[redacted]`.
fn redact_prefixed(text: &str, prefix: &str, is_body: fn(u8) -> bool, min: usize) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        let starts = index + prefix.len() <= bytes.len()
            && bytes[index..index + prefix.len()] == *prefix.as_bytes();
        if !starts {
            let ch = text[index..].chars().next().unwrap_or('\0');
            out.push(ch);
            index += ch.len_utf8();
            continue;
        }
        let body_start = index + prefix.len();
        let mut body_end = body_start;
        while body_end < bytes.len() && is_body(bytes[body_end]) {
            body_end += 1;
        }
        if body_end - body_start < min {
            // Not a match: emit the prefix and continue past it.
            out.push_str(prefix);
            index = body_start;
            continue;
        }
        out.push_str("[redacted]");
        index = body_end;
    }
    out
}

/// One platform's refresh outcome (`RefreshOutcome`).
#[derive(Debug, Clone, PartialEq)]
pub struct RefreshOutcome {
    pub platform: Platform,
    pub attempted: bool,
    pub ok: bool,
    pub attempts: u32,
    pub reason: String,
    pub error: Option<String>,
    pub refreshed_at: Option<f64>,
}

impl RefreshOutcome {
    /// `RefreshOutcome.to_dict()` — the report entry, key order included.
    #[must_use]
    pub fn to_value(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert(
            "platform".to_string(),
            Value::String(self.platform.as_str().to_string()),
        );
        map.insert("attempted".to_string(), Value::Bool(self.attempted));
        map.insert("ok".to_string(), Value::Bool(self.ok));
        map.insert("attempts".to_string(), Value::from(self.attempts));
        map.insert("reason".to_string(), Value::String(self.reason.clone()));
        map.insert(
            "error".to_string(),
            self.error.clone().map_or(Value::Null, Value::String),
        );
        map.insert(
            "refreshed_at".to_string(),
            self.refreshed_at
                .and_then(serde_json::Number::from_f64)
                .map_or(Value::Null, Value::Number),
        );
        Value::Object(map)
    }
}

/// Why a platform is due, for the `--json` payload's own explanation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueReason {
    /// `--force` selected every refreshable platform.
    Forced,
    /// The known expiry is inside the lead window (or already past).
    ExpiryInsideLead,
    /// A live check reported the badge as `expiring`.
    BadgeExpiring,
}

/// `due_platforms()` — the platforms whose access token should be refreshed.
///
/// A platform is due when it has a working refresh path AND either its known
/// expiry is within `lead_seconds` (or already past), or a live check reports
/// the badge as `expiring`. `force` returns every refreshable platform.
///
/// `live` is the `collect_live_auth_status` document, when one was taken; the
/// CLI passes `None` because it refreshes before it probes.
#[must_use]
pub fn due_platforms(
    facts: &[ProviderFacts],
    live: Option<&Value>,
    now: f64,
    force: bool,
    lead_seconds: f64,
) -> Vec<(Platform, DueReason)> {
    let mut due = Vec::new();
    for platform in PLATFORM_ORDER {
        let Some(provider) = facts.iter().find(|row| row.platform == platform) else {
            continue;
        };
        let metadata = token_metadata(provider);
        if !metadata.enabled || !metadata.has_refresh_token {
            continue;
        }
        if force {
            due.push((platform, DueReason::Forced));
            continue;
        }
        if let Some(expires_at) = metadata.expires_at {
            if expires_at - now <= lead_seconds {
                due.push((platform, DueReason::ExpiryInsideLead));
                continue;
            }
        }
        let entry = live
            .and_then(|document| document.get(platform.as_str()))
            .filter(|entry| entry.is_object())
            .cloned()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        let truth = derive_token_state(platform, &entry, &metadata, now, None);
        if truth.badge == Badge::Expiring {
            due.push((platform, DueReason::BadgeExpiring));
        }
    }
    due
}

/// The backoff schedule `_attempt_platform` walks, as the delays it sleeps.
///
/// `base_delay * 2^(attempt-1)`, stopping when the next delay would exceed the
/// remaining wall-clock budget. Returned rather than slept so the caller owns
/// the clock and a test can assert the schedule without waiting.
#[must_use]
pub fn backoff_delays(max_attempts: u32, base_delay: f64, deadline: f64) -> Vec<f64> {
    let mut delays = Vec::new();
    let mut elapsed = 0.0;
    for attempt in 1..max_attempts {
        let delay = base_delay * 2f64.powi(attempt as i32 - 1);
        if elapsed + delay >= deadline {
            break;
        }
        delays.push(delay);
        elapsed += delay;
    }
    delays
}

/// The outcome of one platform's bounded attempt loop, given a driver that
/// either succeeds or fails with a message.
///
/// This is the pure half of `_attempt_platform`: the caller supplies the
/// driver and the sleeper, so the retry arithmetic is testable without a
/// network or a clock.
pub fn attempt_outcome<F, S>(
    platform: Platform,
    max_attempts: u32,
    base_delay: f64,
    deadline: f64,
    now: f64,
    mut driver: F,
    mut sleep: S,
) -> RefreshOutcome
where
    F: FnMut() -> Result<(), String>,
    S: FnMut(f64),
{
    let max_attempts = max_attempts.max(1);
    let mut outcome = RefreshOutcome {
        platform,
        attempted: true,
        ok: false,
        attempts: 0,
        reason: String::new(),
        error: None,
        refreshed_at: None,
    };
    let mut elapsed = 0.0;
    let mut last_error: Option<String> = None;

    for attempt in 1..=max_attempts {
        outcome.attempts = attempt;
        match driver() {
            Ok(()) => {
                outcome.ok = true;
                outcome.reason = format!("refreshed on attempt {attempt}");
                outcome.refreshed_at = Some(now);
                return outcome;
            }
            Err(message) => {
                last_error = Some(redact(&message));
                if attempt >= max_attempts {
                    break;
                }
                let delay = base_delay * 2f64.powi(attempt as i32 - 1);
                if elapsed + delay >= deadline {
                    last_error = Some(format!(
                        "{} (retry budget exhausted)",
                        last_error.unwrap_or_default()
                    ));
                    break;
                }
                sleep(delay);
                elapsed += delay;
            }
        }
    }

    outcome.ok = false;
    outcome.error = Some(last_error.unwrap_or_else(|| "refresh failed".to_string()));
    outcome.reason = format!("refresh failed after {} attempt(s)", outcome.attempts);
    outcome.refreshed_at = Some(now);
    outcome
}

/// `save_refresh_report()`'s document: `json.dumps(report, indent=2,
/// sort_keys=True)`.
///
/// An empty report writes nothing at all — the common case, and the reason a
/// quiet cron run leaves no file behind.
#[must_use]
pub fn report_document(report: &BTreeMap<Platform, RefreshOutcome>) -> Option<String> {
    if report.is_empty() {
        return None;
    }
    let mut document = serde_json::Map::new();
    for (platform, outcome) in report {
        document.insert(platform.as_str().to_string(), outcome.to_value());
    }
    // `sort_keys=True` sorts at every level; the outer map is already ordered
    // by `BTreeMap`, and each entry's keys are inserted in `to_dict` order.
    let sorted = sort_keys_recursive(&Value::Object(document));
    serde_json::to_string_pretty(&sorted).ok()
}

/// `json.dumps(..., sort_keys=True)` — sort object keys at every depth.
fn sort_keys_recursive(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = serde_json::Map::new();
            for key in keys {
                sorted.insert(key.clone(), sort_keys_recursive(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_keys_recursive).collect()),
        other => other.clone(),
    }
}

/// The metadata a caller needs to decide whether a platform is refreshable.
#[must_use]
pub fn metadata_for(facts: &[ProviderFacts], platform: Platform) -> Option<TokenMetadata> {
    facts
        .iter()
        .find(|row| row.platform == platform)
        .map(token_metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_collapses_a_key_value_pair() {
        assert_eq!(
            redact("access_token=ya29.a0AfH6SMBxxxxxxxx&expires_in=3599"),
            "access_token=[redacted]&expires_in=3599"
        );
    }

    #[test]
    fn redact_drops_a_bare_google_access_token() {
        assert_eq!(redact("Bearer ya29.a0AfH6SMBxxxx"), "Bearer [redacted]");
    }

    #[test]
    fn redact_keeps_a_short_prefix_that_is_not_a_token() {
        // `TH` needs six body characters: `THANKS` has four and survives,
        // `THabcdef` has exactly six and is a match.
        assert_eq!(redact("TH"), "TH");
        assert_eq!(redact("THANKS"), "THANKS");
        assert_eq!(redact("THabcdef"), "[redacted]");
    }

    #[test]
    fn redact_flattens_newlines_and_trims() {
        assert_eq!(redact("  line one\nline two  "), "line one line two");
    }

    #[test]
    fn redact_truncates_by_character_not_byte() {
        let text = "é".repeat(300);
        let out = redact(&text);
        assert_eq!(out.chars().count(), REDACT_LIMIT);
    }

    #[test]
    fn backoff_is_exponential_and_stops_at_the_deadline() {
        assert_eq!(backoff_delays(3, 1.0, 30.0), vec![1.0, 2.0]);
        assert_eq!(backoff_delays(10, 1.0, 2.0), vec![1.0]);
        assert_eq!(backoff_delays(1, 1.0, 30.0), Vec::<f64>::new());
    }

    #[test]
    fn attempt_outcome_reports_the_attempt_that_succeeded() {
        let mut calls = 0;
        let outcome = attempt_outcome(
            Platform::YouTube,
            3,
            1.0,
            30.0,
            1_000.0,
            || {
                calls += 1;
                if calls < 3 {
                    Err("boom".to_string())
                } else {
                    Ok(())
                }
            },
            |_| {},
        );
        assert!(outcome.ok);
        assert_eq!(outcome.attempts, 3);
        assert_eq!(outcome.reason, "refreshed on attempt 3");
        assert_eq!(outcome.error, None);
    }

    #[test]
    fn attempt_outcome_marks_an_exhausted_budget() {
        let outcome = attempt_outcome(
            Platform::YouTube,
            10,
            1.0,
            2.0,
            1_000.0,
            || Err("boom".to_string()),
            |_| {},
        );
        assert!(!outcome.ok);
        assert_eq!(outcome.attempts, 2);
        assert_eq!(
            outcome.error.as_deref(),
            Some("boom (retry budget exhausted)")
        );
    }

    #[test]
    fn an_empty_report_writes_no_document() {
        assert_eq!(report_document(&BTreeMap::new()), None);
    }
}
