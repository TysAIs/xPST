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
//! this engine reports it. The ledger recorded the divergence.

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
///
/// The shipped text path has no cooldown gate, so a 429 is the uploader's own
/// `BLUESKY_RATE_LIMITED` failure (`retryable: true`, exit 4) while a gate
/// `Defer` is a `deferred` row. The pipeline records both as
/// `DestinationOutcome::Deferred`, so the source decides the word.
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
            // The uploader's own sentence for the duplicate, which the shipped
            // document reports as the row's `error` (X's `X_DUPLICATE_TEXT: …`).
            entry.insert(
                "error".to_owned(),
                duplicate
                    .detail
                    .as_ref()
                    .map_or(Value::Null, |detail| json!(detail)),
            );
            entry.insert("platform".to_owned(), json!(platform));
            // `_result_to_dict` adds the hint for any failed row carrying an
            // error. The shipped X duplicate IS a failed row, so its hint is
            // part of the compared document; the hint is therefore emitted
            // whenever the sentence matches a known family, exactly as
            // `_result_to_dict` does for a failed row.
            if let Some(detail) = duplicate.detail.as_deref() {
                if let Some(hint) = remediation_hint(platform, detail) {
                    entry.insert("hint".to_owned(), json!(hint));
                }
            }
            // The shipped X duplicate is a FAILED row, so `_result_to_dict`
            // emits `retryable`/`terminal` for it (`retryable=False` on the
            // uploader's own result). A duplicate this engine reports as a
            // success row still serves the same two keys, because the shipped
            // document does.
            if duplicate.detail.is_some() {
                entry.insert("retryable".to_owned(), json!(false));
                entry.insert("terminal".to_owned(), json!(true));
            }
        }
        DestinationOutcome::Deferred(deferred) => {
            // A provider rate limit is the uploader's own failure in the shipped
            // document — `BLUESKY_RATE_LIMITED`, `retryable: true`, exit 4 — not
            // a deferral: the text path has no cooldown gate, so nothing turns
            // the 429 into a wait. A pacing deferral (the gate's own `Defer`)
            // stays `deferred`.
            if deferred.source == xpst_pipeline::outcome::DeferSource::RateLimit {
                entry.insert("success".to_owned(), json!(false));
                entry.insert("outcome".to_owned(), json!("failed"));
                entry.insert("status".to_owned(), json!("failed"));
                entry.insert("post_url".to_owned(), Value::Null);
                entry.insert("post_id".to_owned(), Value::Null);
                entry.insert("error".to_owned(), json!(deferred.detail));
                entry.insert("platform".to_owned(), json!(platform));
                entry.insert("retryable".to_owned(), json!(true));
                entry.insert("terminal".to_owned(), json!(false));
                // `_result_to_dict` adds the hint for ANY failed row carrying an
                // error, and a 429 is a failed row in the shipped document — so
                // the shipped `describe_remediation` runs on it too (and returns
                // `None` for `BLUESKY_RATE_LIMITED`, whose text matches none of
                // its three families). Emitting the hint only on the `Failed`
                // arm left this branch without one, which is a document diff the
                // moment a rate-limit sentence does match.
                if let Some(hint) = remediation_hint(platform, &deferred.detail) {
                    entry.insert("hint".to_owned(), json!(hint));
                }
            } else {
                entry.insert("success".to_owned(), json!(false));
                entry.insert("outcome".to_owned(), json!("deferred"));
                entry.insert("status".to_owned(), json!("deferred"));
                entry.insert("post_url".to_owned(), Value::Null);
                entry.insert("post_id".to_owned(), Value::Null);
                entry.insert("error".to_owned(), json!(deferred.detail));
                entry.insert("platform".to_owned(), json!(platform));
            }
        }
        DestinationOutcome::Refused(refused) => {
            entry.insert("success".to_owned(), json!(false));
            entry.insert("outcome".to_owned(), json!("failed"));
            entry.insert("status".to_owned(), json!("failed"));
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("post_id".to_owned(), Value::Null);
            // The shipped `unsupported_format_result` carries the engine's own
            // sentence (`UNSUPPORTED_FORMAT: …` / `THREADS_NEEDS_URL: …`), not
            // the planner's, which appends the destination's envelope. A plan
            // refusal is re-rendered from the engine's helper so the two
            // documents agree.
            let detail = if refused.plan_state
                == Some(xpst_core::plan::DestinationState::UnsupportedFormat)
            {
                crate::candidates::unsupported_format_detail(platform, refused)
                    .unwrap_or_else(|| refused.detail.clone())
            } else {
                refused.detail.clone()
            };
            entry.insert("error".to_owned(), json!(detail));
            entry.insert("platform".to_owned(), json!(platform));
            // `UploadResult.retryable` is `False` for a refusal the engine built
            // (`skipped_unconnected_result`, `unsupported_format_result`), so the
            // CLI's `if ur.retryable is not None` branch fires.
            entry.insert("retryable".to_owned(), json!(false));
            entry.insert("terminal".to_owned(), json!(true));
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
            // `_result_to_dict` builds its own dict and does NOT carry
            // `metadata` — the shipped `run`/`backfill` payload has no
            // `platforms.<p>.metadata` key at all. The gate's
            // `{deferred: true, resume_after: <iso>}` is therefore invisible in
            // the batch document (the shipped engine's own `run --json` shows
            // only the sentence), and `schedule run` reads it from the ENGINE's
            // result, not from this document. Serving it here made every batch
            // row a different document from the shipped one.
            // `_result_to_dict` emits `retryable`/`terminal` only when
            // `UploadResult.retryable is not None`. The shipped uploaders leave
            // it `None` for most failures (a quota 403, a missing credential, a
            // generic upload error) and set it only where they declared a class
            // (a 429 is `True`, a duplicate/limit refusal is `False`). The
            // pipeline's `FailureClass` is always known, so the adapter records
            // whether the uploader DECLARED one and this serves the keys only
            // then — a row that always carries `retryable: false` is a
            // different document from the shipped one.
            if failed.declared_retryable {
                entry.insert(
                    "retryable".to_owned(),
                    json!(failed.class.as_str() == "retryable"),
                );
                entry.insert(
                    "terminal".to_owned(),
                    json!(failed.class.as_str() != "retryable"),
                );
            }
            if let Some(hint) = remediation_hint(platform, &failed.detail) {
                entry.insert("hint".to_owned(), json!(hint));
            }
        }
    }
    Value::Object(entry)
}

/// `describe_remediation` — the shipped helper, ported against its own regexes.
///
/// `src/xpst/utils/errors.py:397` recognises three families, in this order, and
/// returns `None` when none matches (a caller falls back to the raw error rather
/// than inventing advice). The hint is part of the compared document, so the
/// patterns are the shipped `re.search` expressions and the sentences are the
/// shipped constants verbatim — a paraphrase is a divergence.
///
/// The three regexes, exactly as Python spells them:
///
/// * quota — `quota\s*(exceeded|reached|limit)|daily\s*(quota|limit)`
/// * scope — `scope|permission|access\s*denied|unauthorized\s*client|forbidden`
/// * re-auth — `token\s*(expired|invalid|revoked)|invalid_grant|session\s*expired|login\s*required|unauthorized|401|credentials?\s*expired`
///
/// `\s` is Unicode whitespace in Python, which is what `regex`'s `\s` is too, so
/// the expressions are used as written rather than hand-rolled word splitting
/// (which got `quotaexceeded` and `quota: limit` wrong in both directions).
#[must_use]
pub fn remediation_hint(platform: &str, message: &str) -> Option<String> {
    if message.is_empty() {
        return None;
    }
    let text = message.to_lowercase();
    // Quota: checked before auth — "quota exceeded" never means re-auth.
    if QUOTA_PATTERN.is_match(&text) {
        return Some(QUOTA_HINT.to_owned());
    }
    // Missing scope / permission.
    if SCOPE_PATTERN.is_match(&text) {
        return Some(
            SCOPE_HINTS
                .iter()
                .find(|(name, _)| *name == platform)
                .map(|(_, hint)| (*hint).to_owned())
                .unwrap_or_else(|| DEFAULT_SCOPE_HINT.to_owned()),
        );
    }
    // Expired / revoked credentials.
    if REAUTH_PATTERN.is_match(&text) {
        return Some(REAUTH_HINT.replace("{platform}", platform));
    }
    None
}

/// `re.search(r"quota\s*(exceeded|reached|limit)|daily\s*(quota|limit)", text)`.
///
/// This is `describe_remediation`'s quota test, which is NOT the same regex as
/// `_FATAL_PATTERNS`' `daily\s*(quota|limit)\s*(exceeded|reached)`.
static QUOTA_PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"quota\s*(exceeded|reached|limit)|daily\s*(quota|limit)")
        .expect("the shipped quota regex compiles")
});

/// `re.search(r"scope|permission|access\s*denied|unauthorized\s*client|forbidden", text)`.
static SCOPE_PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"scope|permission|access\s*denied|unauthorized\s*client|forbidden")
        .expect("the shipped scope regex compiles")
});

/// `re.search(r"token\s*(expired|invalid|revoked)|invalid_grant|session\s*expired|login\s*required|unauthorized|401|credentials?\s*expired", text)`.
static REAUTH_PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"token\s*(expired|invalid|revoked)|invalid_grant|session\s*expired|login\s*required|unauthorized|401|credentials?\s*expired",
    )
    .expect("the shipped re-auth regex compiles")
});

/// `_SCOPE_HINTS` — the per-platform sentences, verbatim.
const SCOPE_HINTS: [(&str, &str); 4] = [
    (
        "youtube",
        "Your Google Cloud OAuth app is missing a scope or you are not a test user. In Google \
         Cloud Console → APIs & Credentials, make sure the app is in Testing mode with your \
         Google account added as a test user, then re-run: xpst connect youtube",
    ),
    (
        "tiktok",
        "Your TikTok app needs the `video.publish` scope approved. Run: xpst connect tiktok \
         --guide — note that until TikTok's audit completes, API posts are restricted to \
         private visibility.",
    ),
    (
        "instagram",
        "The Instagram access token needs `instagram_business_content_publish` on a \
         Business/Professional account. Generate a new token with those scopes, then run: \
         xpst connect instagram",
    ),
    (
        "x",
        "Recreate your X API v2 app keys with the scopes `tweet.read`, `tweet.write`, \
         `users.read` and `offline.access`, then run: xpst connect x",
    ),
];

/// `_DEFAULT_SCOPE_HINT`.
const DEFAULT_SCOPE_HINT: &str = "The access token is missing a required permission/scope. \
                                  Re-authorize the platform with: xpst connect <platform>";

/// `_QUOTA_HINT`, verbatim.
///
/// The shipped constant is a plain string: the `100 calls/day` is a literal, not
/// an f-string over the quota ledger (the ledger's own `limit` is a different
/// field, rendered by `xpst quota`). Substituting a live number here would make
/// the hint disagree with the engine it is copied from.
const QUOTA_HINT: &str = "Daily API quota is used up. Run `xpst quota` to see usage. YouTube \
                          uploads bill to their own videos.insert bucket — 100 calls/day at 1 \
                          unit per call (Google Quota Calculator, updated 2026-11-12; uploads \
                          stopped drawing on the shared 10,000-unit pool on 2026-06-01), and \
                          xPST's own uploads/day cap may be the limit you hit first. A higher \
                          platform allowance requires Google's quota-increase form.";

/// `_REAUTH_HINT`, with `{platform}` substituted.
const REAUTH_HINT: &str = "Re-authorize the platform (takes under a minute; the new token is \
                           stored encrypted): xpst connect {platform}";

/// The paused document both live surfaces serve.
///
/// The shipped paused shape (`paused: true`, `deferred: false`,
/// `reason: "posting_paused"`) plus the typed code, so an agent that branches on
/// `error.code` sees `POSTING_PAUSED` rather than having to parse a sentence.
/// `resume_after` and `scheduled` are `null` because a pause queues nothing.
#[must_use]
pub fn paused_payload(reason: &str, message: &str) -> Value {
    json!({
        "ok": false,
        "paused": true,
        "deferred": false,
        "reason": "posting_paused",
        "pause_reason": reason,
        "message": message,
        "resume_after": Value::Null,
        "scheduled": Value::Null,
        "error": {
            "code": crate::guard::POSTING_PAUSED,
            "message": message,
        },
        "blockers": [message],
    })
}

/// The CLI's live `post --json` document.
///
/// `exit_code` is inserted only when the run published nothing, exactly as the
/// shipped command does (`if exit_code != EXIT_SUCCESS`).
#[must_use]
pub fn live_cli(outcome: &LiveOutcome, exit_code: i32) -> Value {
    match outcome {
        LiveOutcome::Paused { reason, message } => {
            let mut payload = paused_payload(reason, message);
            if let Value::Object(map) = &mut payload {
                map.insert("content_type".to_owned(), json!("text"));
                map.insert("exit_code".to_owned(), json!(exit_code));
            }
            payload
        }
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
        LiveOutcome::Refused {
            blockers,
            content,
            platforms,
            caption,
        } => refusal_cli(blockers, content, platforms, caption, exit_code),
        LiveOutcome::NoDestinations { code, message } => json!({
            "ok": false,
            "error": { "code": code, "message": message, "hint": message },
            "status": "refused",
            "blockers": [message],
            "exit_code": exit_code,
        }),
        LiveOutcome::NothingToPublish {
            states,
            status,
            video_id,
            caption,
            composition,
            ..
        } => {
            let mut payload = serde_json::Map::new();
            payload.insert("video_id".to_owned(), json!(video_id));
            payload.insert("caption".to_owned(), json!(caption));
            payload.insert("all_success".to_owned(), json!(false));
            payload.insert("partial_success".to_owned(), json!(false));
            payload.insert(
                "platforms".to_owned(),
                Value::Object(platforms_from_states(
                    states,
                    &composition.detected_content_type,
                )),
            );
            payload.insert(
                "content_type".to_owned(),
                json!(composition.detected_content_type),
            );
            payload.insert("content".to_owned(), composition.content_verdict.clone());
            payload.insert("destinations".to_owned(), Value::Array(states.clone()));
            payload.insert(
                "skipped_unconnected".to_owned(),
                json!(skipped_unconnected(states)),
            );
            payload.insert("status".to_owned(), json!(status));
            if !composition.visibility_advisories.is_empty() {
                payload.insert(
                    "visibility_warnings".to_owned(),
                    json!(composition.visibility_advisories),
                );
            }
            payload.insert("exit_code".to_owned(), json!(exit_code));
            Value::Object(payload)
        }
        LiveOutcome::Published {
            report,
            states,
            status,
            video_id,
            caption,
            captions,
            composition,
            ..
        } => {
            let mut payload = serde_json::Map::new();
            payload.insert("video_id".to_owned(), json!(video_id));
            payload.insert(
                "caption".to_owned(),
                json!(caption.chars().take(80).collect::<String>()),
            );
            payload.insert(
                "all_success".to_owned(),
                json!(status == "posted" && report.entries().len() == 1),
            );
            payload.insert("partial_success".to_owned(), json!(status == "posted"));
            payload.insert(
                "platforms".to_owned(),
                Value::Object(platforms_from_report(report)),
            );
            payload.insert(
                "content_type".to_owned(),
                json!(composition.detected_content_type),
            );
            payload.insert("content".to_owned(), composition.content_verdict.clone());
            payload.insert("destinations".to_owned(), Value::Array(states.clone()));
            payload.insert(
                "skipped_unconnected".to_owned(),
                json!(skipped_unconnected(states)),
            );
            payload.insert("status".to_owned(), json!(status));
            // The copy each destination actually received, so a per-destination
            // override is visible in the machine-readable outcome. The shipped
            // engine records it for every destination it ATTEMPTED — including
            // one whose uploader then failed (the caption was still handed over)
            // — and leaves it empty for a text post, whose route never fills
            // `result.captions`.
            if !captions.is_empty() && composition.detected_content_type != "text" {
                payload.insert("captions".to_owned(), json!(captions));
            }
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

/// The `CrossPostResult` document a batch command reports per video.
///
/// `_result_to_dict`'s shape, and nothing else: `{video_id, caption[:80],
/// all_success, partial_success, platforms}`. The live `post` document
/// (`live_cli`) carries the composition's own sections — `content`,
/// `destinations`, `content_type`, `captions` — because `post` reports the
/// request it evaluated; a batch command reports the ENGINE's result, and the
/// shipped `run`/`backfill` payload is exactly this object. Serving the `post`
/// document here made `run --json` a different document from the shipped one.
#[must_use]
pub fn batch_cli(outcome: &LiveOutcome, exit_code: i32) -> Value {
    let document = live_cli(outcome, exit_code);
    let platforms = document
        .get("platforms")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut payload = serde_json::Map::new();
    payload.insert(
        "video_id".to_owned(),
        document.get("video_id").cloned().unwrap_or(Value::Null),
    );
    payload.insert(
        "caption".to_owned(),
        document
            .get("caption")
            .and_then(Value::as_str)
            .map(|caption| json!(caption.chars().take(80).collect::<String>()))
            .unwrap_or_else(|| json!("")),
    );
    // `CrossPostResult.all_success` / `partial_success` are the ENGINE's own
    // flags: every row published, or at least one did. The live `post`
    // document's `status == "posted"` is a different question (it is false for a
    // partial run), so the batch document derives them from the rows.
    let rows: Vec<&Value> = platforms
        .as_object()
        .map(|rows| rows.values().collect())
        .unwrap_or_default();
    let published = rows
        .iter()
        .filter(|row| row.get("success").and_then(Value::as_bool) == Some(true))
        .count();
    payload.insert(
        "all_success".to_owned(),
        json!(!rows.is_empty() && published == rows.len()),
    );
    payload.insert(
        "partial_success".to_owned(),
        json!(published > 0 && published < rows.len()),
    );
    payload.insert("platforms".to_owned(), platforms);
    Value::Object(payload)
}

/// The `CrossPostResult` document `xpst_run` reports per video.
///
/// `_serialize_result`'s shape: `{video_id, caption, results, all_success,
/// partial_success, quota_blocked}`. `results.<p>` is the whole `UploadResult`
/// (`asdict`), which is why it carries `metadata` and the `outcome`/`status`
/// pair the CLI's entry does not. The live `xpst_post` document carries the
/// composition's own sections instead; a batch tool reports the ENGINE's
/// result, and the shipped handler serves exactly this object.
#[must_use]
pub fn batch_mcp(outcome: &LiveOutcome) -> Value {
    let document = live_mcp(outcome);
    let mut payload = serde_json::Map::new();
    payload.insert(
        "video_id".to_owned(),
        document.get("video_id").cloned().unwrap_or(Value::Null),
    );
    payload.insert(
        "caption".to_owned(),
        document
            .get("caption")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    payload.insert(
        "results".to_owned(),
        document
            .get("results")
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    // `CrossPostResult.all_success` / `partial_success` are the ENGINE's own
    // flags (`update_status`, `engine.py:225-234`): every row published, or at
    // least one did. The live `post` document's `status == "posted"` is a
    // different question — it is false for a partial run — so deriving them
    // from the status word reported `partial_success: false` for a run where
    // YouTube was already posted and X failed, which the shipped
    // `_serialize_result` reports as `true`.
    let rows: Vec<Value> = payload
        .get("results")
        .and_then(Value::as_object)
        .map(|rows| rows.values().cloned().collect())
        .unwrap_or_default();
    let published = rows
        .iter()
        .filter(|row| row.get("success").and_then(Value::as_bool) == Some(true))
        .count();
    payload.insert(
        "all_success".to_owned(),
        json!(!rows.is_empty() && published == rows.len()),
    );
    payload.insert(
        "partial_success".to_owned(),
        json!(published > 0 && published < rows.len()),
    );
    payload.insert(
        "quota_blocked".to_owned(),
        document
            .get("quota_blocked")
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    Value::Object(payload)
}

/// The MCP tool's live `xpst_post` document.
///
/// `results.<p>` is the whole `UploadResult` (`asdict`), which is why it carries
/// `metadata` and the `outcome`/`status` pair the CLI's entry does not.
#[must_use]
pub fn live_mcp(outcome: &LiveOutcome) -> Value {
    match outcome {
        LiveOutcome::Paused { reason, message } => {
            let mut payload = paused_payload(reason, message);
            if let Value::Object(map) = &mut payload {
                map.insert("content_type".to_owned(), json!("text"));
                map.insert("network_calls".to_owned(), json!(false));
            }
            payload
        }
        LiveOutcome::Window(verdict) => {
            let mut payload = verdict.to_payload();
            if let Value::Object(map) = &mut payload {
                map.insert("content_type".to_owned(), json!("text"));
                map.insert("network_calls".to_owned(), json!(false));
            }
            payload
        }
        LiveOutcome::Refused {
            blockers,
            content,
            platforms,
            caption,
        } => {
            let mut payload = refusal_cli(blockers, content, platforms, caption, 0);
            if let Value::Object(map) = &mut payload {
                map.remove("exit_code");
            }
            payload
        }
        LiveOutcome::NoDestinations { code, message } => json!({
            "ok": false,
            "error": { "code": code, "message": message },
            "blockers": [message],
            "network_calls": false,
        }),
        LiveOutcome::NothingToPublish {
            states,
            status,
            video_id,
            caption,
            composition,
            ..
        } => {
            let mut payload = serde_json::Map::new();
            payload.insert("video_id".to_owned(), json!(video_id));
            payload.insert("caption".to_owned(), json!(caption));
            payload.insert(
                "results".to_owned(),
                Value::Object(results_map(states, &composition.detected_content_type)),
            );
            payload.insert("all_success".to_owned(), json!(false));
            payload.insert("partial_success".to_owned(), json!(false));
            payload.insert("quota_blocked".to_owned(), json!({}));
            payload.insert("destinations".to_owned(), Value::Array(states.clone()));
            payload.insert(
                "skipped_unconnected".to_owned(),
                json!(skipped_unconnected(states)),
            );
            payload.insert("status".to_owned(), json!(status));
            payload.insert(
                "target_source".to_owned(),
                json!(composition.resolution.source),
            );
            payload.insert(
                "content_type".to_owned(),
                json!(composition.detected_content_type),
            );
            payload.insert("content".to_owned(), composition.content_verdict.clone());
            Value::Object(payload)
        }
        LiveOutcome::Published {
            report,
            states,
            status,
            video_id,
            caption,
            captions,
            composition,
            ..
        } => {
            let mut payload = serde_json::Map::new();
            payload.insert("video_id".to_owned(), json!(video_id));
            payload.insert("caption".to_owned(), json!(caption));
            payload.insert(
                "results".to_owned(),
                Value::Object(results_from_report(report)),
            );
            payload.insert(
                "all_success".to_owned(),
                json!(status == "posted" && report.entries().len() == 1),
            );
            payload.insert("partial_success".to_owned(), json!(status == "posted"));
            payload.insert("quota_blocked".to_owned(), json!({}));
            payload.insert("destinations".to_owned(), Value::Array(states.clone()));
            payload.insert(
                "skipped_unconnected".to_owned(),
                json!(skipped_unconnected(states)),
            );
            payload.insert("status".to_owned(), json!(status));
            payload.insert(
                "target_source".to_owned(),
                json!(composition.resolution.source),
            );
            payload.insert(
                "content_type".to_owned(),
                json!(composition.detected_content_type),
            );
            payload.insert("content".to_owned(), composition.content_verdict.clone());
            if !captions.is_empty() && composition.detected_content_type != "text" {
                payload.insert("captions".to_owned(), json!(captions));
            }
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

/// `platforms.<p>` for the CLI, from the pipeline's own report.
fn platforms_from_report(report: &PlanReport) -> serde_json::Map<String, Value> {
    let mut platforms = serde_json::Map::new();
    for entry in report.entries() {
        if let Some(outcome) = entry.outcome.as_ref() {
            platforms.insert(
                entry.platform.clone(),
                cli_platform_entry(&entry.platform, outcome),
            );
        }
    }
    platforms
}

/// `platforms.<p>` for a run that attempted nothing: one entry per plan row.
///
/// A plan refusal is re-rendered from the engine's own helper
/// (`unsupported_format_result`), so the row carries the shipped sentence rather
/// than the planner's envelope-bearing one.
fn platforms_from_states(states: &[Value], content_type: &str) -> serde_json::Map<String, Value> {
    let mut platforms = serde_json::Map::new();
    for state in states {
        let Some(platform) = state.get("platform").and_then(Value::as_str) else {
            continue;
        };
        if state.get("state").and_then(Value::as_str) == Some("unsupported_format") {
            if let Some(sentence) =
                crate::candidates::unsupported_format_sentence(platform, content_type)
            {
                let mut entry = serde_json::Map::new();
                entry.insert("success".to_owned(), json!(false));
                entry.insert("outcome".to_owned(), json!("failed"));
                entry.insert("status".to_owned(), json!("failed"));
                entry.insert("post_url".to_owned(), Value::Null);
                entry.insert("post_id".to_owned(), Value::Null);
                entry.insert("error".to_owned(), json!(sentence));
                entry.insert("platform".to_owned(), json!(platform));
                entry.insert("retryable".to_owned(), json!(false));
                entry.insert("terminal".to_owned(), json!(true));
                platforms.insert(platform.to_owned(), Value::Object(entry));
                continue;
            }
        }
        platforms.insert(platform.to_owned(), cli_entry_from_state(state));
    }
    platforms
}

/// `results.<p>` for the MCP tool, from the pipeline's own report.
fn results_from_report(report: &PlanReport) -> serde_json::Map<String, Value> {
    let mut results = serde_json::Map::new();
    for entry in report.entries() {
        if let Some(outcome) = entry.outcome.as_ref() {
            results.insert(
                entry.platform.clone(),
                mcp_result_entry(&entry.platform, outcome),
            );
        }
    }
    results
}

/// `results.<p>` for a run that attempted nothing: `asdict(UploadResult)`.
fn results_map(states: &[Value], content_type: &str) -> serde_json::Map<String, Value> {
    let mut results = serde_json::Map::new();
    for state in states {
        let Some(platform) = state.get("platform").and_then(Value::as_str) else {
            continue;
        };
        results.insert(
            platform.to_owned(),
            mcp_entry_from_state(state, content_type),
        );
    }
    results
}

/// The CLI's `platforms.<p>` entry, from a canonical state row.
///
/// `_result_to_dict` renders `UploadResult`; a row the plan decided against is
/// `skipped_unconnected_result` / `unsupported_format_result`, whose `success` is
/// false, `outcome` is `failed` and `retryable` is `false`.
fn cli_entry_from_state(state: &Value) -> Value {
    let platform = state.get("platform").and_then(Value::as_str).unwrap_or("");
    let word = state.get("state").and_then(Value::as_str).unwrap_or("");
    let reason = state.get("reason").cloned().unwrap_or(Value::Null);
    let mut entry = serde_json::Map::new();
    match word {
        "posted" => {
            entry.insert("success".to_owned(), json!(true));
            entry.insert("outcome".to_owned(), json!("published"));
            entry.insert("status".to_owned(), json!("published"));
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("post_id".to_owned(), Value::Null);
            entry.insert("error".to_owned(), Value::Null);
        }
        "deferred" => {
            entry.insert("success".to_owned(), json!(false));
            entry.insert("outcome".to_owned(), json!("deferred"));
            entry.insert("status".to_owned(), json!("deferred"));
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("post_id".to_owned(), Value::Null);
            entry.insert("error".to_owned(), reason);
        }
        _ => {
            entry.insert("success".to_owned(), json!(false));
            entry.insert("outcome".to_owned(), json!("failed"));
            entry.insert("status".to_owned(), json!("failed"));
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("post_id".to_owned(), Value::Null);
            entry.insert("error".to_owned(), reason.clone());
            entry.insert("retryable".to_owned(), json!(false));
            entry.insert("terminal".to_owned(), json!(true));
            // `_result_to_dict` adds the hint for any failed row carrying an
            // error, so a plan row that matches a known family gets one too.
            if let Some(text) = reason.as_str() {
                if let Some(hint) = remediation_hint(platform, text) {
                    entry.insert("hint".to_owned(), json!(hint));
                }
            }
        }
    }
    entry.insert("platform".to_owned(), json!(platform));
    Value::Object(entry)
}

/// The MCP tool's `results.<p>` entry, from a canonical state row.
fn mcp_entry_from_state(state: &Value, content_type: &str) -> Value {
    let platform = state.get("platform").and_then(Value::as_str).unwrap_or("");
    let word = state.get("state").and_then(Value::as_str).unwrap_or("");
    let reason = state.get("reason").cloned().unwrap_or(Value::Null);
    let mut entry = serde_json::Map::new();
    match word {
        "posted" => {
            entry.insert("success".to_owned(), json!(true));
            entry.insert("post_id".to_owned(), Value::Null);
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("error".to_owned(), Value::Null);
            entry.insert("outcome".to_owned(), json!("published"));
            entry.insert("status".to_owned(), json!("published"));
            entry.insert("retryable".to_owned(), Value::Null);
            entry.insert("metadata".to_owned(), json!({}));
        }
        "deferred" => {
            entry.insert("success".to_owned(), json!(false));
            entry.insert("post_id".to_owned(), Value::Null);
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("error".to_owned(), reason);
            entry.insert("outcome".to_owned(), json!("deferred"));
            entry.insert("status".to_owned(), json!("deferred"));
            entry.insert("retryable".to_owned(), Value::Null);
            entry.insert("metadata".to_owned(), json!({}));
        }
        _ => {
            // The shipped `unsupported_format_result` carries the engine's own
            // sentence and its `{state, unsupported_format, content_type}`
            // metadata; the plan's row carries the planner's envelope-bearing
            // line and no metadata. Re-render the refusal from the engine's
            // helper so the two documents agree.
            let (error, metadata) = if word == "unsupported_format" {
                match crate::candidates::unsupported_format_sentence(platform, content_type) {
                    Some(sentence) => (
                        json!(sentence),
                        json!({
                            "state": "unsupported_format",
                            "unsupported_format": true,
                            "content_type": content_type,
                        }),
                    ),
                    None => (reason, json!({})),
                }
            } else {
                let mut metadata = serde_json::Map::new();
                if word == "skipped_unconnected" {
                    metadata.insert("state".to_owned(), json!("skipped_unconnected"));
                    metadata.insert("skipped_unconnected".to_owned(), json!(true));
                    metadata.insert(
                        "connect_command".to_owned(),
                        json!(format!("xpst connect {platform}")),
                    );
                }
                (reason, Value::Object(metadata))
            };
            entry.insert("success".to_owned(), json!(false));
            entry.insert("post_id".to_owned(), Value::Null);
            entry.insert("post_url".to_owned(), Value::Null);
            entry.insert("error".to_owned(), error);
            entry.insert("outcome".to_owned(), json!("failed"));
            entry.insert("status".to_owned(), json!("failed"));
            entry.insert("retryable".to_owned(), json!(false));
            entry.insert("metadata".to_owned(), metadata);
        }
    }
    entry.insert("platform".to_owned(), json!(platform));
    Value::Object(entry)
}

/// The MCP tool's `results.<p>` entry: `asdict(UploadResult)`.
///
/// The shipped `UploadResult` carries `metadata`, and each uploader fills it with
/// its own fields — Bluesky `{cid, content_type, handle, images, rkey}`, YouTube
/// `{caption_sent, quality, tags, title, video_mode}`, X
/// `{auth_mode, content_type, text_length}`. The adapter records what its
/// uploader reported and this serves it verbatim, so an agent that reads
/// `metadata.rkey` (the record key it would need to delete the post) or
/// `metadata.media_id` finds it.
#[must_use]
pub fn mcp_result_entry(platform: &str, outcome: &DestinationOutcome) -> Value {
    let (success, status, post_id, post_url, error, retryable, metadata) = match outcome {
        DestinationOutcome::Published(published) => (
            true,
            "published",
            json!(published.post_id),
            json!(published.url),
            Value::Null,
            None,
            Value::Object(published.metadata.clone()),
        ),
        DestinationOutcome::SkippedDuplicate(duplicate) => (
            true,
            "published",
            json!(duplicate.existing_post_id),
            Value::Null,
            duplicate
                .detail
                .as_ref()
                .map_or(Value::Null, |detail| json!(detail)),
            None,
            // The shipped `_process_video` records an already-live destination as
            // `UploadResult(success=True, metadata={"already_posted": True})`
            // (`engine.py:726-733`), and `dataclasses.asdict` serves that
            // metadata verbatim — so the MCP document carries the marker. An
            // empty object here was a different document for the same fact (and
            // the batch verdict's `attempted()` reads the marker).
            json!({"already_posted": true}),
        ),
        DestinationOutcome::Deferred(deferred) => {
            // The shipped `UploadResult` for a 429 is a FAILURE carrying the
            // uploader's own metadata (`{code: rate_limited, retry_after_s,
            // status: 429}`), because the text path has no cooldown gate to turn
            // it into a wait. A pacing deferral is the shipped cooldown branch's
            // own metadata — `{deferred: true, cooldown: true, dry_run: false,
            // resume_after: <until_iso>, remaining_s: <seconds>}` — which the MCP
            // document serves verbatim.
            if deferred.source == xpst_pipeline::outcome::DeferSource::RateLimit {
                (
                    false,
                    "failed",
                    Value::Null,
                    Value::Null,
                    json!(deferred.detail),
                    Some(true),
                    Value::Object(deferred.metadata.clone()),
                )
            } else {
                (
                    false,
                    "deferred",
                    Value::Null,
                    Value::Null,
                    json!(deferred.detail),
                    None,
                    Value::Object(deferred.metadata.clone()),
                )
            }
        }
        DestinationOutcome::Refused(refused) => (
            false,
            "failed",
            Value::Null,
            Value::Null,
            // The shipped `unsupported_format_result` sentence, not the
            // planner's envelope-bearing one.
            if refused.plan_state == Some(xpst_core::plan::DestinationState::UnsupportedFormat) {
                crate::candidates::unsupported_format_detail(platform, refused)
                    .map_or_else(|| json!(refused.detail), |sentence| json!(sentence))
            } else {
                json!(refused.detail)
            },
            Some(false),
            // A limits refusal is the shipped cooldown branch, whose
            // `UploadResult` metadata the MCP document serves verbatim; every
            // other refusal carries none.
            Value::Object(refused.metadata.clone()),
        ),
        DestinationOutcome::Unconfirmed(unconfirmed) => (
            false,
            "pending",
            Value::Null,
            Value::Null,
            json!(unconfirmed.detail),
            None,
            Value::Object(unconfirmed.metadata.clone()),
        ),
        DestinationOutcome::Failed(failed) => (
            false,
            "failed",
            Value::Null,
            Value::Null,
            json!(failed.detail),
            // `asdict(UploadResult)` always carries `retryable`; its VALUE is
            // `null` when the uploader declared nothing, which is what the
            // shipped document serves for a quota 403 or a missing credential.
            failed
                .declared_retryable
                .then(|| failed.class.as_str() == "retryable"),
            failed.metadata.clone(),
        ),
    };
    let mut entry = serde_json::Map::new();
    // `dataclasses.asdict(UploadResult)` — the MCP document's own shape: every
    // declared field, in declaration order, with `retryable` present as `null`
    // when the uploader declared nothing. (`to_dict()` is the CLI's shape and
    // omits `retryable`; see [`upload_result_to_dict`].)
    entry.insert("success".to_owned(), json!(success));
    entry.insert("post_id".to_owned(), post_id);
    entry.insert("post_url".to_owned(), post_url);
    entry.insert("error".to_owned(), error);
    entry.insert("platform".to_owned(), json!(platform));
    entry.insert("metadata".to_owned(), metadata);
    entry.insert("outcome".to_owned(), json!(status));
    entry.insert(
        "retryable".to_owned(),
        retryable.map_or(Value::Null, |flag| json!(flag)),
    );
    entry.insert("status".to_owned(), json!(status));
    Value::Object(entry)
}

/// `UploadResult.to_dict()` — the CLI's per-destination entry.
///
/// `{success, outcome, status, post_id, post_url, error, platform, metadata}`
/// and, only when the uploader declared a class, `{retryable, terminal}`. This
/// is the shape `_result_to_dict` and `schedule run`'s `post_results` carry;
/// the MCP document is `dataclasses.asdict` instead (see [`mcp_result_entry`]),
/// which always carries `retryable` — `null` when nothing was declared.
#[must_use]
pub fn upload_result_to_dict(platform: &str, outcome: &DestinationOutcome) -> Value {
    let asdict = mcp_result_entry(platform, outcome);
    let mut entry = serde_json::Map::new();
    for key in [
        "success", "outcome", "status", "post_id", "post_url", "error", "platform", "metadata",
    ] {
        if let Some(value) = asdict.get(key) {
            entry.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(flag) = asdict.get("retryable").filter(|value| !value.is_null()) {
        entry.insert("retryable".to_owned(), flag.clone());
        entry.insert(
            "terminal".to_owned(),
            json!(flag.as_bool().is_some_and(|retryable| !retryable)),
        );
    }
    Value::Object(entry)
}

/// The exit code a live run terminates with.
///
/// `post_exit_code`'s rule: a run that published nothing never exits 0. The
/// family comes from the failure text (`post_failure_exit_code`), and a run with
/// no attempted destination is `EXIT_PLATFORM_UNAVAILABLE`.
///
/// Two shapes are easy to get wrong and were pinned by the fixture (removed
/// with the parity harness in M0.2; `tests/live_branches.rs` holds both now —
/// `a_limits_refusal_is_a_deferred_row_with_its_instant` for the first,
/// `a_server_error_is_unconfirmed_and_never_retried` for the second):
///
/// * a **limits refusal** is a deferral, so it exits 0 (the shipped engine's
///   `attempted()` drops a `deferred` row before the verdict);
/// * an **unconfirmed** attempt is not a failure row, so it contributes no code —
///   but it is also not a success, and a run that may have published must not
///   exit 0. It exits 1, the general failure family.
#[must_use]
pub fn live_exit_code(outcome: &LiveOutcome) -> i32 {
    match outcome {
        // A pause is a refusal: nothing published, and the caller must not read
        // it as a deferral it can wait on.
        LiveOutcome::Paused { .. } => 1,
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
                .filter(|entry| counts_as_attempt(entry))
                .map(|entry| entry.platform.as_str())
                .collect();
            if attempted.is_empty() {
                return 0;
            }
            let mut codes: Vec<i32> = report
                .entries()
                .iter()
                .filter(|entry| counts_as_attempt(entry))
                .filter_map(|entry| entry.outcome.as_ref())
                .filter_map(failure_exit_code)
                .collect();
            // An attempt whose outcome is unknown may have published: it is not
            // a failure row, but it is not a success either.
            if codes.is_empty()
                && report
                    .entries()
                    .iter()
                    .any(|entry| matches!(entry.outcome, Some(DestinationOutcome::Unconfirmed(_))))
            {
                return 1;
            }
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

/// Whether a report entry counts as an ATTEMPT for the exit-code verdict.
///
/// The shipped `attempted()` drops only `already_posted`, `deferred` and
/// `skipped_unconnected` rows. A destination the content profile refused
/// (`_content_refusal`, `engine.py:143`) is NOT dropped: it is a real attempt
/// that failed, and its `UNSUPPORTED_FORMAT` sentence maps to
/// `EXIT_PLATFORM_UNAVAILABLE`. The pipeline marks such a row
/// `attempted_this_run = false` (no provider was called), so the verdict asks
/// the outcome's own plan state instead — without this a `schedule run` entry
/// whose only destination cannot publish video exited 0 and was marked
/// `completed` where the shipped engine exits 10 and marks it `failed`.
fn counts_as_attempt(entry: &xpst_pipeline::pipeline::DestinationReport) -> bool {
    if entry.attempted_this_run {
        return true;
    }

    matches!(
        entry.outcome.as_ref(),
        Some(DestinationOutcome::Refused(refused))
            if refused.plan_state == Some(xpst_core::plan::DestinationState::UnsupportedFormat)
    )
}

/// `post_failure_exit_code`: the family one failure belongs to.
///
/// A limits refusal is a deferral, not a failure: the shipped engine's
/// `attempted()` drops it before the verdict, so it contributes no code.
fn failure_exit_code(outcome: &DestinationOutcome) -> Option<i32> {
    let text = match outcome {
        // A provider rate limit is a failure the shipped text path exits 4 on,
        // even though this engine records it as a deferral (it is a wait here
        // and a failure there). A pacing deferral contributes no code.
        DestinationOutcome::Deferred(deferred) => {
            if deferred.source == xpst_pipeline::outcome::DeferSource::RateLimit {
                return Some(4);
            }
            return None;
        }
        DestinationOutcome::Failed(failed) => failed.detail.to_uppercase(),
        DestinationOutcome::Refused(refused) => {
            if refused.source == xpst_pipeline::outcome::RefusalSource::Limits {
                return None;
            }
            refused.detail.to_uppercase()
        }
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

/// The platforms a run reported as `skipped_unconnected`.
fn skipped_unconnected(states: &[Value]) -> Vec<String> {
    states
        .iter()
        .filter(|state| state.get("state").and_then(Value::as_str) == Some("skipped_unconnected"))
        .filter_map(|state| state.get("platform").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// `refusal_envelope`: the ONE envelope for a request refused before any upload.
///
/// Built here (not per surface) so the CLI and the MCP tool report the same
/// per-destination rows, the same blockers and the same content verdict. Every
/// requested destination appears as a failure carrying the refusal reason, and
/// `ok`/`uploaded` are false, so no surface can render a refusal as a success.
fn refusal_cli(
    blockers: &[String],
    content: &Value,
    platforms: &[String],
    caption: &str,
    exit_code: i32,
) -> Value {
    let reason = if blockers.is_empty() {
        "Refused before any upload.".to_owned()
    } else {
        blockers.join(" ")
    };
    let error = format!("{reason} — nothing was uploaded.");
    let mut destinations = Vec::new();
    for platform in platforms {
        destinations.push(json!({
            "platform": platform,
            "attempted": true,
            "success": false,
            "published": false,
            "post_id": Value::Null,
            "post_url": Value::Null,
            "error": error,
            "outcome": "failed",
            "retryable": false,
            "caption": caption,
            "state": "failed",
            "reason": error,
            "is_failure": true,
            "resume_after": Value::Null,
            "connect_command": Value::Null,
        }));
    }
    let captions: serde_json::Map<String, Value> = platforms
        .iter()
        .map(|platform| (platform.clone(), json!(caption)))
        .collect();
    json!({
        "ok": false,
        "dry_run": false,
        "uploaded": false,
        "video_id": "",
        "caption": caption,
        "captions": captions,
        "content_type": content
            .get("effective_content_type")
            .cloned()
            .unwrap_or(Value::Null),
        "requested": platforms,
        "destinations": destinations,
        "uploaded_count": 0,
        "failed_count": platforms.len(),
        "skipped_unconnected_count": 0,
        "skipped_unconnected": [],
        "deferred_count": 0,
        "deferred": [],
        "blockers": blockers,
        "all_success": false,
        "partial_success": false,
        "plan": Value::Null,
        "ready": false,
        "blocked": true,
        "error": Value::Null,
        "content": content,
        "exit_code": exit_code,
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
            metadata: serde_json::Value::Null,
            declared_retryable: true,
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
            metadata: serde_json::Value::Null,
            declared_retryable: true,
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
            metadata: serde_json::Value::Null,
            declared_retryable: true,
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
                cid: Some("bafyrecord".to_owned()),
                handle: Some("xpst-fake.example".to_owned()),
                metadata: serde_json::Map::new(),
            }),
        );
        assert_eq!(entry["post_id"], json!("at://did/app.bsky.feed.post/abc"));
        assert_eq!(entry["success"], json!(true));
        assert_eq!(entry["outcome"], json!("published"));
    }

    #[test]
    fn a_pacing_deferral_is_not_a_failure() {
        let entry = cli_platform_entry(
            "bluesky",
            &DestinationOutcome::Deferred(xpst_pipeline::outcome::DeferredOutcome {
                resume_after_ms: 1_000,
                source: xpst_pipeline::outcome::DeferSource::Pacing,
                detail: "pacing".to_owned(),
                metadata: serde_json::Map::new(),
            }),
        );
        assert_eq!(entry["outcome"], json!("deferred"));
        assert_eq!(entry["success"], json!(false));
        assert_eq!(entry["retryable"], Value::Null);
    }

    /// A pacing deferral's MCP entry is the shipped cooldown branch's own
    /// metadata, served verbatim — not an empty object.
    #[test]
    fn a_pacing_deferral_serves_the_cooldown_branch_metadata() {
        let mut metadata = serde_json::Map::new();
        metadata.insert("deferred".to_owned(), json!(true));
        metadata.insert("cooldown".to_owned(), json!(true));
        metadata.insert("dry_run".to_owned(), json!(false));
        metadata.insert("resume_after".to_owned(), json!("2026-12-05T13:00:00"));
        metadata.insert("remaining_s".to_owned(), json!(3600.0));
        let entry = mcp_result_entry(
            "bluesky",
            &DestinationOutcome::Deferred(xpst_pipeline::outcome::DeferredOutcome {
                resume_after_ms: 1_000,
                source: xpst_pipeline::outcome::DeferSource::Pacing,
                detail: "RATE_LIMIT_COOLDOWN: bluesky cooling".to_owned(),
                metadata,
            }),
        );
        assert_eq!(entry["outcome"], json!("deferred"));
        assert_eq!(entry["metadata"]["cooldown"], json!(true));
        assert_eq!(entry["metadata"]["remaining_s"], json!(3600.0));
        assert_eq!(
            entry["metadata"]["resume_after"],
            json!("2026-12-05T13:00:00")
        );
    }

    /// A limits refusal's MCP entry carries the shipped cooldown branch's
    /// metadata too (the pipeline records it on the refusal), and its CLI entry
    /// is the plan's own `unsupported_format_result` row.
    #[test]
    fn a_limits_refusal_serves_the_cooldown_metadata() {
        let mut metadata = serde_json::Map::new();
        metadata.insert("deferred".to_owned(), json!(true));
        metadata.insert("cooldown".to_owned(), json!(true));
        metadata.insert("dry_run".to_owned(), json!(false));
        metadata.insert("resume_after".to_owned(), json!("2026-12-05T13:00:00"));
        metadata.insert("remaining_s".to_owned(), json!(3600.0));
        let outcome = DestinationOutcome::Refused(xpst_pipeline::outcome::RefusedOutcome {
            code: "COOLDOWN_ACTIVE".to_owned(),
            detail: "cooling".to_owned(),
            source: xpst_pipeline::outcome::RefusalSource::Limits,
            retry_after_ms: Some(3_600_000),
            plan_state: None,
            metadata,
        });
        let entry = mcp_result_entry("bluesky", &outcome);
        assert_eq!(entry["outcome"], json!("failed"));
        assert_eq!(entry["retryable"], json!(false));
        assert_eq!(entry["metadata"]["cooldown"], json!(true));
        assert_eq!(
            entry["metadata"]["resume_after"],
            json!("2026-12-05T13:00:00")
        );
        // The CLI entry is `_result_to_dict` over the plan's own row: no
        // metadata, `retryable: false`, `terminal: true`.
        let cli = cli_platform_entry("bluesky", &outcome);
        assert_eq!(cli["retryable"], json!(false));
        assert_eq!(cli["terminal"], json!(true));
        assert_eq!(cli.get("hint"), None);
    }

    /// The shipped text path has no cooldown gate, so a 429 is the uploader's
    /// own failure: `failed`, `retryable: true`, exit 4 — never a deferral. The
    /// MCP document serves the uploader's own metadata verbatim, and
    /// `retry_after_s` is the provider's number, not a derived wait.
    #[test]
    fn a_provider_rate_limit_is_the_uploaders_failure() {
        let mut metadata = serde_json::Map::new();
        metadata.insert("code".to_owned(), json!("rate_limited"));
        metadata.insert("retry_after_s".to_owned(), json!(900));
        metadata.insert("status".to_owned(), json!(429));
        let outcome = DestinationOutcome::Deferred(xpst_pipeline::outcome::DeferredOutcome {
            resume_after_ms: 901_000,
            source: xpst_pipeline::outcome::DeferSource::RateLimit,
            detail: "BLUESKY_RATE_LIMITED: post was throttled by the PDS (Retry-After: 900)"
                .to_owned(),
            metadata,
        });
        let entry = cli_platform_entry("bluesky", &outcome);
        assert_eq!(entry["outcome"], json!("failed"));
        assert_eq!(entry["status"], json!("failed"));
        assert_eq!(entry["retryable"], json!(true));
        assert_eq!(entry["terminal"], json!(false));
        assert_eq!(failure_exit_code(&outcome), Some(4));

        let result = mcp_result_entry("bluesky", &outcome);
        assert_eq!(result["outcome"], json!("failed"));
        assert_eq!(result["retryable"], json!(true));
        assert_eq!(result["metadata"]["code"], json!("rate_limited"));
        assert_eq!(result["metadata"]["retry_after_s"], json!(900));
        assert_eq!(result["metadata"]["status"], json!(429));
    }

    /// The shipped `describe_remediation` families, in its order, with its
    /// sentences and its own regexes. The hint is part of the compared document,
    /// so a paraphrase is a divergence — this pins the text, not just presence.
    #[test]
    fn the_remediation_hint_is_the_shipped_sentence() {
        // A 429 is NOT the quota family: the shipped regex needs `quota` plus a
        // verb, and "RateLimitExceeded" is not one. So a throttled post gets no
        // hint at all — which is what the captured document shows.
        assert_eq!(
            remediation_hint(
                "bluesky",
                "BLUESKY_RATE_LIMITED: post was throttled by the PDS (Retry-After: 900). \
                 RateLimitExceeded: Too many requests",
            ),
            None
        );

        // Pinned as a LITERAL, not against `QUOTA_HINT`: comparing the constant
        // to itself would pass with the sentence rewritten.
        let quota = remediation_hint("bluesky", "YouTube quota exceeded")
            .expect("a quota failure is the quota family");
        assert_eq!(
            quota,
            "Daily API quota is used up. Run `xpst quota` to see usage. YouTube uploads bill to \
             their own videos.insert bucket — 100 calls/day at 1 unit per call (Google Quota \
             Calculator, updated 2026-11-12; uploads stopped drawing on the shared 10,000-unit \
             pool on 2026-06-01), and xPST's own uploads/day cap may be the limit you hit first. \
             A higher platform allowance requires Google's quota-increase form."
        );

        // The re-auth family needs one of its markers; `BLUESKY_AUTH_FAILED`
        // alone is not one (the shipped regex lists `token expired`,
        // `invalid_grant`, `session expired`, `login required`, `unauthorized`,
        // `401`, `credentials expired`).
        let reauth = remediation_hint(
            "bluesky",
            "BLUESKY_AUTH_FAILED: the PDS rejected this handle/app password \
             (InvalidPassword: bad password). Session expired.",
        )
        .expect("a session-expired failure is the re-auth family");
        assert_eq!(
            reauth,
            "Re-authorize the platform (takes under a minute; the new token is stored \
             encrypted): xpst connect bluesky"
        );

        // Quota is checked before auth: "quota exceeded" never means re-auth.
        let both = remediation_hint("bluesky", "quota exceeded and the token expired")
            .expect("the quota family wins");
        assert!(both.starts_with("Daily API quota is used up."), "{both}");

        // No known family: no invented advice.
        assert_eq!(
            remediation_hint("bluesky", "InvalidRequest: record is too long"),
            None
        );
    }

    /// The three shipped regexes, pinned on the inputs a hand-rolled word split
    /// got wrong in both directions: `\s*` matches ZERO whitespace, so
    /// `quotaexceeded` and `dailyquota` are the quota family, while `quota:
    /// limit` is not (the colon is not whitespace). `access\s*denied` and
    /// `token\s*expired` behave the same way.
    #[test]
    fn the_shipped_regexes_are_reproduced_exactly() {
        for text in [
            "quotaexceeded",
            "quota  exceeded",
            "quota\texceeded",
            "dailyquota",
            "quota limit",
            "QUOTA EXCEEDED",
        ] {
            assert!(
                remediation_hint("bluesky", text)
                    .is_some_and(|hint| hint.starts_with("Daily API quota is used up.")),
                "{text:?} must be the quota family"
            );
        }
        for text in ["quota: limit", "quota-limit", "quota_limit", "rate limited"] {
            assert_eq!(
                remediation_hint("bluesky", text),
                None,
                "{text:?} must not be the quota family"
            );
        }
        for text in ["accessdenied", "access  denied", "unauthorizedclient"] {
            assert_eq!(
                remediation_hint("bluesky", text),
                Some(DEFAULT_SCOPE_HINT.to_owned()),
                "{text:?} must be the scope family"
            );
        }
        for text in ["tokenexpired", "sessionexpired", "loginrequired", "x401y"] {
            assert_eq!(
                remediation_hint("bluesky", text),
                Some(
                    "Re-authorize the platform (takes under a minute; the new token is stored \
                     encrypted): xpst connect bluesky"
                        .to_owned()
                ),
                "{text:?} must be the re-auth family"
            );
        }
        // A per-platform scope sentence, and the default for one with none.
        assert_eq!(
            remediation_hint("youtube", "missing scope"),
            Some(SCOPE_HINTS[0].1.to_owned())
        );
        assert_eq!(
            remediation_hint("bluesky", "missing scope"),
            Some(DEFAULT_SCOPE_HINT.to_owned())
        );
    }
}
