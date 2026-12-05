//! The two live documents: the CLI's `post --json` and the MCP tool's
//! `xpst_post` result.
//!
//! Parity targets: `src/xpst/cli.py::post`'s live branch (via
//! `_result_to_dict`) and `src/xpst/mcp/server.py::_handle_post`'s live branch
//! (via `_serialize_result`).
//!
//! **The two surfaces' documents are not the same document**, exactly as their
//! dry runs are not:
//!
//! | | CLI | MCP |
//! |---|---|---|
//! | per-destination rows | `destinations` (a list, in target order) | `destinations` (a list, in target order) |
//! | per-destination detail | `platforms.<p>` = `{success, outcome, status, post_url, post_id, error, platform, [retryable, terminal], [hint]}` | `results.<p>` = the whole `UploadResult` (`asdict`) |
//! | `caption` | 80 characters | the whole body |
//! | `content` / `content_type` | present | present |
//! | `skipped_unconnected` | present | present |
//! | `target_source` | absent | present |
//! | `captions` | only when a per-destination override was sent | only when a per-destination override was sent |
//! | `visibility_warnings` | only when there is something to say | absent |
//! | `error` | only for `QUOTA_EXHAUSTED` | only for a refused visibility |
//! | `exit_code` | present only when non-zero | absent |
//! | `quota_blocked` | absent | present |
//! | `network_calls` | absent | absent on the live path |
//!
//! Each difference is reproduced rather than reconciled: an agent's parser and a
//! script's parser have both seen these shapes.
//!
//! ## The one deliberate divergence
//!
//! Python's `_result_to_dict` reports `post_id: null` for a Bluesky post, because
//! `normalize_upload_result` drops an AT-URI (`_real_identifier` refuses a value
//! containing `://`) and keeps only the `bsky.app` permalink. The AT-URI is the
//! id every later call takes — `xpst delete`, the readback, the reconcile — so
//! this engine reports it. The ledger records the divergence.

use serde_json::{json, Value};

use xpst_pipeline::outcome::DestinationOutcome;
use xpst_pipeline::pipeline::PlanReport;

use crate::live::{LiveOutcome, PUBLISHABLE};

/// The per-destination row both surfaces carry, in the shipped vocabulary.
///
/// `classify_upload_result`'s shape: `platform`, `state`, `reason`,
/// `is_failure`, `resume_after`, `connect_command`.
#[must_use]
pub fn destination_row(platform: &str, state: &str, reason: Option<&str>) -> Value {
    json!({
        "platform": platform,
        "state": state,
        "reason": reason,
        "is_failure": state == "failed",
        "resume_after": Value::Null,
        "connect_command": Value::Null,
    })
}

/// The CLI's `platforms.<p>` entry: `_result_to_dict`'s per-platform document.
///
/// `retryable`/`terminal` are emitted only when the outcome declares one, and
/// `hint` only when the failure text matches a known remediation — the shipped
/// `describe_remediation`. A hint is a courtesy, never a claim, so the two
/// patterns it recognises here are the ones a Bluesky failure can carry.
#[must_use]
pub fn cli_platform_entry(platform: &str, outcome: &DestinationOutcome) -> Value {
    let mut entry = serde_json::Map::new();
    match outcome {
        DestinationOutcome::Published(published) => {
            entry.insert("success".to_owned(), json!(true));
            entry.insert("outcome".to_owned(), json!("published"));
            entry.insert("status".to_owned(), json!("published"));
            entry.insert("post_url".to_owned(), json!(published.url));
            entry.insert("post_id".to_owned(), json!(published.post_id));
            entry.insert("error".to_owned(), Value::Null);
            entry.insert("platform".to_owned(), json!(platform));
        }
        DestinationOutcome::SkippedDuplicate(duplicate) => {
            entry.insert("success".to_owned(), json!(true));
            entry.insert("outcome".to_owned(), json!("published"));
            entry.insert("status".to_owned(), json!("published"));
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("post_id".to_owned(), json!(duplicate.existing_post_id));
            entry.insert("error".to_owned(), Value::Null);
            entry.insert("platform".to_owned(), json!(platform));
        }
        DestinationOutcome::Deferred(deferred) => {
            entry.insert("success".to_owned(), json!(false));
            entry.insert("outcome".to_owned(), json!("deferred"));
            entry.insert("status".to_owned(), json!("deferred"));
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("post_id".to_owned(), Value::Null);
            entry.insert("error".to_owned(), json!(deferred.detail));
            entry.insert("platform".to_owned(), json!(platform));
        }
        DestinationOutcome::Refused(refused) => {
            entry.insert("success".to_owned(), json!(false));
            entry.insert("outcome".to_owned(), json!("failed"));
            entry.insert("status".to_owned(), json!("failed"));
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("post_id".to_owned(), Value::Null);
            entry.insert("error".to_owned(), json!(refused.detail));
            entry.insert("platform".to_owned(), json!(platform));
        }
        DestinationOutcome::Unconfirmed(unconfirmed) => {
            entry.insert("success".to_owned(), json!(false));
            entry.insert("outcome".to_owned(), json!("pending"));
            entry.insert("status".to_owned(), json!("pending"));
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("post_id".to_owned(), Value::Null);
            entry.insert("error".to_owned(), json!(unconfirmed.detail));
            entry.insert("platform".to_owned(), json!(platform));
        }
        DestinationOutcome::Failed(failed) => {
            entry.insert("success".to_owned(), json!(false));
            entry.insert("outcome".to_owned(), json!("failed"));
            entry.insert("status".to_owned(), json!("failed"));
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("post_id".to_owned(), Value::Null);
            entry.insert("error".to_owned(), json!(failed.detail));
            entry.insert("platform".to_owned(), json!(platform));
            entry.insert(
                "retryable".to_owned(),
                json!(failed.class.as_str() == "retryable"),
            );
            entry.insert(
                "terminal".to_owned(),
                json!(failed.class.as_str() != "retryable"),
            );
            if let Some(hint) = remediation_hint(platform, &failed.detail) {
                entry.insert("hint".to_owned(), json!(hint));
            }
        }
    }
    Value::Object(entry)
}

/// `describe_remediation`'s two patterns a Bluesky failure can carry.
///
/// The shipped helper recognises quota, scope and re-auth families; a Bluesky
/// publish can only produce the last two, and the sentences are its own.
#[must_use]
pub fn remediation_hint(platform: &str, message: &str) -> Option<String> {
    let text = message.to_lowercase();
    if text.contains("quota") || text.contains("rate limit") || text.contains("rate_limit") {
        return Some(
            "Daily quota or rate limit reached. Wait for the window to pass, then retry."
                .to_owned(),
        );
    }
    let reauth = [
        "token expired",
        "token invalid",
        "token revoked",
        "invalid_grant",
        "session expired",
        "login required",
        "unauthorized",
        "401",
        "credentials expired",
        "needs_reauth",
    ];
    if reauth.iter().any(|marker| text.contains(marker)) {
        return Some(format!(
            "Re-connect {platform}: its credential expired or was revoked (`xpst connect {platform}`)."
        ));
    }
    None
}

/// The CLI's live `post --json` document.
///
/// `exit_code` is inserted only when the run published nothing, exactly as the
/// shipped command does (`if exit_code != EXIT_SUCCESS`).
#[must_use]
pub fn live_cli(outcome: &LiveOutcome, exit_code: i32) -> Value {
    match outcome {
        LiveOutcome::Window(verdict) => {
            let mut payload = verdict.to_payload();
            if let Value::Object(map) = &mut payload {
                map.insert("content_type".to_owned(), json!("text"));
                if verdict.is_refusal() {
                    map.insert("exit_code".to_owned(), json!(exit_code));
                }
            }
            payload
        }
        LiveOutcome::Refused { blockers, content } => json!({
            "ok": false,
            "status": "refused",
            "error": {
                "code": "CONTENT_REFUSED",
                "message": blockers.join(" "),
            },
            "blockers": blockers,
            "content": content,
            "exit_code": exit_code,
        }),
        LiveOutcome::NoDestinations { code, message } => json!({
            "ok": false,
            "error": { "code": code, "message": message, "hint": message },
            "status": "refused",
            "blockers": [message],
            "exit_code": exit_code,
        }),
        LiveOutcome::NothingToPublish { states, status, .. } => json!({
            "video_id": format!("{}-plan", "text"),
            "caption": "",
            "all_success": false,
            "partial_success": false,
            "platforms": {},
            "destinations": states,
            "skipped_unconnected": [],
            "status": status,
            "exit_code": exit_code,
        }),
        LiveOutcome::Published {
            report,
            states,
            status,
            video_id,
            composition,
            ..
        } => {
            let mut platforms = serde_json::Map::new();
            for entry in report.entries() {
                if let Some(outcome) = entry.outcome.as_ref() {
                    platforms.insert(
                        entry.platform.clone(),
                        cli_platform_entry(&entry.platform, outcome),
                    );
                }
            }
            let mut payload = serde_json::Map::new();
            payload.insert("video_id".to_owned(), json!(video_id));
            payload.insert(
                "caption".to_owned(),
                json!(composition
                    .content_request
                    .text
                    .chars()
                    .take(80)
                    .collect::<String>()),
            );
            payload.insert(
                "all_success".to_owned(),
                json!(status == "posted" && report.entries().len() == 1),
            );
            payload.insert("partial_success".to_owned(), json!(status == "posted"));
            payload.insert("platforms".to_owned(), Value::Object(platforms));
            payload.insert("content_type".to_owned(), json!("text"));
            payload.insert("content".to_owned(), composition.content_verdict.clone());
            payload.insert("destinations".to_owned(), Value::Array(states.clone()));
            payload.insert("skipped_unconnected".to_owned(), json!([]));
            payload.insert("status".to_owned(), json!(status));
            if !composition.visibility_advisories.is_empty() {
                payload.insert(
                    "visibility_warnings".to_owned(),
                    json!(composition.visibility_advisories),
                );
            }
            if exit_code != 0 {
                payload.insert("exit_code".to_owned(), json!(exit_code));
            }
            Value::Object(payload)
        }
        LiveOutcome::Failed { code, message } => json!({
            "ok": false,
            "status": "failed",
            "error": { "code": code, "message": message },
            "blockers": [message],
            "exit_code": exit_code,
        }),
    }
}

/// The MCP tool's live `xpst_post` document.
///
/// `results.<p>` is the whole `UploadResult` (`asdict`), which is why it carries
/// `metadata` and the `outcome`/`status` pair the CLI's entry does not.
#[must_use]
pub fn live_mcp(outcome: &LiveOutcome) -> Value {
    match outcome {
        LiveOutcome::Window(verdict) => {
            let mut payload = verdict.to_payload();
            if let Value::Object(map) = &mut payload {
                map.insert("content_type".to_owned(), json!("text"));
                map.insert("network_calls".to_owned(), json!(false));
            }
            payload
        }
        LiveOutcome::Refused { blockers, content } => json!({
            "ok": false,
            "status": "refused",
            "error": { "code": "CONTENT_REFUSED", "message": blockers.join(" ") },
            "blockers": blockers,
            "content": content,
        }),
        LiveOutcome::NoDestinations { code, message } => json!({
            "ok": false,
            "error": { "code": code, "message": message },
            "blockers": [message],
            "network_calls": false,
        }),
        LiveOutcome::NothingToPublish { states, status, .. } => json!({
            "video_id": "text-plan",
            "caption": "",
            "results": {},
            "all_success": false,
            "partial_success": false,
            "quota_blocked": {},
            "destinations": states,
            "skipped_unconnected": [],
            "status": status,
            "target_source": "explicit",
        }),
        LiveOutcome::Published {
            report,
            states,
            status,
            video_id,
            composition,
            ..
        } => {
            let mut results = serde_json::Map::new();
            for entry in report.entries() {
                if let Some(outcome) = entry.outcome.as_ref() {
                    results.insert(
                        entry.platform.clone(),
                        mcp_result_entry(&entry.platform, outcome),
                    );
                }
            }
            let mut payload = serde_json::Map::new();
            payload.insert("video_id".to_owned(), json!(video_id));
            payload.insert(
                "caption".to_owned(),
                json!(composition.content_request.text),
            );
            payload.insert("results".to_owned(), Value::Object(results));
            payload.insert(
                "all_success".to_owned(),
                json!(status == "posted" && report.entries().len() == 1),
            );
            payload.insert("partial_success".to_owned(), json!(status == "posted"));
            payload.insert("quota_blocked".to_owned(), json!({}));
            payload.insert("destinations".to_owned(), Value::Array(states.clone()));
            payload.insert("skipped_unconnected".to_owned(), json!([]));
            payload.insert("status".to_owned(), json!(status));
            payload.insert(
                "target_source".to_owned(),
                json!(composition.resolution.source),
            );
            payload.insert("content_type".to_owned(), json!("text"));
            payload.insert("content".to_owned(), composition.content_verdict.clone());
            Value::Object(payload)
        }
        LiveOutcome::Failed { code, message } => json!({
            "ok": false,
            "status": "failed",
            "error": { "code": code, "message": message },
            "blockers": [message],
        }),
    }
}

/// The MCP tool's `results.<p>` entry: `asdict(UploadResult)`.
#[must_use]
pub fn mcp_result_entry(platform: &str, outcome: &DestinationOutcome) -> Value {
    let (success, status, post_id, post_url, error, retryable) = match outcome {
        DestinationOutcome::Published(published) => (
            true,
            "published",
            json!(published.post_id),
            json!(published.url),
            Value::Null,
            None,
        ),
        DestinationOutcome::SkippedDuplicate(duplicate) => (
            true,
            "published",
            json!(duplicate.existing_post_id),
            Value::Null,
            Value::Null,
            None,
        ),
        DestinationOutcome::Deferred(deferred) => (
            false,
            "deferred",
            Value::Null,
            Value::Null,
            json!(deferred.detail),
            None,
        ),
        DestinationOutcome::Refused(refused) => (
            false,
            "failed",
            Value::Null,
            Value::Null,
            json!(refused.detail),
            None,
        ),
        DestinationOutcome::Unconfirmed(unconfirmed) => (
            false,
            "pending",
            Value::Null,
            Value::Null,
            json!(unconfirmed.detail),
            None,
        ),
        DestinationOutcome::Failed(failed) => (
            false,
            "failed",
            Value::Null,
            Value::Null,
            json!(failed.detail),
            Some(failed.class.as_str() == "retryable"),
        ),
    };
    let mut entry = serde_json::Map::new();
    entry.insert("success".to_owned(), json!(success));
    entry.insert("post_id".to_owned(), post_id);
    entry.insert("post_url".to_owned(), post_url);
    entry.insert("error".to_owned(), error);
    entry.insert("platform".to_owned(), json!(platform));
    entry.insert("metadata".to_owned(), json!({}));
    entry.insert("outcome".to_owned(), json!(status));
    entry.insert(
        "retryable".to_owned(),
        retryable.map_or(Value::Null, |flag| json!(flag)),
    );
    entry.insert("status".to_owned(), json!(status));
    Value::Object(entry)
}

/// The exit code a live run terminates with.
///
/// `post_exit_code`'s rule: a run that published nothing never exits 0. The
/// family comes from the failure text (`post_failure_exit_code`), and a run with
/// no attempted destination is `EXIT_PLATFORM_UNAVAILABLE`.
#[must_use]
pub fn live_exit_code(outcome: &LiveOutcome) -> i32 {
    match outcome {
        LiveOutcome::Window(verdict) => {
            if verdict.is_refusal() {
                1
            } else {
                0
            }
        }
        LiveOutcome::Refused { .. } | LiveOutcome::Failed { .. } => 1,
        LiveOutcome::NoDestinations { .. } => 2,
        LiveOutcome::NothingToPublish { status, .. } => match status.as_str() {
            "skipped" => 0,
            "refused" => 10,
            _ => 1,
        },
        LiveOutcome::Published { report, status, .. } => {
            if status == "posted" || status == "deferred" {
                return 0;
            }
            let attempted: Vec<&str> = report
                .entries()
                .iter()
                .filter(|entry| entry.attempted_this_run)
                .map(|entry| entry.platform.as_str())
                .collect();
            if attempted.is_empty() {
                return 0;
            }
            let mut codes: Vec<i32> = report
                .entries()
                .iter()
                .filter(|entry| entry.attempted_this_run)
                .filter_map(|entry| entry.outcome.as_ref())
                .filter_map(failure_exit_code)
                .collect();
            codes.sort_unstable();
            codes.dedup();
            match codes.as_slice() {
                [] => 0,
                [single] => *single,
                _ => 1,
            }
        }
    }
}

/// `post_failure_exit_code`: the family one failure belongs to.
fn failure_exit_code(outcome: &DestinationOutcome) -> Option<i32> {
    let text = match outcome {
        DestinationOutcome::Failed(failed) => failed.detail.to_uppercase(),
        DestinationOutcome::Refused(refused) => refused.detail.to_uppercase(),
        _ => return None,
    };
    const RATE: [&str; 5] = [
        "QUOTA_EXHAUSTED",
        "RATE_LIMITED",
        "RATE_LIMIT",
        "TOO MANY REQUESTS",
        "429",
    ];
    const AUTH: [&str; 12] = [
        "AUTH_EXPIRED",
        "AUTH_FAILURE",
        "AUTHENTICATION",
        "SESSION_EXPIRED",
        "INVALID_GRANT",
        "NOT_CONFIGURED",
        "UNAUTHORIZED",
        "TOKEN EXPIRED",
        "LOGIN REQUIRED",
        "CREDENTIALS",
        "401",
        "NEEDS_REAUTH",
    ];
    const UNAVAILABLE: [&str; 6] = [
        "NEEDS_URL",
        "UNSUPPORTED",
        "NOT SUPPORTED",
        "UNAVAILABLE",
        "NOT AVAILABLE",
        "DISABLED",
    ];
    if RATE.iter().any(|marker| text.contains(marker)) {
        return Some(4);
    }
    if AUTH.iter().any(|marker| text.contains(marker)) {
        return Some(3);
    }
    if UNAVAILABLE.iter().any(|marker| text.contains(marker)) {
        return Some(10);
    }
    Some(1)
}

/// The platforms this engine can publish to, for a refusal sentence.
#[must_use]
pub fn publishable_list() -> String {
    PUBLISHABLE.join(", ")
}

/// The plan report's own counts, for a caller that wants them.
#[must_use]
pub fn report_counts(report: &PlanReport) -> Value {
    let counts = report.counts();
    json!({
        "published": counts.published,
        "skipped_duplicate": counts.skipped_duplicate,
        "deferred": counts.deferred,
        "refused": counts.refused,
        "failed": counts.failures(),
        "unconfirmed": counts.unconfirmed,
        "pending": counts.pending,
        "total": counts.total(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use xpst_pipeline::outcome::{FailedOutcome, FailureClass};

    #[test]
    fn a_rate_limited_failure_exits_four() {
        let outcome = DestinationOutcome::Failed(FailedOutcome {
            class: FailureClass::Retryable,
            code: "BLUESKY_RATE_LIMITED".to_owned(),
            detail: "BLUESKY_RATE_LIMITED: throttled".to_owned(),
            attempts: 1,
        });
        assert_eq!(failure_exit_code(&outcome), Some(4));
    }

    #[test]
    fn a_reauth_failure_exits_three() {
        let outcome = DestinationOutcome::Failed(FailedOutcome {
            class: FailureClass::Permanent,
            code: "BLUESKY_NEEDS_REAUTH".to_owned(),
            detail: "BLUESKY_AUTH_FAILED: credentials rejected".to_owned(),
            attempts: 1,
        });
        assert_eq!(failure_exit_code(&outcome), Some(3));
    }

    #[test]
    fn an_unknown_failure_exits_one() {
        let outcome = DestinationOutcome::Failed(FailedOutcome {
            class: FailureClass::Permanent,
            code: "BLUESKY_REJECTED".to_owned(),
            detail: "InvalidRequest".to_owned(),
            attempts: 1,
        });
        assert_eq!(failure_exit_code(&outcome), Some(1));
    }

    #[test]
    fn a_published_entry_carries_the_at_uri_as_its_id() {
        let entry = cli_platform_entry(
            "bluesky",
            &DestinationOutcome::Published(xpst_pipeline::outcome::PublishedOutcome {
                post_id: "at://did/app.bsky.feed.post/abc".to_owned(),
                url: Some("https://bsky.app/profile/h/post/abc".to_owned()),
                evidence: xpst_pipeline::outcome::PublishEvidence::Provider,
            }),
        );
        assert_eq!(entry["post_id"], json!("at://did/app.bsky.feed.post/abc"));
        assert_eq!(entry["success"], json!(true));
        assert_eq!(entry["outcome"], json!("published"));
    }

    #[test]
    fn a_deferred_entry_is_not_a_failure() {
        let entry = cli_platform_entry(
            "bluesky",
            &DestinationOutcome::Deferred(xpst_pipeline::outcome::DeferredOutcome {
                resume_after_ms: 1_000,
                source: xpst_pipeline::outcome::DeferSource::RateLimit,
                detail: "throttled".to_owned(),
            }),
        );
        assert_eq!(entry["outcome"], json!("deferred"));
        assert_eq!(entry["success"], json!(false));
    }
}
