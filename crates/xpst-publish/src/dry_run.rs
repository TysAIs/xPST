//! The two dry-run documents: the CLI's and the MCP tool's.
//!
//! Parity targets: `src/xpst/cli.py::post`'s `if dry_run:` branch and
//! `src/xpst/mcp/server.py::_handle_post`'s `if dry_run:` branch.
//!
//! **The two surfaces' documents are not the same document.** They share the
//! content verdict, the route plan and the plan, but they differ in ways that
//! are contract, not accident:
//!
//! | | CLI | MCP |
//! |---|---|---|
//! | caption preview | 80 characters | 100 characters |
//! | `items` | present | absent |
//! | `target_source` | present | absent |
//! | `visibility` | `visibility or "public"` | absent |
//! | `video_mode` | present | absent |
//! | `plan` | absent | present |
//! | `error` | absent | present |
//! | `network_calls` | absent | `false` |
//! | `ready` | plan ready ∧ no blockers ∧ something would post | no blockers ∧ plan ready |
//! | blockers | verdict blockers + plan blockers **not already in the verdict** | verdict blockers + **every** plan blocker |
//! | `captions` | `{target: override or body}` for every target | `{target: override or body}` for every target |
//!
//! Each difference is reproduced rather than reconciled: an agent's parser and a
//! script's parser have both seen these shapes, and "tidying" one into the other
//! is a wire change.
//!
//! **Nothing here publishes.** The document is built from
//! [`crate::compose::compose`], which calls `plan` and `confirm` and stops.

use std::path::Path;

use xpst_config::output::{array, boolean, null, object, string};
use xpst_config::Value;
use xpst_core::preflight::PreflightHost;
use xpst_limits::LimitsStore;
use xpst_surface::preflight::Host;

use crate::compose::{compose, Composition, PlanShape};
use crate::request::PostRequest;
use crate::window::{deferral_note, posting_pause_reason, PostingWindow};

/// Everything a dry run needs from the caller: the config view, the profile
/// directory, the environment, the clock and the account the publish would be
/// charged to.
pub struct DryRunContext<'a> {
    pub host: &'a Host<'a>,
    pub config_dir: &'a Path,
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// The caller's clock, milliseconds since the Unix epoch.
    pub now_ms: i64,
    /// The account the limits ledger would charge, per platform (the configured
    /// handle, or `"default"` when the platform has none).
    pub account: &'a dyn Fn(&str) -> String,
    /// The instant the posting window is evaluated at.
    pub now: jiff::ZonedDateTime,
    /// The `PostPlanRequest` knobs this surface sets (see [`PlanShape`]).
    pub shape: PlanShape,
}

impl<'a> DryRunContext<'a> {
    /// The limits ledger, opened **read-only** in the profile.
    ///
    /// `LimitsStore::open_at` is not read-only: it creates the directory, and
    /// when the file is corrupt it quarantines it (`rate_limits.corrupt-<ms>.json`)
    /// and writes a fail-closed window — the recovery the live gate performs. A
    /// dry run must not repair the operator's ledger, so the file is parsed here
    /// and handed to [`LimitsStore::from_state`]; anything unreadable falls back
    /// to an empty store, which answers ALLOW for every destination (what a
    /// profile that has never published would get). Nothing is written either
    /// way.
    fn limits(&self) -> LimitsStore {
        let path = self.config_dir.join(xpst_limits::store::STATE_FILE_NAME);
        match std::fs::read(&path) {
            Ok(bytes) => LimitsStore::read_only_at(&bytes, self.now_ms),
            Err(_) => LimitsStore::empty_at(self.now_ms),
        }
    }

    /// Compose the request into every ported decision.
    #[must_use]
    pub fn compose(&self, request: &PostRequest) -> Composition {
        let limits = self.limits();
        compose(
            self.host,
            request,
            self.now_ms,
            self.account,
            &limits,
            self.shape,
        )
    }

    /// The posting-window verdict for this request's route.
    #[must_use]
    pub fn deferral(
        &self,
        request: &PostRequest,
        route: &str,
    ) -> Option<crate::window::DeferralNote> {
        let paused_in_config = self.host.posting_paused();
        let pause_reason = posting_pause_reason(self.env, paused_in_config);
        deferral_note(
            route,
            request.now,
            PostingWindow::at(&self.now),
            &pause_reason,
        )
    }
}

/// The CLI's `post --dry-run --json` document.
///
/// Key order is Python's dict-literal order, and the two conditional keys
/// (`visibility_warnings`, `deferral`) are inserted where Python inserts them —
/// after `blockers` and after the `visibility_warnings` spread respectively.
#[must_use]
pub fn dry_run_cli(context: &DryRunContext<'_>, request: &PostRequest) -> Value {
    let composition = context.compose(request);
    let verdict = &composition.content_verdict;
    let route = verdict
        .get("route")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unimplemented");
    let merged_blockers = composition.merged_blockers();

    let mut captions = xpst_config::Mapping::new();
    for target in &composition.resolution.targets {
        let text = request
            .caption_for
            .get(&target.trim().to_lowercase())
            .and_then(|over| over.text.clone())
            .unwrap_or_else(|| request.body.clone());
        captions.insert(Value::from(target.as_str()), string(text));
    }

    let content_type = verdict
        .get("content_type")
        .filter(|value| !value.is_null())
        .cloned()
        .or_else(|| verdict.get("effective_content_type").cloned())
        .unwrap_or(serde_json::Value::Null);

    let mut entries: Vec<(&str, Value)> = vec![
        ("dry_run", boolean(true)),
        (
            "video",
            request
                .media_paths
                .first()
                .map_or_else(null, |path| string(path.clone())),
        ),
        ("caption", string(request.caption_preview())),
        ("text", string(request.caption_preview())),
        ("captions", Value::Mapping(captions)),
        ("carousel", boolean(request.media_paths.len() > 1)),
        (
            "items",
            xpst_config::output::integer(request.media_paths.len() as i64),
        ),
        (
            "targets",
            array(
                composition
                    .resolution
                    .targets
                    .iter()
                    .cloned()
                    .map(string)
                    .collect(),
            ),
        ),
        (
            "target_source",
            string(composition.resolution.source.clone()),
        ),
        (
            "route_plan",
            xpst_surface::preflight::plan_value(&composition.route_plan),
        ),
        (
            "visibility",
            string(
                request
                    .visibility
                    .clone()
                    .unwrap_or_else(|| "public".to_owned()),
            ),
        ),
        (
            "video_mode",
            request.video_mode.clone().map_or_else(null, string),
        ),
        (
            "content_type",
            xpst_config::output::from_json(&content_type),
        ),
        (
            "effective_content_type",
            verdict
                .get("effective_content_type")
                .map(xpst_config::output::from_json)
                .unwrap_or_else(null),
        ),
        ("route", string(route)),
        ("content", xpst_config::output::from_json(verdict)),
        ("ready", boolean(composition.ready())),
        (
            "blockers",
            array(merged_blockers.into_iter().map(string).collect()),
        ),
    ];
    if !composition.visibility_advisories.is_empty() {
        entries.push((
            "visibility_warnings",
            array(
                composition
                    .visibility_advisories
                    .iter()
                    .cloned()
                    .map(string)
                    .collect(),
            ),
        ));
    }
    if let Some(note) = context.deferral(request, route) {
        entries.push(("deferral", note.to_value()));
    }
    object(entries)
}

/// The MCP tool's `xpst_post` dry-run document.
///
/// `resolution_error` is the resolver's own `{code, message}` when the target set
/// could not be resolved; it is inserted at the head of the blocker list and
/// carried as the top-level `error`, which is what makes the dry-run envelope
/// match `refusal_envelope` instead of burying the code one level in.
#[must_use]
pub fn dry_run_mcp(context: &DryRunContext<'_>, request: &PostRequest) -> Value {
    let composition = context.compose(request);
    let verdict = &composition.content_verdict;
    let route = verdict
        .get("route")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unimplemented");

    let resolution_error = composition.resolution.errors.first().map(|reason| {
        object(vec![
            ("code", string(reason.code.clone())),
            ("message", string(reason.message.clone())),
        ])
    });

    // `blockers = list(verdict["blockers"])`, then the resolver's message at the
    // head, then EVERY plan hard blocker (the CLI de-duplicates; the tool does
    // not).
    let mut blockers: Vec<Value> = verdict
        .get("blockers")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(|text| string(text.to_owned()))
                .collect()
        })
        .unwrap_or_default();
    if let Some(reason) = composition.resolution.errors.first() {
        blockers.insert(0, string(reason.message.clone()));
    }
    match &composition.plan {
        Ok(plan) => {
            for issue in plan.hard_blockers() {
                blockers.push(string(issue.message.clone()));
            }
        }
        Err(detail) => blockers.push(string(detail.clone())),
    }

    let plan_ready = composition.plan.as_ref().is_ok_and(|plan| plan.ready());
    let ready = blockers.is_empty() && plan_ready;

    let mut captions = xpst_config::Mapping::new();
    for target in &composition.resolution.targets {
        let text = request
            .caption_for
            .get(&target.trim().to_lowercase())
            .and_then(|over| over.text.clone())
            .unwrap_or_else(|| request.body.clone());
        captions.insert(Value::from(target.as_str()), string(text));
    }

    let content_type = verdict
        .get("content_type")
        .filter(|value| !value.is_null())
        .cloned()
        .or_else(|| verdict.get("effective_content_type").cloned())
        .unwrap_or(serde_json::Value::Null);

    // `error`: the resolver's own error, else the plan's first hard blocker when
    // anything blocks, else null.
    let error = resolution_error.clone().or_else(|| {
        if blockers.is_empty() {
            return None;
        }
        composition
            .plan
            .as_ref()
            .ok()
            .and_then(|plan| plan.error())
            .map(|issue| {
                object(vec![
                    ("code", string(issue.code.clone())),
                    ("message", string(issue.message.clone())),
                ])
            })
    });

    object(vec![
        ("dry_run", boolean(true)),
        // Legacy keys existing clients read.
        (
            "video",
            request
                .media_paths
                .first()
                .map_or_else(null, |path| string(path.clone())),
        ),
        ("caption", string(request.mcp_caption_preview())),
        ("captions", Value::Mapping(captions)),
        ("carousel", boolean(request.media_paths.len() > 1)),
        (
            "targets",
            array(
                composition
                    .resolution
                    .targets
                    .iter()
                    .cloned()
                    .map(string)
                    .collect(),
            ),
        ),
        (
            "content_type",
            xpst_config::output::from_json(&content_type),
        ),
        (
            "effective_content_type",
            verdict
                .get("effective_content_type")
                .map(xpst_config::output::from_json)
                .unwrap_or_else(null),
        ),
        ("route", string(route)),
        ("content", xpst_config::output::from_json(verdict)),
        ("ready", boolean(ready)),
        ("blockers", array(blockers)),
        (
            "plan",
            composition.plan.as_ref().as_ref().map_or_else(
                |_| null(),
                |plan| xpst_surface::preflight::post_plan_value(plan),
            ),
        ),
        (
            "route_plan",
            xpst_surface::preflight::plan_value(&composition.route_plan),
        ),
        ("error", error.unwrap_or_else(null)),
        ("network_calls", boolean(false)),
    ])
}

/// The MCP tool's answer for a request with nothing to post.
///
/// `_handle_post`'s first refusal: no `video_path`, no `text`, no
/// `content_type`. It is a payload, not an error — `isError` stays false.
#[must_use]
pub fn mcp_nothing_to_post() -> Value {
    object(vec![
        ("ok", boolean(false)),
        (
            "blockers",
            array(vec![string(
                "Provide \"video_path\" (a file to post), \"text\" (a text post), or \
                 \"content_type\" (what this post is, e.g. \"text\").",
            )]),
        ),
        ("network_calls", boolean(false)),
    ])
}

/// The MCP tool's answer for an `overrides` payload the contract refuses.
#[must_use]
pub fn mcp_invalid_overrides(detail: &str) -> Value {
    object(vec![
        ("ok", boolean(false)),
        (
            "error",
            string(format!("Invalid overrides payload: {detail}")),
        ),
        (
            "overrides_accepted",
            string("{\"x\": \"caption\"} or {\"x\": {\"text\": \"caption\"}}"),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nothing_to_post_payload_is_the_shipped_sentence() {
        let payload = xpst_config::output::to_json(&mcp_nothing_to_post());
        assert_eq!(payload["ok"], serde_json::json!(false));
        assert_eq!(
            payload["blockers"][0],
            serde_json::json!(
                "Provide \"video_path\" (a file to post), \"text\" (a text post), or \
                 \"content_type\" (what this post is, e.g. \"text\")."
            )
        );
        assert_eq!(payload["network_calls"], serde_json::json!(false));
    }

    #[test]
    fn the_invalid_overrides_payload_names_the_accepted_shapes() {
        let payload = xpst_config::output::to_json(&mcp_invalid_overrides("bad"));
        assert_eq!(
            payload["error"],
            serde_json::json!("Invalid overrides payload: bad")
        );
        assert_eq!(
            payload["overrides_accepted"],
            serde_json::json!("{\"x\": \"caption\"} or {\"x\": {\"text\": \"caption\"}}")
        );
    }
}
