//! The batch verdict: one aggregate answer for a run that posted several items.
//!
//! Parity target: `src/xpst/services/batch_outcome.py` (`batch_outcome`,
//! `post_exit_code`, `post_failure_exit_code`, `attempted`,
//! `skipped_unconnected`) as used by `xpst run`, `xpst backfill` and
//! `xpst schedule run`.
//!
//! The rule, once, for every surface:
//!
//! * **Posting rule.** A post where nothing was published never exits `0`. When
//!   every attempted destination failed, the code names the shared reason: `4`
//!   quota / rate limit, `3` authentication, `10` no destination was attempted
//!   at all or every destination is unavailable / refused the media, `1` for
//!   anything else including a mix. A partial success exits `0`.
//! * **Batch rule.** The same families, aggregated per result: `0` when at least
//!   one result published something, or when there was nothing to do at all;
//!   otherwise the shared family of the results that failed.
//!
//! Three row shapes are *not* attempts and must not decide the verdict: an
//! idempotent `already_posted` no-op, a `deferred` row (G11: the window will
//! post it later), and a `skipped_unconnected` row (R3: the account is not
//! connected, nothing was attempted there). Counting any of them as a failure is
//! how "you haven't connected Threads" became a failed run.

use serde_json::{json, Value};

use crate::live::LiveOutcome;
use crate::report::live_exit_code;

/// `EXIT_SUCCESS`.
pub const EXIT_SUCCESS: i32 = 0;
/// `EXIT_GENERAL`.
pub const EXIT_GENERAL: i32 = 1;
/// `EXIT_AUTH_FAILURE`.
pub const EXIT_AUTH_FAILURE: i32 = 3;
/// `EXIT_RATE_LIMIT`.
pub const EXIT_RATE_LIMIT: i32 = 4;
/// `EXIT_PLATFORM_UNAVAILABLE`.
pub const EXIT_PLATFORM_UNAVAILABLE: i32 = 10;

/// `POST_RATE_MARKERS`, in the shipped order.
const POST_RATE_MARKERS: [&str; 5] = [
    "QUOTA_EXHAUSTED",
    "RATE_LIMITED",
    "RATE_LIMIT",
    "TOO MANY REQUESTS",
    "429",
];
/// `POST_AUTH_MARKERS`, in the shipped order.
const POST_AUTH_MARKERS: [&str; 11] = [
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
];
/// `POST_UNAVAILABLE_MARKERS`, in the shipped order.
const POST_UNAVAILABLE_MARKERS: [&str; 6] = [
    "NEEDS_URL",
    "UNSUPPORTED",
    "NOT SUPPORTED",
    "UNAVAILABLE",
    "NOT AVAILABLE",
    "DISABLED",
];

/// `POST_EXIT_CODE_LABELS`.
#[must_use]
pub fn post_exit_code_label(code: i32) -> &'static str {
    match code {
        EXIT_AUTH_FAILURE => "authentication failed",
        EXIT_RATE_LIMIT => "quota or rate limit reached",
        EXIT_PLATFORM_UNAVAILABLE => "destination unavailable",
        _ => "post failed",
    }
}

/// `post_failure_message(exit_code)`.
#[must_use]
pub fn post_failure_message(code: i32) -> String {
    format!(
        "nothing was published — {} (exit code {code}).",
        post_exit_code_label(code)
    )
}

/// `post_failure_exit_code(error)`: the family one destination's failure is in.
///
/// Quota is checked before auth, because "quota exceeded" never means
/// re-authenticate.
#[must_use]
pub fn post_failure_exit_code(error: Option<&str>) -> i32 {
    let text = error.unwrap_or_default().to_uppercase();
    for (markers, code) in [
        (&POST_RATE_MARKERS[..], EXIT_RATE_LIMIT),
        (&POST_AUTH_MARKERS[..], EXIT_AUTH_FAILURE),
        (&POST_UNAVAILABLE_MARKERS[..], EXIT_PLATFORM_UNAVAILABLE),
    ] {
        if markers.iter().any(|marker| text.contains(marker)) {
            return code;
        }
    }
    EXIT_GENERAL
}

/// One destination row of a batch result, as the verdict reads it.
///
/// The fields are the ones `UploadResult` carries that the rule consults:
/// `success`, `error`, and the metadata markers that make a row a non-attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Row {
    /// The destination name.
    pub platform: String,
    /// Whether the destination accepted the post.
    pub success: bool,
    /// The uploader's own sentence, when it failed.
    pub error: Option<String>,
    /// `metadata.already_posted` — an idempotent no-op.
    pub already_posted: bool,
    /// `metadata.deferred` — the window or a cooldown will post it later.
    pub deferred: bool,
    /// `metadata.state == "skipped_unconnected"`.
    pub skipped_unconnected: bool,
    /// `metadata.state == "unsupported_format"` — a destination the content
    /// profile refused BEFORE `upload_to_platform` (`engine.py:143`).
    ///
    /// The shipped `attempted()` does NOT drop this row: `_content_refusal`
    /// settles it in `post_manual`/`_process_video` and the row is a real
    /// attempt that failed, so it decides the verdict (`UNSUPPORTED` →
    /// `EXIT_PLATFORM_UNAVAILABLE`). Reading it as a non-attempt made a
    /// `schedule run` entry whose only destination cannot publish video report
    /// SUCCESS (exit 0, entry `completed`) where the shipped engine exits 10
    /// and marks the entry `failed`.
    pub unsupported_format: bool,
}

impl Row {
    /// A row from a `platforms.<p>` document (`_result_to_dict`'s shape).
    #[must_use]
    pub fn from_entry(platform: &str, entry: &Value) -> Self {
        Self {
            platform: platform.to_string(),
            success: entry
                .get("success")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            error: entry
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string),
            already_posted: false,
            deferred: entry.get("outcome").and_then(Value::as_str) == Some("deferred"),
            skipped_unconnected: false,
            unsupported_format: false,
        }
    }

    /// `attempted()`: a row an uploader actually ran for.
    #[must_use]
    pub fn is_attempt(&self) -> bool {
        !self.already_posted && !self.deferred && !self.skipped_unconnected
    }
}

/// One result of a batch: a video (or a schedule entry) and its destinations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatchResult {
    /// The `video_id` the result is keyed on.
    pub video_id: String,
    /// The destination rows, in the order the engine produced them.
    pub rows: Vec<Row>,
}

impl BatchResult {
    /// The rows an uploader actually ran for.
    #[must_use]
    pub fn attempts(&self) -> Vec<&Row> {
        self.rows.iter().filter(|row| row.is_attempt()).collect()
    }

    /// The rows skipped because their destination is not connected.
    #[must_use]
    pub fn skipped(&self) -> Vec<&Row> {
        self.rows
            .iter()
            .filter(|row| row.skipped_unconnected)
            .collect()
    }
}

/// `post_exit_code(result, requested)`: the exit code for one result.
#[must_use]
pub fn post_exit_code(result: &BatchResult, requested: Option<&[String]>) -> i32 {
    if result.rows.is_empty() {
        // Nothing was attempted (no destination was available/enabled), so
        // nothing was posted: a failure, not a silent success.
        return EXIT_PLATFORM_UNAVAILABLE;
    }
    let attempts = result.attempts();
    if attempts.is_empty() {
        // Every destination was already posted (or deferred, or unconnected):
        // nothing to do, nothing failed.
        return EXIT_SUCCESS;
    }
    if attempts.iter().any(|row| row.success) {
        return EXIT_SUCCESS;
    }
    let mut codes: Vec<i32> = attempts
        .iter()
        .map(|row| post_failure_exit_code(row.error.as_deref()))
        .collect();
    // A requested destination with no result row was never attempted at all
    // (its uploader is not available) — that failed the caller too.
    //
    // `requested` is the caller's own list, and the shipped `post_exit_code`
    // reads it as a SET: `requested_norm - {rows}`. A batch command passes the
    // destinations it resolved, so a row the plan settled as
    // `skipped_unconnected`/`unsupported_format` IS present and contributes no
    // extra code — the row's own sentence already decided the family. Asking
    // per row instead (`.any(...)`) added `EXIT_PLATFORM_UNAVAILABLE` for every
    // such row, which turned a single `Outside posting hours (8am-11pm),
    // deferred` failure into a two-code mix and exited 1 where the shipped
    // engine exits 10.
    if let Some(requested) = requested {
        let present: Vec<String> = result
            .rows
            .iter()
            .map(|row| row.platform.trim().to_lowercase())
            .collect();
        let missing = requested
            .iter()
            .map(|name| name.trim().to_lowercase())
            .filter(|name| !name.is_empty())
            .any(|name| !present.contains(&name));
        if missing {
            codes.push(EXIT_PLATFORM_UNAVAILABLE);
        }
    }
    codes.sort_unstable();
    codes.dedup();
    match codes.as_slice() {
        [single] => *single,
        _ => EXIT_GENERAL,
    }
}

/// `batch_outcome(results)`: the aggregate verdict, as data.
#[must_use]
pub fn batch_outcome(results: &[BatchResult]) -> Value {
    let mut failed_destinations: Vec<Value> = Vec::new();
    let mut skipped_destinations: Vec<Value> = Vec::new();
    let mut attempted_count = 0usize;
    let mut published_count = 0usize;
    let mut skipped_count = 0usize;
    let mut outcomes: Vec<i32> = Vec::new();

    for result in results {
        let attempts = result.attempts();
        attempted_count += attempts.len();
        published_count += attempts.iter().filter(|row| row.success).count();
        let skipped = result.skipped();
        skipped_count += skipped.len();
        for row in &skipped {
            skipped_destinations.push(json!({
                "video_id": result.video_id,
                "platform": row.platform,
                "state": "skipped_unconnected",
                "reason": row.error,
            }));
        }
        for row in &attempts {
            if row.success {
                continue;
            }
            let code = post_failure_exit_code(row.error.as_deref());
            failed_destinations.push(json!({
                "video_id": result.video_id,
                "platform": row.platform,
                "attempted": true,
                "error": row.error,
                "exit_code": code,
                "reason": post_exit_code_label(code),
            }));
        }
        let code = post_exit_code(result, None);
        outcomes.push(code);
        if code != EXIT_SUCCESS && attempts.is_empty() {
            // No destination row at all: nothing could be attempted for this
            // video, which is its own failure (exit 10) and deserves a name.
            failed_destinations.push(json!({
                "video_id": result.video_id,
                "platform": Value::Null,
                "attempted": false,
                "error": Value::Null,
                "exit_code": code,
                "reason": "no destination was attempted",
            }));
        }
    }

    let exit_code = if outcomes.is_empty() || outcomes.contains(&EXIT_SUCCESS) {
        EXIT_SUCCESS
    } else {
        // The shipped `batch_outcome` reads the failed codes as a SET
        // (`failed_codes.pop()`), so two results that failed for the SAME
        // family exit that family — not `EXIT_GENERAL`. Sorting and taking the
        // first was a different rule: two `Outside posting hours … deferred`
        // results (both exit 10) exited 1.
        let mut failed: Vec<i32> = outcomes
            .iter()
            .copied()
            .filter(|code| *code != EXIT_SUCCESS)
            .collect();
        failed.sort_unstable();
        failed.dedup();
        match failed.as_slice() {
            [single] => *single,
            _ => EXIT_GENERAL,
        }
    };

    let status = if results.is_empty() {
        "nothing_to_do"
    } else if exit_code == EXIT_SUCCESS && attempted_count == 0 && skipped_count > 0 {
        // Every destination was requested but not connected: nothing attempted,
        // nothing failed (R3). Not "nothing to do" — the caller asked, and the
        // skips name the connect command.
        "skipped"
    } else if exit_code == EXIT_SUCCESS && attempted_count == 0 {
        "nothing_to_do"
    } else if exit_code != EXIT_SUCCESS {
        "failed"
    } else if !failed_destinations.is_empty() {
        "partial"
    } else {
        "published"
    };

    json!({
        "status": status,
        "exit_code": exit_code,
        "results": results.len(),
        "attempted": attempted_count,
        "published": published_count,
        "skipped_unconnected": skipped_count,
        "failed": failed_destinations.len(),
        "failed_destinations": failed_destinations,
        "skipped_destinations": skipped_destinations,
    })
}

/// `aggregate_batch_exit_code(results)`.
#[must_use]
pub fn aggregate_batch_exit_code(results: &[BatchResult]) -> i32 {
    batch_outcome(results)["exit_code"]
        .as_i64()
        .unwrap_or(EXIT_GENERAL as i64) as i32
}

/// One result from a live publish outcome, as the batch rule reads it.
///
/// The live document's `platforms.<p>` rows are `_result_to_dict`'s shape, so
/// the batch verdict and the per-post document cannot disagree about a row: a
/// `deferred` row is a deferral here because it is one there.
#[must_use]
pub fn result_from_live(video_id: &str, outcome: &LiveOutcome) -> BatchResult {
    let mut rows = Vec::new();
    if let LiveOutcome::Published { report, .. } = outcome {
        for entry in report.entries() {
            let Some(destination) = entry.outcome.as_ref() else {
                continue;
            };
            let document = crate::report::cli_platform_entry(&entry.platform, destination);
            let mut row = Row::from_entry(&entry.platform, &document);
            row.deferred = document.get("outcome").and_then(Value::as_str) == Some("deferred");
            // The shipped `attempted()` reads `metadata.deferred`, not the
            // outcome word: the anti-bot gate's row is `success=False,
            // outcome="failed"` carrying `metadata={"deferred": True,
            // "resume_after": …}`, and a batch whose only rows are that gate's
            // answer is "nothing was attempted" (exit 0), not a failure. The
            // CLI entry does not carry `metadata`, so the outcome itself is
            // asked.
            if let xpst_pipeline::outcome::DestinationOutcome::Failed(failed) = destination {
                if failed
                    .metadata
                    .get("deferred")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    row.deferred = true;
                }
            }
            // The shipped `_process_video` records an idempotent `already_posted`
            // no-op as `UploadResult(success=True, metadata={"already_posted":
            // True})`, and `attempted()` reads that metadata marker — not the
            // outcome word — to decide the row was never attempted. Without it a
            // run whose only remaining destination was already posted counted as
            // an attempt and the batch exited 10 where Python exited 0.
            row.already_posted = matches!(
                destination,
                xpst_pipeline::outcome::DestinationOutcome::SkippedDuplicate(_)
            );
            // `attempted()` also drops a row whose `metadata.state` is
            // `skipped_unconnected` (R3: the account is not connected, nothing
            // was attempted there, and it is not a failure). The CLI entry does
            // not carry `metadata`, so the outcome's own plan verdict is asked —
            // without it a batch whose only row was a requested-but-unconnected
            // destination counted as an attempt and exited 1 where Python
            // exited 0.
            row.skipped_unconnected = matches!(
                destination,
                xpst_pipeline::outcome::DestinationOutcome::Refused(refused)
                    if refused.plan_state
                        == Some(xpst_core::plan::DestinationState::SkippedUnconnected)
            );
            // `attempted()` keeps a row the content profile refused: the shipped
            // `_content_refusal` settles it BEFORE `upload_to_platform` and the
            // row is a real attempt that failed (`UNSUPPORTED_FORMAT` →
            // `EXIT_PLATFORM_UNAVAILABLE`). The CLI entry carries no `metadata`,
            // so the outcome's own plan verdict is asked — without it a
            // `schedule run` entry whose only destination cannot publish video
            // counted as a non-attempt and the entry was marked `completed`
            // where the shipped engine marks it `failed` and exits 10.
            row.unsupported_format = matches!(
                destination,
                xpst_pipeline::outcome::DestinationOutcome::Refused(refused)
                    if refused.plan_state
                        == Some(xpst_core::plan::DestinationState::UnsupportedFormat)
            );
            rows.push(row);
        }
    }
    BatchResult {
        video_id: video_id.to_string(),
        rows,
    }
}

/// The exit code a batch of live outcomes would exit with.
///
/// A batch of one is the per-post verdict (`live_exit_code`), which is what the
/// shipped `run` reports for a single video; a batch of several aggregates the
/// same way `backfill` does.
#[must_use]
pub fn batch_exit_code(outcomes: &[LiveOutcome]) -> i32 {
    if outcomes.len() == 1 {
        return live_exit_code(&outcomes[0]);
    }
    let results: Vec<BatchResult> = outcomes
        .iter()
        .enumerate()
        .map(|(index, outcome)| result_from_live(&format!("result-{index}"), outcome))
        .collect();
    aggregate_batch_exit_code(&results)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(platform: &str, success: bool, error: Option<&str>) -> Row {
        Row {
            platform: platform.to_string(),
            success,
            error: error.map(str::to_string),
            ..Row::default()
        }
    }

    #[test]
    fn the_failure_families_are_checked_in_the_shipped_order() {
        assert_eq!(
            post_failure_exit_code(Some("QUOTA_EXHAUSTED: daily limit")),
            EXIT_RATE_LIMIT
        );
        assert_eq!(
            post_failure_exit_code(Some("YOUTUBE_UPLOAD_ERROR: credentials expired")),
            EXIT_AUTH_FAILURE
        );
        assert_eq!(
            post_failure_exit_code(Some("THREADS_NEEDS_URL: needs a url")),
            EXIT_PLATFORM_UNAVAILABLE
        );
        assert_eq!(post_failure_exit_code(Some("something else")), EXIT_GENERAL);
        // Quota wins over auth: "quota exceeded" never means re-authenticate.
        assert_eq!(
            post_failure_exit_code(Some("QUOTA_EXHAUSTED: unauthorized")),
            EXIT_RATE_LIMIT
        );
    }

    #[test]
    fn a_partial_success_is_a_success() {
        let result = BatchResult {
            video_id: "v".to_string(),
            rows: vec![
                row("youtube", true, None),
                row("x", false, Some("X_POST_TEXT_ERROR: boom")),
            ],
        };
        assert_eq!(post_exit_code(&result, None), EXIT_SUCCESS);
        let outcome = batch_outcome(std::slice::from_ref(&result));
        assert_eq!(outcome["status"], "partial");
        assert_eq!(outcome["exit_code"], 0);
        assert_eq!(outcome["failed_destinations"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn nothing_attempted_is_nothing_to_do() {
        let result = BatchResult {
            video_id: "v".to_string(),
            rows: vec![Row {
                platform: "youtube".to_string(),
                success: true,
                already_posted: true,
                ..Row::default()
            }],
        };
        assert_eq!(post_exit_code(&result, None), EXIT_SUCCESS);
        assert_eq!(batch_outcome(&[result])["status"], "nothing_to_do");
    }

    #[test]
    fn a_deferral_is_not_a_failure() {
        let result = BatchResult {
            video_id: "v".to_string(),
            rows: vec![Row {
                platform: "youtube".to_string(),
                success: false,
                deferred: true,
                error: Some("Outside posting hours (8am-11pm), deferred".to_string()),
                ..Row::default()
            }],
        };
        assert_eq!(post_exit_code(&result, None), EXIT_SUCCESS);
        assert_eq!(batch_outcome(&[result])["status"], "nothing_to_do");
    }

    #[test]
    fn an_unconnected_destination_is_skipped_not_failed() {
        let result = BatchResult {
            video_id: "v".to_string(),
            rows: vec![Row {
                platform: "threads".to_string(),
                success: false,
                skipped_unconnected: true,
                error: Some("Threads is not connected".to_string()),
                ..Row::default()
            }],
        };
        assert_eq!(post_exit_code(&result, None), EXIT_SUCCESS);
        let outcome = batch_outcome(&[result]);
        assert_eq!(outcome["status"], "skipped");
        assert_eq!(outcome["skipped_unconnected"], 1);
    }

    #[test]
    fn a_batch_where_everything_failed_names_the_family() {
        let result = BatchResult {
            video_id: "v".to_string(),
            rows: vec![
                row("youtube", false, Some("QUOTA_EXHAUSTED: daily")),
                row("x", false, Some("RATE_LIMITED: slow down")),
            ],
        };
        let outcome = batch_outcome(&[result]);
        assert_eq!(outcome["status"], "failed");
        assert_eq!(outcome["exit_code"], EXIT_RATE_LIMIT);
    }

    #[test]
    fn a_mixed_failure_batch_is_the_general_family() {
        let result = BatchResult {
            video_id: "v".to_string(),
            rows: vec![
                row("youtube", false, Some("QUOTA_EXHAUSTED: daily")),
                row("x", false, Some("X_POST_TEXT_ERROR: boom")),
            ],
        };
        assert_eq!(batch_outcome(&[result])["exit_code"], EXIT_GENERAL);
    }

    #[test]
    fn an_empty_batch_is_nothing_to_do() {
        let outcome = batch_outcome(&[]);
        assert_eq!(outcome["status"], "nothing_to_do");
        assert_eq!(outcome["exit_code"], 0);
    }

    #[test]
    fn a_result_with_no_rows_fails_with_the_unavailable_family() {
        let result = BatchResult {
            video_id: "v".to_string(),
            rows: Vec::new(),
        };
        let outcome = batch_outcome(&[result]);
        assert_eq!(outcome["exit_code"], EXIT_PLATFORM_UNAVAILABLE);
        assert_eq!(
            outcome["failed_destinations"][0]["reason"],
            "no destination was attempted"
        );
    }

    #[test]
    fn the_source_filter_runs_before_the_limit() {
        // `engine.py:1354-1363`: the source filter is applied to the whole map
        // and the limit slices the FILTERED list, so a record from another
        // source cannot consume the budget. `xpst_backfill {"source": "tiktok"}`
        // over a youtube record must select nothing.
        let state = serde_json::json!({
            "posted_videos": {
                "ytclip": {"caption": "yt", "source_platform": "youtube", "posted_to": {}},
                "ttclip": {"caption": "tt", "source_platform": "tiktok", "posted_to": {}},
            }
        });
        let targets = vec!["youtube".to_string()];
        let all = candidates_for_source(&state, &targets, 10, None);
        assert_eq!(all.len(), 2);
        let tiktok = candidates_for_source(&state, &targets, 10, Some("tiktok"));
        assert_eq!(tiktok.len(), 1);
        assert_eq!(tiktok[0].video_id, "ttclip");
        // The limit applies to the filtered list: `limit 1` still finds ttclip
        // even though ytclip comes first in store order.
        let limited = candidates_for_source(&state, &targets, 1, Some("tiktok"));
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].video_id, "ttclip");
        // A source nothing came from selects nothing.
        assert!(candidates_for_source(&state, &targets, 10, Some("instagram")).is_empty());
    }

    /// A candidate's `missing` set is its OWN, not the requested target set.
    ///
    /// The shipped `engine.backfill` → `post_manual(missing_platforms)` asks the
    /// anti-bot gate per candidate with that candidate's own missing set
    /// (`engine.py:1370-1371`), so a record already posted to one requested
    /// destination is not stamped with a gate failure for it. The MCP
    /// `xpst_backfill` asked the gate once with the REQUESTED set, which is the
    /// defect this pins: the selection half must hand the gate the per-record
    /// set, and a fully posted record must not be a candidate at all.
    #[test]
    fn a_candidate_carries_its_own_missing_set() {
        let state = serde_json::json!({
            "posted_videos": {
                "half": {
                    "caption": "half",
                    "source_platform": "tiktok",
                    "posted_to": {"youtube": {"id": "abc"}},
                },
                "none": {
                    "caption": "none",
                    "source_platform": "tiktok",
                    "posted_to": {},
                },
                "full": {
                    "caption": "full",
                    "source_platform": "tiktok",
                    "posted_to": {"youtube": {"id": "abc"}, "x": {"id": "1"}},
                },
            }
        });
        let targets = vec!["youtube".to_string(), "x".to_string()];
        let selected = candidates_for_source(&state, &targets, 10, Some("tiktok"));
        let by_id: std::collections::BTreeMap<&str, &Vec<String>> = selected
            .iter()
            .map(|candidate| (candidate.video_id.as_str(), &candidate.missing))
            .collect();
        // The record already posted to youtube is missing ONLY x.
        assert_eq!(by_id["half"], &vec!["x".to_string()]);
        // The record posted nowhere is missing both, in target order.
        assert_eq!(by_id["none"], &vec!["youtube".to_string(), "x".to_string()]);
        // The fully posted record is not a candidate at all.
        assert!(!by_id.contains_key("full"));
    }

    /// The gate's rows are built from the REQUESTED set, and a destination that
    /// is already live or not connected is never stamped with the gate's
    /// sentence.
    ///
    /// The shipped `_process_video` walks its destinations in order and settles
    /// `state.is_video_posted` (`engine.py:726`) and the missing uploader
    /// (`engine.py:832-836`) BEFORE `upload_to_platform` asks the anti-bot gate.
    /// Asking the gate with the whole requested set reported an already-live
    /// destination FAILED and dropped an unconnected one entirely.
    #[test]
    fn the_gate_settles_already_posted_and_unconnected_destinations_first() {
        // 02:00 in the PROCESS's own zone, so the window is closed whatever zone
        // the runner is in (a hardcoded epoch is a zone-dependent test).
        let outside = jiff::civil::date(2026, 12, 9)
            .at(2, 0, 0, 0)
            .to_zoned_datetime(crate::window::local_zone())
            .expect("02:00 exists on 2026-12-09 in every zone this test runs in")
            .timestamp()
            .as_millisecond()
            .to_string();
        let env = move |name: &str| (name == "XPST_NOW_MS").then(|| outside.clone());
        let targets = vec![
            "youtube".to_string(),
            "x".to_string(),
            "threads".to_string(),
        ];
        let connected = vec!["youtube".to_string(), "x".to_string()];
        let already_posted = vec!["youtube".to_string()];
        let refusal = crate::candidates::batch_window_refusal_for(
            &env,
            &targets,
            &connected,
            &already_posted,
        )
        .expect("the window is closed at 02:00 local");
        let LiveOutcome::Published { report, states, .. } = &refusal else {
            panic!("a gate refusal is a Published outcome with failed rows");
        };
        let words: Vec<(&str, &str)> = states
            .iter()
            .map(|state| {
                (
                    state["platform"].as_str().unwrap_or(""),
                    state["state"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            words,
            vec![
                ("youtube", "posted"),
                ("x", "failed"),
                ("threads", "skipped_unconnected"),
            ],
            "the gate must not stamp an already-live or unconnected destination"
        );
        // The already-posted row is an `already_posted` no-op, not an attempt.
        let youtube = report
            .entries()
            .iter()
            .find(|entry| entry.platform == "youtube")
            .expect("youtube has a row");
        assert!(!youtube.attempted_this_run);
        assert!(matches!(
            youtube.outcome,
            Some(xpst_pipeline::outcome::DestinationOutcome::SkippedDuplicate(_))
        ));
        // The unconnected row carries the shipped `skipped_unconnected_result`
        // sentence, not the gate's.
        let threads = report
            .entries()
            .iter()
            .find(|entry| entry.platform == "threads")
            .expect("threads has a row");
        assert!(!threads.attempted_this_run);
        let Some(xpst_pipeline::outcome::DestinationOutcome::Refused(refused)) = &threads.outcome
        else {
            panic!("an unconnected destination is a plan refusal");
        };
        assert_eq!(
            refused.detail,
            "SKIPPED_UNCONNECTED: threads is not connected, so nothing was published there. \
             Connect it with `xpst connect threads`."
        );
        assert_eq!(
            refused.plan_state,
            Some(xpst_core::plan::DestinationState::SkippedUnconnected)
        );
    }

    /// A batch row for a requested-but-unconnected destination is a SKIP, not an
    /// attempt: the batch verdict reads it as `skipped` and exits 0.
    ///
    /// `attempted()` drops a row whose `metadata.state` is `skipped_unconnected`
    /// (R3). `Row::from_entry` never set the flag, so the `skipped` branch of
    /// `batch_outcome` was unreachable in production and a batch whose only row
    /// was an unconnected destination exited 1 where Python exited 0.
    #[test]
    fn an_unconnected_row_is_a_skip_not_an_attempt() {
        let outcome = LiveOutcome::Published {
            composition: Box::new(crate::compose::Composition::window_refusal(&[
                "threads".to_string()
            ])),
            report: Box::new(xpst_pipeline::pipeline::PlanReport::from_entries(
                "plan",
                vec![xpst_pipeline::pipeline::DestinationReport::from_outcome(
                    "threads",
                    crate::candidates::skipped_unconnected_outcome("threads"),
                )],
            )),
            states: Vec::new(),
            status: "skipped".to_owned(),
            video_id: "v".to_owned(),
            caption: String::new(),
            captions: std::collections::BTreeMap::new(),
            rate_limits: Vec::new(),
            cooldown_write_error: None,
            now_ms: 0,
        };
        let result = result_from_live("v", &outcome);
        assert_eq!(result.rows.len(), 1);
        assert!(result.rows[0].skipped_unconnected);
        assert!(result.attempts().is_empty());
        assert_eq!(post_exit_code(&result, None), EXIT_SUCCESS);
        let verdict = batch_outcome(std::slice::from_ref(&result));
        assert_eq!(verdict["status"], "skipped");
        assert_eq!(verdict["exit_code"], EXIT_SUCCESS);
        assert_eq!(verdict["skipped_unconnected"], 1);
    }

    /// A destination the content profile refused is an ATTEMPT, not a skip.
    ///
    /// The shipped `attempted()` drops only `already_posted`/`deferred`/
    /// `skipped_unconnected`; `_content_refusal` settles a destination BEFORE
    /// `upload_to_platform` and the row is a real attempt that failed, so
    /// `UNSUPPORTED_FORMAT` maps to `EXIT_PLATFORM_UNAVAILABLE`. Reading it as a
    /// non-attempt made a `schedule run` entry whose only destination cannot
    /// publish video report SUCCESS (exit 0, entry `completed`) where the
    /// shipped engine exits 10 and marks the entry `failed`.
    #[test]
    fn a_content_refused_row_is_an_attempt_that_fails() {
        let outcome = LiveOutcome::Published {
            composition: Box::new(crate::compose::Composition::window_refusal(&[
                "bluesky".to_string()
            ])),
            report: Box::new(xpst_pipeline::pipeline::PlanReport::from_entries(
                "plan",
                vec![xpst_pipeline::pipeline::DestinationReport::from_outcome(
                    "bluesky",
                    crate::candidates::unsupported_format_outcome("bluesky", "video"),
                )],
            )),
            states: Vec::new(),
            status: "failed".to_owned(),
            video_id: "v".to_owned(),
            caption: String::new(),
            captions: std::collections::BTreeMap::new(),
            rate_limits: Vec::new(),
            cooldown_write_error: None,
            now_ms: 0,
        };
        let result = result_from_live("v", &outcome);
        assert_eq!(result.rows.len(), 1);
        assert!(result.rows[0].unsupported_format);
        assert!(!result.rows[0].skipped_unconnected);
        assert_eq!(
            result.attempts().len(),
            1,
            "a content refusal is an attempt"
        );
        assert_eq!(post_exit_code(&result, None), EXIT_PLATFORM_UNAVAILABLE);
        let verdict = batch_outcome(std::slice::from_ref(&result));
        assert_eq!(verdict["status"], "failed");
        assert_eq!(verdict["exit_code"], EXIT_PLATFORM_UNAVAILABLE);
        // …and the per-post verdict agrees, which is what `schedule run` reads.
        assert_eq!(
            crate::report::live_exit_code(&outcome),
            EXIT_PLATFORM_UNAVAILABLE
        );
    }

    // ── The target-resolution rule ─────────────────────────────────────────
    //
    // `backfill` and `failures retry` resolve a record to a local file by two
    // DIFFERENT shipped rules, and both surfaces must agree with the engine.
    // These tests pin the rule itself; the CLI/MCP rows pin the documents.

    /// A scratch directory, removed on drop.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xpst-target-{name}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("scratch dir");
            Self(dir)
        }

        fn write(&self, name: &str, body: &str) -> std::path::PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, body).expect("seed file");
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn backfill_resolves_the_records_own_mp4_and_nothing_else() {
        let dir = Scratch::new("backfill-own");
        let expected = dir.write("clip1.mp4", "x");
        // A `.mov` beside it is NOT the backfill target: the shipped rule is
        // `<video_id>.mp4`, one extension, no search.
        dir.write("clip1.mov", "x");
        assert_eq!(
            resolve_backfill_target(&dir.0, "clip1").expect("the record's own file"),
            expected
        );
    }

    #[test]
    fn backfill_reports_a_missing_file_as_a_typed_failure() {
        let dir = Scratch::new("backfill-missing");
        // The file exists under a different extension — still missing, because
        // the shipped rule does not search.
        dir.write("clip1.mov", "x");
        let failure = resolve_backfill_target(&dir.0, "clip1").expect_err("no clip1.mp4");
        assert_eq!(
            failure,
            TargetFailure::BackfillFileMissing {
                video_id: "clip1".to_string(),
                path: dir.0.join("clip1.mp4"),
            }
        );
        assert_eq!(
            failure.message(),
            "Video file not found for backfill: clip1"
        );
        // The shipped `engine.backfill` only logs this, so there is no code.
        assert_eq!(failure.code(), None);
    }

    #[test]
    fn retry_searches_on_the_composite_ids_tail() {
        let dir = Scratch::new("retry-tail");
        let expected = dir.write("tiktok-123.mp4", "x");
        assert_eq!(
            resolve_retry_target(&dir.0, "tiktok:123").expect("the tail match"),
            expected
        );
    }

    #[test]
    fn retry_takes_the_first_match_in_sorted_order() {
        let dir = Scratch::new("retry-sorted");
        // Two files contain the suffix; the sorted-first one wins, which is what
        // `sorted(download_dir.glob(...))[0]` does.
        dir.write("clip-b.mp4", "x");
        let first = dir.write("clip-a.mp4", "x");
        assert_eq!(
            resolve_retry_target(&dir.0, "clip").expect("a match"),
            first
        );
    }

    #[test]
    fn retry_accepts_every_video_suffix_and_refuses_the_rest() {
        let dir = Scratch::new("retry-suffixes");
        for suffix in VIDEO_SUFFIXES {
            let scratch = Scratch::new(&format!("retry-suffix-{}", suffix.trim_start_matches('.')));
            let expected = scratch.write(&format!("clip{suffix}"), "x");
            assert_eq!(
                resolve_retry_target(&scratch.0, "clip").expect("a video suffix"),
                expected,
                "{suffix} is a retry target"
            );
        }
        // A text file beside the media is not a target.
        dir.write("clip.txt", "x");
        let failure = resolve_retry_target(&dir.0, "clip").expect_err("no video file");
        assert_eq!(failure.code(), Some(RETRY_NO_LOCAL_FILE));
        assert_eq!(
            failure.message(),
            format!(
                "No local file for clip in {}. Re-run the source cycle (`xpst run`) or post \
                 manually with `xpst post`.",
                dir.0.display()
            )
        );
    }

    #[test]
    fn retry_on_a_missing_directory_is_a_typed_failure_not_a_panic() {
        let dir = Scratch::new("retry-absent");
        let absent = dir.0.join("not-created");
        let failure = resolve_retry_target(&absent, "clip").expect_err("no directory");
        assert_eq!(failure.code(), Some(RETRY_NO_LOCAL_FILE));
    }

    #[test]
    fn the_batch_destination_set_is_the_engines_insertion_order() {
        // `engine.backfill` defaults to `list(self._platforms.keys())`, and
        // `CrossPostEngine.__init__` inserts bluesky BEFORE facebook and rumble —
        // not `PUBLISH_DESTINATIONS`' order (rumble before bluesky). The order is
        // the order `missing_platforms` lists destinations in.
        let all = batch_destinations(|_| true);
        assert_eq!(
            all,
            vec![
                "youtube",
                "x",
                "instagram",
                "tiktok",
                "threads",
                "bluesky",
                "facebook",
                "rumble"
            ]
        );
        // …and the connected filter keeps that order rather than the caller's.
        let some = batch_destinations(|platform| platform == "rumble" || platform == "x");
        assert_eq!(some, vec!["x", "rumble"]);
    }

    #[test]
    fn a_candidate_carries_its_source_platform() {
        let state = json!({
            "posted_videos": {
                "tiktok:1": {"caption": "one", "posted_to": {}, "source_platform": "tiktok"},
                "clip2": {"caption": "two", "posted_to": {}},
            }
        });
        let found = candidates(&state, &["youtube".to_string()], 10);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].source_platform.as_deref(), Some("tiktok"));
        assert_eq!(found[1].source_platform, None);
    }
}

// ── The batch commands' selection half ─────────────────────────────────────
//
// `backfill` and `failures retry` both resolve a target from `state.json` and
// the download directory, and both surfaces (the CLI command and the MCP tool)
// must resolve it the same way. The two functions therefore live here, below
// both surfaces, next to the verdict that reads their result.

/// `_VIDEO_SUFFIXES` — the extensions a retry will re-post.
pub const VIDEO_SUFFIXES: [&str; 4] = [".mp4", ".mov", ".mkv", ".webm"];

/// `RETRY_VIDEO_NOT_FOUND`.
pub const RETRY_VIDEO_NOT_FOUND: &str = "VIDEO_NOT_FOUND";
/// `RETRY_NO_RECORDED_FAILURE`.
pub const RETRY_NO_RECORDED_FAILURE: &str = "NO_RECORDED_FAILURE";
/// `RETRY_NO_LOCAL_FILE`.
pub const RETRY_NO_LOCAL_FILE: &str = "NO_LOCAL_FILE";
/// `RETRY_FAILED`.
pub const RETRY_FAILED: &str = "RETRY_FAILED";
/// `FAILURE_RETRY_SCOPE`.
pub const FAILURE_RETRY_SCOPE: &str = "platform_upload";

/// One backfill candidate (`engine.backfill`'s selection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The record's `video_id`.
    pub video_id: String,
    /// The destinations the record is missing.
    pub missing: Vec<String>,
    /// The caption the record carries.
    pub caption: String,
    /// The record's `source_platform`, when it has one.
    ///
    /// `engine.backfill` re-posts through `post_manual`, which passes
    /// `source_platform="local"` and writes a NEW record — so the candidate's
    /// own source is only ever read by the MCP tool's `source` filter, never
    /// forwarded to the publish. It is carried here so a caller can report
    /// which source a candidate came from without re-reading the state.
    pub source_platform: Option<String>,
}

/// `engine.backfill`'s candidate selection.
///
/// A destination is missing when its key is absent from `posted_to` — an EMPTY
/// object is NOT missing, because the shipped engine creates the record for a
/// failed attempt too.
///
/// **The limit is applied BEFORE the filter**, exactly as `cli.py:1938` does:
/// the shipped dry run slices `list(posted_videos.items())[:limit]` and only
/// then asks which destinations each of those records is missing. A record with
/// nothing missing therefore still consumes the budget, and `--limit 1` over a
/// fully-posted first record selects nothing. Applying the limit after the
/// filter (the obvious reading of "maximum videos to backfill") returns a
/// candidate the shipped engine would never attempt.
#[must_use]
pub fn candidates(state: &Value, targets: &[String], limit: usize) -> Vec<Candidate> {
    candidates_for_source(state, targets, limit, None)
}

/// `CrossPostEngine.backfill`'s candidate selection, with the source filter.
///
/// The shipped engine filters by `source_platform` BEFORE the limit
/// (`engine.py:1354-1363`: "Limit AFTER source filtering so a source filter does
/// not silently consume the candidate budget with records from other sources"),
/// then slices `[:limit]`, then asks which destinations are missing. The CLI's
/// dry run (`cli.py:1938`) has no `--source` option and slices first — that is
/// [`candidates`], which is this function with `source = None`.
///
/// `source` is the MCP tool's `source` argument: a record whose
/// `source_platform` differs is not a candidate at all.
#[must_use]
pub fn candidates_for_source(
    state: &Value,
    targets: &[String],
    limit: usize,
    source: Option<&str>,
) -> Vec<Candidate> {
    let Some(videos) = state.get("posted_videos").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (video_id, record) in videos
        .iter()
        .filter(|(_, record)| match source {
            None => true,
            Some(wanted) => record.get("source_platform").and_then(Value::as_str) == Some(wanted),
        })
        .take(limit)
    {
        let posted_to = record.get("posted_to").and_then(Value::as_object);
        let missing: Vec<String> = targets
            .iter()
            .filter(|platform| {
                !posted_to.is_some_and(|posted| posted.contains_key(platform.as_str()))
            })
            .cloned()
            .collect();
        if missing.is_empty() {
            continue;
        }
        out.push(Candidate {
            video_id: video_id.clone(),
            missing,
            caption: record
                .get("caption")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            source_platform: record
                .get("source_platform")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }
    out
}

/// `FailureRetryPlan`: the side-effect-free verdict of a targeted retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPlan {
    /// The record's id.
    pub video_id: String,
    /// The destination to retry.
    pub platform: String,
    /// The recorded failure, when the record has one.
    pub failure: Option<Value>,
    /// The local file to re-post, when one was found.
    pub media_path: Option<std::path::PathBuf>,
    /// The caption the record carries.
    pub caption: String,
    /// The refusal code, `None` when the plan is executable.
    pub error_code: Option<String>,
    /// The refusal sentence.
    pub error_message: Option<String>,
}

impl RetryPlan {
    /// `plan.ok`.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.error_code.is_none()
    }

    /// `to_payload(...)`: the canonical document both surfaces serve.
    #[must_use]
    pub fn to_payload(
        &self,
        dry_run: bool,
        attempted: bool,
        posted: bool,
        post_url: Option<&str>,
        error_code: Option<&str>,
        error_message: Option<&str>,
    ) -> Value {
        let code = error_code
            .map(str::to_string)
            .or_else(|| self.error_code.clone());
        let message = error_message
            .map(str::to_string)
            .or_else(|| self.error_message.clone());
        json!({
            "ok": code.is_none(),
            "operation": "failure_retry",
            "scope": FAILURE_RETRY_SCOPE,
            "dry_run": dry_run,
            "video_id": self.video_id,
            "platform": self.platform,
            "failure": self.failure,
            "media_path": self.media_path.as_ref().map(|path| path.display().to_string()),
            "attempted": attempted,
            "posted": posted,
            "post_url": post_url,
            "error": code.map(|code| json!({"code": code, "message": message})),
        })
    }
}

/// `recovery_service.plan_failure_retry(state, download_dir, video_id, platform)`.
///
/// Side-effect free: the verdict is what the executing path will act on, so a
/// retry that is going to be refused never constructs an engine.
///
/// **`video` is the RAW record**, not a re-serialised one. The shipped
/// `StateManager.get_video` returns `posted_videos[video_id]` verbatim, so the
/// plan's `failure` document is whatever the file holds — a seeded
/// `{"error": "boom"}` stays exactly that. Handing this function a typed
/// `VideoRecord` round-trip instead ADDS the fields the file never had
/// (`timestamp: ""`, `count: 0`), which is a different document for the same
/// fact; the `batch` MCP scenario's `xpst_failures_retry` body caught it.
#[must_use]
pub fn plan_failure_retry(
    video: Option<&Value>,
    download_dir: &std::path::Path,
    video_id: &str,
    platform: &str,
) -> RetryPlan {
    let Some(video) = video else {
        return RetryPlan {
            video_id: video_id.to_string(),
            platform: platform.to_string(),
            failure: None,
            media_path: None,
            caption: String::new(),
            error_code: Some(RETRY_VIDEO_NOT_FOUND.to_string()),
            error_message: Some(format!("Unknown video id: {video_id}")),
        };
    };

    let failure = video
        .get("errors")
        .and_then(|errors| errors.get(platform))
        .filter(|value| !value.is_null());
    let Some(failure) = failure else {
        return RetryPlan {
            video_id: video_id.to_string(),
            platform: platform.to_string(),
            failure: None,
            media_path: None,
            caption: String::new(),
            error_code: Some(RETRY_NO_RECORDED_FAILURE.to_string()),
            error_message: Some(format!("{video_id} has no recorded failure on {platform}.")),
        };
    };
    let failure_document = if failure.is_object() {
        failure.clone()
    } else {
        json!({"error": failure})
    };

    let media_path = match resolve_retry_target(download_dir, video_id) {
        Ok(path) => path,
        Err(failure) => {
            return RetryPlan {
                video_id: video_id.to_string(),
                platform: platform.to_string(),
                failure: Some(failure_document),
                media_path: None,
                caption: String::new(),
                error_code: failure.code().map(str::to_string),
                error_message: Some(failure.message()),
            }
        }
    };

    RetryPlan {
        video_id: video_id.to_string(),
        platform: platform.to_string(),
        failure: Some(failure_document),
        media_path: Some(media_path),
        caption: video
            .get("caption")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        error_code: None,
        error_message: None,
    }
}

// ── The batch commands' target-resolution rule ─────────────────────────────
//
// `backfill` and `failures retry` both turn a `state.json` record into the local
// file they will re-post, and both surfaces (the CLI command and the MCP tool)
// must resolve it the same way. The two rules are DIFFERENT on purpose, and the
// difference is the shipped engine's, not an accident:
//
// * `engine.backfill` builds `<download_dir>/<video_id>.mp4` — the record's own
//   id, one extension, no search (`engine.py:1374`). A record whose file is gone
//   is skipped with a warning.
// * `recovery_service.plan_failure_retry` GLOBs `*<video_id.split(':')[-1]>*`
//   and keeps the first match in sorted order whose suffix is one of
//   `_VIDEO_SUFFIXES` (`recovery_service.py:226-227`), so a composite id
//   (`tiktok:123`) searches on `123` and a `.mov` re-export is a valid target.
//
// Both are here, below both surfaces, so a CLI row and an MCP row cannot
// disagree about which file a target resolves to.

/// Why a target could not be resolved — the typed per-target failure.
///
/// Every variant carries the sentence the shipped engine prints, because the
/// sentence is the wire contract: a caller that reports a bare "not found"
/// instead of the engine's own wording is a different document for the same
/// fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetFailure {
    /// `engine.backfill`: the record's `<video_id>.mp4` is not on disk.
    ///
    /// The shipped engine only logs this (`logger.warning`) and moves on, so the
    /// sentence is the log line, not a payload field.
    BackfillFileMissing {
        /// The record's id.
        video_id: String,
        /// The path that was looked for.
        path: std::path::PathBuf,
    },
    /// `plan_failure_retry`: no `*<suffix>*` media file in the download dir.
    ///
    /// `RETRY_NO_LOCAL_FILE`, with the shipped sentence naming the directory and
    /// the two ways out.
    NoLocalFile {
        /// The record's id.
        video_id: String,
        /// The directory that was searched.
        download_dir: std::path::PathBuf,
    },
}

impl TargetFailure {
    /// The shipped sentence for this failure.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::BackfillFileMissing { video_id, .. } => {
                format!("Video file not found for backfill: {video_id}")
            }
            Self::NoLocalFile {
                video_id,
                download_dir,
            } => format!(
                "No local file for {video_id} in {}. Re-run the source cycle (`xpst run`) or post \
                 manually with `xpst post`.",
                download_dir.display()
            ),
        }
    }

    /// The typed code, when the shipped surface carries one.
    ///
    /// `backfill`'s skip is a log line with no code (`None`); a retry's is
    /// `RETRY_NO_LOCAL_FILE`.
    #[must_use]
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::BackfillFileMissing { .. } => None,
            Self::NoLocalFile { .. } => Some(RETRY_NO_LOCAL_FILE),
        }
    }
}

/// `engine.backfill`'s file rule: `<download_dir>/<video_id>.mp4`.
///
/// One extension, the record's own id, no search — a record whose file is gone
/// is a [`TargetFailure::BackfillFileMissing`], never a guessed path.
pub fn resolve_backfill_target(
    download_dir: &std::path::Path,
    video_id: &str,
) -> Result<std::path::PathBuf, TargetFailure> {
    let path = download_dir.join(format!("{video_id}.mp4"));
    if path.exists() {
        Ok(path)
    } else {
        Err(TargetFailure::BackfillFileMissing {
            video_id: video_id.to_string(),
            path,
        })
    }
}

/// `plan_failure_retry`'s file rule: the first `*<suffix>*` video file in sorted
/// order.
///
/// `suffix` is `video_id.split(':').last()` — a composite id searches on its
/// tail. The suffix list is [`VIDEO_SUFFIXES`], so a `.txt` beside the media is
/// not a target.
pub fn resolve_retry_target(
    download_dir: &std::path::Path,
    video_id: &str,
) -> Result<std::path::PathBuf, TargetFailure> {
    let suffix = video_id.rsplit(':').next().unwrap_or(video_id);
    let mut matches: Vec<std::path::PathBuf> = std::fs::read_dir(download_dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_file())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.contains(suffix))
                })
                .filter(|path| {
                    path.extension()
                        .and_then(|extension| extension.to_str())
                        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
                        .is_some_and(|extension| VIDEO_SUFFIXES.contains(&extension.as_str()))
                })
                .collect()
        })
        .unwrap_or_default();
    matches.sort();
    matches
        .into_iter()
        .next()
        .ok_or_else(|| TargetFailure::NoLocalFile {
            video_id: video_id.to_string(),
            download_dir: download_dir.to_path_buf(),
        })
}

/// The batch destination set: every destination the engine would initialise.
///
/// `engine.backfill` defaults to `list(self._platforms.keys())`, and
/// `CrossPostEngine.__init__` inserts them in its own order — youtube, x,
/// instagram, tiktok, threads, bluesky, facebook, rumble — which is NOT
/// [`xpst_core::content::PUBLISH_DESTINATIONS`] (that one puts rumble before
/// bluesky). The order is load-bearing: it is the order `missing_platforms`
/// lists destinations in, so a capture card byte-compares it.
///
/// `enabled` is the caller's connected-account predicate (the CLI's
/// `connected_destinations`, the MCP tool's own host).
#[must_use]
pub fn batch_destinations(enabled: impl Fn(&str) -> bool) -> Vec<String> {
    BATCH_DESTINATION_ORDER
        .iter()
        .filter(|platform| enabled(platform))
        .map(|platform| (*platform).to_owned())
        .collect()
}

/// `CrossPostEngine.__init__`'s insertion order (`engine.py:473-540`).
pub const BATCH_DESTINATION_ORDER: [&str; 8] = [
    "youtube",
    "x",
    "instagram",
    "tiktok",
    "threads",
    "bluesky",
    "facebook",
    "rumble",
];
