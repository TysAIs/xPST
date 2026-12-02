//! The forward-looking credential watchdog (`xpst.credential_health`).
//!
//! `token_state` marks a credential `expiring` only inside a 24-hour window.
//! For a credential xPST renews by itself that is correct — the background
//! refresh handles it. For one ONLY THE HUMAN can renew (an Instagram session,
//! a Meta long-lived token with no refresh path) 24 hours is too late: the first
//! symptom is a post that failed. So this report applies a *reauth horizon*
//! (7 days by default) to the credentials a human must act on, and leaves the
//! 24-hour window alone for the ones xPST can renew unattended.
//!
//! Three honesty rules, the same non-negotiables as the rest of the auth
//! surface:
//!
//! * **Never invent a deadline.** A provider that reports no expiry is
//!   `unverifiable`: the report says it cannot warn ahead of time and points at
//!   a live check, instead of guessing a date.
//! * **Never call a credential fine because a file exists.** Every judgement is
//!   derived from a live-probe badge.
//! * **`needs_attention` only contains things a human can act on**, ordered by
//!   urgency; everything else is explicitly bucketed so a surface cannot
//!   silently drop it.
//!
//! Nothing here performs I/O or reads a clock: the caller supplies the canonical
//! entries and `now`.

use serde_json::{Map, Value};

use crate::badges::PLATFORM_ORDER;
use crate::state::TokenState;

/// Default lead time for credentials only a human can renew.
pub const ATTENTION_HORIZON_DAYS: i64 = 7;

/// Live-probe states that mean "a human has to do something".
const ATTENTION_STATES: [TokenState; 2] =
    [TokenState::ExpiredUnrefreshable, TokenState::Unconfigured];

/// States that are not an account to maintain and must never be nagged about.
const NOT_A_CREDENTIAL_STATES: [TokenState; 2] = [TokenState::Disabled, TokenState::SourceOnly];

/// `_humanize_seconds`: `5d 3h`, `42m`, `2h`.
fn humanize_seconds(total: f64) -> String {
    let seconds = total.max(0.0) as i64;
    let (days, rem) = (seconds / 86_400, seconds % 86_400);
    let (hours, rem) = (rem / 3600, rem % 3600);
    let minutes = rem / 60;
    if days != 0 {
        return if hours == 0 {
            format!("{days}d")
        } else {
            format!("{days}d {hours}h")
        };
    }
    if hours != 0 {
        return if minutes == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {minutes}m")
        };
    }
    format!("{minutes}m")
}

/// `_iso()`: `time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(ts))`.
///
/// Whole seconds and no fraction — deliberately NOT
/// [`crate::badges::iso_timestamp`], which renders microseconds. The two
/// functions are different in the shipped engine and the payloads differ.
fn iso(ts: Option<f64>) -> Option<String> {
    let ts = ts?;
    if !ts.is_finite() {
        return None;
    }
    let seconds = ts.floor() as i64;
    let stamp = jiff::Timestamp::from_second(seconds).ok()?;
    Some(stamp.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// `_as_float`: a bool is not a number, an int/float is.
fn as_float(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Bool(_) => None,
        Value::Number(number) => number.as_f64(),
        _ => None,
    }
}

/// `round(value, 2)` — Python's correctly-rounded decimal conversion of the
/// binary double, which is what `{:.2}` does too (and what `(x*100).round()`
/// does NOT: that is half-away-from-zero and disagrees on values like 2.675).
fn round2(value: f64) -> f64 {
    format!("{value:.2}").parse::<f64>().unwrap_or(value)
}

/// One entry of the report.
struct Entry {
    platform: String,
    state: String,
    badge: String,
    badge_label: Value,
    auto_refresh: bool,
    expires_at: Option<f64>,
    expires_in_seconds: Option<f64>,
    session_age_days: Value,
    action: Value,
    reason: Value,
    bucket: &'static str,
    attention: Option<String>,
}

impl Entry {
    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("platform".to_string(), Value::String(self.platform.clone()));
        map.insert("state".to_string(), Value::String(self.state.clone()));
        map.insert("badge".to_string(), Value::String(self.badge.clone()));
        map.insert("badge_label".to_string(), self.badge_label.clone());
        map.insert("auto_refresh".to_string(), Value::Bool(self.auto_refresh));
        map.insert(
            "expires_at".to_string(),
            self.expires_at.map_or(Value::Null, number),
        );
        map.insert(
            "expires_at_iso".to_string(),
            iso(self.expires_at).map_or(Value::Null, Value::String),
        );
        map.insert(
            "expires_in_seconds".to_string(),
            self.expires_in_seconds.map_or(Value::Null, number),
        );
        map.insert(
            "days_left".to_string(),
            self.expires_in_seconds
                .map_or(Value::Null, |seconds| number(round2(seconds / 86_400.0))),
        );
        map.insert(
            "session_age_days".to_string(),
            self.session_age_days.clone(),
        );
        map.insert("action".to_string(), self.action.clone());
        map.insert("reason".to_string(), self.reason.clone());
        map.insert("bucket".to_string(), Value::String(self.bucket.to_string()));
        map.insert(
            "attention".to_string(),
            self.attention.clone().map_or(Value::Null, Value::String),
        );
        Value::Object(map)
    }
}

fn number(value: f64) -> Value {
    serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
}

/// `build_credential_health()`: canonical auth-status entries → the report.
///
/// `canonical` is the mapping [`crate::canonical::build_canonical_status`]
/// produced (platform → entry). Entries missing badge fields are still
/// reported, never assumed healthy.
#[must_use]
pub fn build_credential_health(canonical: &[(String, Value)], now: f64) -> Value {
    build_credential_health_with(canonical, now, ATTENTION_HORIZON_DAYS)
}

/// [`build_credential_health`] with the horizon supplied.
#[must_use]
pub fn build_credential_health_with(
    canonical: &[(String, Value)],
    now: f64,
    reauth_horizon_days: i64,
) -> Value {
    let horizon_seconds = reauth_horizon_days as f64 * 86_400.0;
    let mut entries: Vec<Entry> = Vec::with_capacity(canonical.len());

    for (platform, raw) in canonical {
        let entry = raw.as_object();
        let field = |key: &str| entry.and_then(|map| map.get(key));
        let state = field("token_state")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let badge = field("badge")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let expires_at = as_float(field("expires_at"));
        let mut expires_in = as_float(field("expires_in_seconds"));
        if expires_in.is_none() {
            if let Some(expires_at) = expires_at {
                expires_in = Some(expires_at - now);
            }
        }
        let auto_refresh = field("auto_refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut item = Entry {
            platform: platform.clone(),
            state: if state.is_empty() {
                "unknown".to_string()
            } else {
                state.clone()
            },
            badge,
            badge_label: field("badge_label").cloned().unwrap_or(Value::Null),
            auto_refresh,
            expires_at,
            expires_in_seconds: expires_in,
            session_age_days: field("session_age_days").cloned().unwrap_or(Value::Null),
            action: field("badge_action").cloned().unwrap_or(Value::Null),
            reason: field("badge_reason").cloned().unwrap_or(Value::Null),
            bucket: "ok",
            attention: None,
        };

        let parsed = TokenState::parse(&state);
        if parsed.is_some_and(|state| NOT_A_CREDENTIAL_STATES.contains(&state)) {
            item.bucket = "not_applicable";
            if parsed == Some(TokenState::Disabled) {
                // Disabled means "not posting here today" — it does not mean
                // "the stored credential is fine". When a local probe of the
                // stored credential ran and failed, the first post after the
                // provider is re-enabled would fail with nothing having warned.
                // It is not in `needs_attention` because it blocks nothing
                // today; it is named in its own bucket so a surface cannot
                // silently drop it.
                let probe = field("details")
                    .and_then(|details| details.get("stored_credential"))
                    .and_then(Value::as_object);
                if let Some(probe) = probe {
                    let checked = probe.get("checked").and_then(Value::as_bool) == Some(true);
                    let alive = probe.get("alive").and_then(Value::as_bool) == Some(true);
                    if checked && !alive {
                        item.bucket = "disabled_but_dead";
                        let mut reason = probe
                            .get("error")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                            .unwrap_or("the stored credential fails a live check")
                            .to_string();
                        if reason.chars().count() > 160 {
                            reason = reason.chars().take(157).collect::<String>();
                            reason = format!("{}…", reason.trim_end());
                        }
                        item.attention = Some(format!(
                            "{platform} is disabled, but its stored credential is dead ({reason}). \
                             The first post after you enable it will fail — run `xpst connect \
                             {platform}` first."
                        ));
                    }
                }
            }
        } else if !PLATFORM_ORDER
            .iter()
            .any(|known| known.as_str() == platform.as_str())
        {
            // The local file source (and any future catalog entry) is not an
            // account: there is nothing to renew, so it must not appear in a
            // list of credentials a human has to maintain.
            item.bucket = "not_applicable";
            item.attention = Some("not an account surface (source/catalog only)".to_string());
        } else if state.is_empty() || parsed == Some(TokenState::Unknown) {
            // Nothing was proven: no badge, a stale probe, or an inconclusive
            // transport failure. Not "fine", and not a deadline either.
            item.bucket = "unverifiable";
            item.attention = Some(
                "not verified by a live check — xPST cannot warn ahead of time until one runs"
                    .to_string(),
            );
        } else if parsed.is_some_and(|state| ATTENTION_STATES.contains(&state)) {
            item.bucket = "needs_attention";
            item.attention = Some("expired or unconfigured — reconnect now".to_string());
        } else if parsed == Some(TokenState::Expiring) && !auto_refresh {
            // Live probe passed, but this credential dies and only the human can
            // replace it: this is the case the watchdog exists for.
            if expires_in.is_some_and(|expires_in| expires_in <= horizon_seconds) {
                item.bucket = "needs_attention";
                item.attention = Some(format!(
                    "expires in {} and there is no automatic refresh",
                    humanize_seconds(expires_in.unwrap_or_default())
                ));
            }
        } else if matches!(parsed, Some(TokenState::Expiring) | Some(TokenState::Valid)) {
            if expires_in.is_none() {
                // A passing probe with no reported expiry: honest to say we
                // cannot see the deadline, and to say what would show it.
                item.bucket = "unverifiable";
                item.attention = Some(
                    "provider reports no expiry — xPST cannot predict this one; `xpst health` \
                     proves it is alive right now"
                        .to_string(),
                );
            } else if auto_refresh && expires_in.is_some_and(|e| e <= horizon_seconds) {
                item.attention = Some(format!(
                    "access token expires in {} — xPST refreshes it automatically",
                    humanize_seconds(expires_in.unwrap_or_default())
                ));
            }
        } else {
            item.bucket = "unverifiable";
            // `f"unrecognised token state {state!r}"` — Python's repr of a str is
            // single-quoted, which is NOT Rust's `{:?}` (double quotes).
            item.attention = Some(format!(
                "unrecognised token state '{}'",
                state.replace('\'', "\\'")
            ));
        }

        entries.push(item);
    }

    // Order by urgency: known deadlines first (soonest first), then the ones
    // already broken, then platforms without a readable deadline.
    let mut needs_attention: Vec<&Entry> = entries
        .iter()
        .filter(|entry| entry.bucket == "needs_attention")
        .collect();
    // `_sort_key` returns `(0, float(days), platform)` when `days_left` is
    // known and `(1, 0.0, platform)` when it is not, so the tuple's THIRD
    // element breaks ties between two entries with no deadline — which is the
    // common case (an unconfigured account has no expiry at all).
    // `_sort_key` returns `(0, float(days), platform)` when `days_left` is known
    // and `(1, 0.0, platform)` when it is not, so the tuple's THIRD element
    // breaks ties between two entries with no deadline — which is the common
    // case (an unconfigured account has no expiry at all). `days_left` is the
    // ROUNDED value the payload carries, and Python sorts by that field.
    needs_attention.sort_by(|left, right| {
        let key = |entry: &Entry| match entry.expires_in_seconds {
            Some(seconds) => (0_u8, round2(seconds / 86_400.0), entry.platform.clone()),
            None => (1_u8, 0.0, entry.platform.clone()),
        };
        let (left_rank, left_days, left_name) = key(left);
        let (right_rank, right_days, right_name) = key(right);
        left_rank
            .cmp(&right_rank)
            .then(left_days.total_cmp(&right_days))
            .then(left_name.cmp(&right_name))
    });
    // `_sort_key` returns `(0, float(days), platform)` when `days_left` is known
    // and `(1, 0.0, platform)` when it is not, so the tuple's THIRD element
    // breaks ties between two entries with no deadline — which is the common
    // case (an unconfigured account has no expiry at all). `days_left` is the
    // ROUNDED value the payload carries, and Python sorts by that field.
    let mut unverifiable: Vec<&Entry> = entries
        .iter()
        .filter(|entry| entry.bucket == "unverifiable")
        .collect();
    unverifiable.sort_by(|left, right| left.platform.cmp(&right.platform));
    let disabled_but_dead: Vec<&Entry> = entries
        .iter()
        .filter(|entry| entry.bucket == "disabled_but_dead")
        .collect();

    let mut parts: Vec<String> = Vec::new();
    if needs_attention.is_empty() {
        parts.push("no credential needs attention".to_string());
    } else {
        let described = needs_attention
            .iter()
            .map(|entry| match &entry.attention {
                Some(attention) => format!("{} ({attention})", entry.platform),
                None => entry.platform.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!(
            "{} credential(s) need attention: {described}",
            needs_attention.len()
        ));
    }
    if !unverifiable.is_empty() {
        parts.push(format!(
            "{} provider(s) cannot be predicted ahead of time: {}",
            unverifiable.len(),
            unverifiable
                .iter()
                .map(|entry| entry.platform.clone())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !disabled_but_dead.is_empty() {
        parts.push(format!(
            "disabled but holding a dead credential: {}",
            disabled_but_dead
                .iter()
                .map(|entry| entry.platform.clone())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    // `needs_attention` is the SORTED list, not a re-filter of `entries`:
    // Python builds the bucket from the sorted vector, so the urgency order is
    // what the payload carries.
    let bucket = |name: &str| -> Value {
        if name == "needs_attention" {
            return Value::Array(
                needs_attention
                    .iter()
                    .map(|entry| entry.to_value())
                    .collect(),
            );
        }
        Value::Array(
            entries
                .iter()
                .filter(|entry| entry.bucket == name)
                .map(Entry::to_value)
                .collect(),
        )
    };

    let mut report = Map::new();
    report.insert("generated_at".to_string(), number(now));
    report.insert(
        "generated_at_iso".to_string(),
        iso(Some(now)).map_or(Value::Null, Value::String),
    );
    report.insert(
        "reauth_horizon_days".to_string(),
        Value::from(reauth_horizon_days),
    );
    report.insert("needs_attention".to_string(), bucket("needs_attention"));
    report.insert("unverifiable".to_string(), bucket("unverifiable"));
    report.insert("disabled_but_dead".to_string(), bucket("disabled_but_dead"));
    report.insert("not_applicable".to_string(), bucket("not_applicable"));
    report.insert("ok".to_string(), bucket("ok"));
    report.insert(
        "entries".to_string(),
        Value::Array(entries.iter().map(Entry::to_value).collect()),
    );
    report.insert(
        "ok_count".to_string(),
        Value::from(entries.iter().filter(|entry| entry.bucket == "ok").count()),
    );
    report.insert(
        "attention_count".to_string(),
        Value::from(needs_attention.len()),
    );
    report.insert("summary_line".to_string(), Value::String(parts.join("; ")));
    Value::Object(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(platform: &str, state: &str, badge: &str) -> (String, Value) {
        (
            platform.to_string(),
            serde_json::json!({
                "token_state": state,
                "badge": badge,
                "badge_label": "label",
                "badge_action": format!("xpst connect {platform}"),
                "badge_reason": "reason",
                "auto_refresh": false,
                "expires_at": Value::Null,
                "expires_in_seconds": Value::Null,
                "session_age_days": Value::Null,
            }),
        )
    }

    #[test]
    fn a_disabled_provider_is_not_a_credential_to_maintain() {
        let report = build_credential_health(&[entry("threads", "disabled", "disabled")], 1_000.0);
        assert_eq!(report["not_applicable"].as_array().unwrap().len(), 1);
        assert_eq!(report["needs_attention"].as_array().unwrap().len(), 0);
        assert_eq!(report["summary_line"], "no credential needs attention");
    }

    #[test]
    fn the_local_source_is_not_an_account() {
        let report = build_credential_health(&[entry("local", "unconfigured", "")], 1_000.0);
        assert_eq!(report["not_applicable"][0]["platform"], "local");
        assert_eq!(
            report["not_applicable"][0]["attention"],
            "not an account surface (source/catalog only)"
        );
    }

    #[test]
    fn an_unconfigured_account_needs_attention() {
        let report =
            build_credential_health(&[entry("youtube", "unconfigured", "needs_reauth")], 1_000.0);
        assert_eq!(report["attention_count"], 1);
        assert_eq!(report["needs_attention"][0]["platform"], "youtube");
        assert_eq!(
            report["summary_line"],
            "1 credential(s) need attention: youtube (expired or unconfigured — reconnect now)"
        );
    }

    #[test]
    fn a_disabled_provider_holding_a_dead_credential_is_named() {
        let mut row = entry("instagram", "disabled", "disabled");
        row.1["details"] = serde_json::json!({
            "stored_credential": {"checked": true, "alive": false, "error": "login_required"}
        });
        let report = build_credential_health(&[row], 1_000.0);
        assert_eq!(report["disabled_but_dead"][0]["platform"], "instagram");
        assert!(report["summary_line"]
            .as_str()
            .unwrap()
            .contains("disabled but holding a dead credential: instagram"));
    }

    #[test]
    fn a_valid_credential_with_no_expiry_is_unverifiable_not_ok() {
        let report = build_credential_health(&[entry("x", "valid", "connected")], 1_000.0);
        assert_eq!(report["unverifiable"][0]["platform"], "x");
        assert_eq!(report["ok_count"], 0);
    }

    #[test]
    fn days_left_is_pythons_round_not_half_away_from_zero() {
        // `round(2.675, 2)` is 2.67 in Python; `(x*100).round()/100` gives 2.68.
        assert_eq!(round2(2.675), 2.67);
        assert_eq!(round2(0.125), 0.12);
        assert_eq!(round2(1.005), 1.0);
    }

    #[test]
    fn the_iso_stamp_is_whole_seconds() {
        assert_eq!(iso(Some(1_000.5)).as_deref(), Some("1970-01-01T00:16:40Z"));
        assert_eq!(iso(None), None);
    }
}
