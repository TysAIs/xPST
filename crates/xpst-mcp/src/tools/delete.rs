//! `xpst_delete` — remove a published post from its destinations.
//!
//! Ports `_handle_delete()`. The tool resolves the record from `state.json` (an
//! internal id, a platform-side post id, or a full post URL), then asks each
//! destination to remove it.
//!
//! **A delete is a live action, so it is behind the same two locks as a
//! publish.** The posting pause is absolute: a paused deployment deletes
//! nothing, whatever the hour, because "paused" means "this deployment does not
//! touch the platforms". `XPST_ALLOW_LIVE_PUBLISH=1` is the second lock (Gate L)
//! — a delete reaches a real account exactly as a publish does. A `dry_run` call
//! contacts nothing, so it needs neither.
//!
//! **What is ported and what is not.** Everything, as of C10b: the record
//! resolution (shared through `xpst_state::resolve_record`, anchored
//! matching only), the guard, the dry run, the refusal documents, and the
//! per-provider delete call itself — built from the credential store by
//! `xpst_publish::live::build_live_deleter` and settled through the shared
//! `xpst_publish::delete` orchestration, platform outcome and local outcome
//! reported separately. A destination with no credential reports
//! `DELETE_NOT_CONFIGURED` and its local record is left untouched.
//!
//! **Confirmation.** A live delete needs the explicit `confirm: true`
//! argument, unless `dry_run` (C10's confirmation flag). Without it the
//! delete is refused with `DELETE_CONFIRMATION_REQUIRED` before any
//! adapter is built — the safer refuse-without-flag reading, since this
//! surface has no interactive prompt.
//!
//! **The tool is `Consent::Mutating`** because the live half removes real posts;
//! the consent tier is a property of the tool, not of one call.

use serde_json::{json, Value};

use xpst_surface::preflight::Host;

use crate::error::ToolError;

use super::ToolContext;

/// The code a live delete reports for a destination this engine cannot delete
/// from yet.
pub const DELETE_NOT_IMPLEMENTED: &str = "DELETE_NOT_IMPLEMENTED";

/// The code a delete reports when the record is not in `state.json`.
pub const VIDEO_NOT_FOUND: &str = "VIDEO_NOT_FOUND";

pub fn run(ctx: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let video_id = arguments
        .get("video_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ToolError::InvalidArguments {
            tool: "xpst_delete",
            detail: "`video_id` is required".to_owned(),
        })?
        .to_owned();
    let platform = arguments
        .get("platform")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let soft = arguments
        .get("soft")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let visibility = arguments
        .get("visibility")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let dry_run = arguments
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let confirmed = arguments
        .get("confirm")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let view = ctx.config()?;
    let config_dir = ctx.paths.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();
    let host = Host::new(view, &config_dir, &env);

    // ── The live guard: the pause first, then the switch ───────────────────
    //
    // A paused deployment deletes nothing. The refusal is an ERROR result, so an
    // agent that only checks `isError` cannot read a refused delete as a
    // successful one.
    let guard = xpst_publish::guard::live_guard_for(&env, dry_run, &host);
    if guard.refusal().is_some() {
        return Err(ToolError::Reported {
            message: xpst_config::output::python_pretty_json(
                &guard.refusal_payload().unwrap_or_else(|| json!({})),
            ),
        });
    }

    // ── The record ─────────────────────────────────────────────────────────
    let state = xpst_state::status::effective_state(&config_dir);
    let Some((record_id, record)) = xpst_state::resolve_record(&state, &video_id) else {
        let message = format!(
            "No record for {video_id:?} in state.json. Pass xPST's internal id, a platform post \
             id, or a full post URL."
        );
        return Err(ToolError::Reported {
            message: xpst_config::output::python_pretty_json(&json!({
                "ok": false,
                "status": "refused",
                "error": { "code": VIDEO_NOT_FOUND, "message": message },
                "blockers": [message],
            })),
        });
    };

    let requested: Vec<String> = match &platform {
        Some(name) => vec![name.clone()],
        None => live_destinations(&record),
    };

    if dry_run {
        let rows: Vec<Value> = requested
            .iter()
            .map(|name| {
                json!({
                    "platform": name,
                    "outcome": if soft { "would_soft_hide" } else { "would_delete" },
                    "message": format!(
                        "{} would be {} on {name} (dry run: nothing was contacted).",
                        record_id,
                        if soft { "unpublished" } else { "deleted" }
                    ),
                })
            })
            .collect();
        return Ok(json!({
            "dry_run": true,
            "video_id": record_id,
            "soft": soft,
            "visibility": visibility,
            "destinations": rows,
            "network_calls": false,
        }));
    }

    // ── The confirmation flag ──────────────────────────────────────────
    if let Some(message) = xpst_publish::confirmation_refusal(confirmed, dry_run) {
        return Err(ToolError::Reported {
            message: xpst_config::output::python_pretty_json(&json!({
                "ok": false,
                "status": "refused",
                "error": { "code": xpst_publish::DELETE_CONFIRMATION_REQUIRED, "message": message },
                "blockers": [message],
            })),
        });
    }

    // ── The live delete ────────────────────────────────────────────────────
    //
    // Per destination: build the adapter from the credential store, call
    // the provider delete, settle the local record through the shared
    // orchestration.
    let live = block_on_delete(
        view,
        &config_dir,
        &record_id,
        &record,
        &requested,
        soft,
        visibility.as_deref(),
    );
    let settled = live.deleted.len() + live.soft_hidden.len();
    let ok = settled == requested.len();
    let payload = json!({
        "ok": ok,
        "video_id": record_id,
        "soft": soft,
        "destinations": live.rows,
        "deleted": live.deleted,
        "soft_hidden": live.soft_hidden,
        "pending": live.pending,
        "unsupported": live.unsupported,
        "refused": live.refused,
    });
    if ok {
        Ok(payload)
    } else {
        // A delete that did not fully happen is an ERROR result: an agent
        // that only checks `isError` must not read it as a successful one.
        Err(ToolError::Reported {
            message: xpst_config::output::python_pretty_json(&payload),
        })
    }
}

/// The rows and per-class destination lists one live delete produced.
struct LiveDeleteRows {
    rows: Vec<Value>,
    deleted: Vec<String>,
    soft_hidden: Vec<String>,
    pending: Vec<String>,
    unsupported: Vec<String>,
    refused: Vec<String>,
}

/// Drive the async delete from the synchronous handler, with the same
/// runtime rule as `xpst_post`'s `block_on_publish`: the MCP server
/// dispatches from inside its own runtime, so the nested runtime runs
/// under `block_in_place`; outside a runtime the plain `block_on` is used.
#[allow(clippy::too_many_arguments)]
fn block_on_delete(
    view: &xpst_surface::config_view::ConfigView,
    config_dir: &std::path::Path,
    record_id: &str,
    record: &Value,
    requested: &[String],
    soft: bool,
    visibility: Option<&str>,
) -> LiveDeleteRows {
    let run = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        runtime.block_on(run_live_delete(
            view, config_dir, record_id, record, requested, soft, visibility,
        ))
    };
    match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(run),
        Err(_) => run(),
    }
}

/// The live half of `xpst_delete`, async because the adapters are.
#[allow(clippy::too_many_arguments)]
async fn run_live_delete(
    view: &xpst_surface::config_view::ConfigView,
    config_dir: &std::path::Path,
    record_id: &str,
    record: &Value,
    requested: &[String],
    soft: bool,
    visibility: Option<&str>,
) -> LiveDeleteRows {
    let mut out = LiveDeleteRows {
        rows: Vec::new(),
        deleted: Vec::new(),
        soft_hidden: Vec::new(),
        pending: Vec::new(),
        unsupported: Vec::new(),
        refused: Vec::new(),
    };
    let mut manager: Option<xpst_state::StateManager> = None;
    for name in requested {
        let entry = record
            .get("posted_to")
            .and_then(|posted| posted.get(name))
            .cloned()
            .unwrap_or(Value::Null);
        if soft {
            let target = visibility.unwrap_or("private");
            if manager.is_none() {
                match xpst_state::StateManager::open(config_dir) {
                    Ok(opened) => manager = Some(opened),
                    Err(error) => {
                        out.rows.push(json!({
                    "platform": name,
                    "outcome": "refused",
                    "local_outcome": "untouched",
                    "message": format!("the local state could not be opened, so nothing was deleted: {error}"),
                    "code": "DELETE_STATE_UNAVAILABLE",
                }));
                        out.refused.push(name.clone());
                        continue;
                    }
                }
            }
            match manager
                .as_mut()
                .expect("manager opened above")
                .set_visibility(record_id, name, target)
            {
                Ok(true) => {
                    out.rows.push(json!({
                        "platform": name,
                        "outcome": "soft_hidden",
                        "local_outcome": "soft_hidden",
                        "message": format!("{record_id} was unpublished on {name} (visibility {target}); the platform post itself was not deleted."),
                    }));
                    out.soft_hidden.push(name.clone());
                }
                _ => {
                    out.rows.push(json!({
                        "platform": name,
                        "outcome": "refused",
                        "local_outcome": "untouched",
                        "message": format!("no live {name} entry on {record_id} to unpublish."),
                        "code": "DELETE_NO_RECORD",
                    }));
                    out.refused.push(name.clone());
                }
            }
            continue;
        }
        let post_id = xpst_state::PostEntry::value_post_id(&entry);
        if post_id.is_empty() {
            out.rows.push(json!({
                "platform": name,
                "outcome": "refused",
                "local_outcome": "untouched",
                "message": format!("the record for {record_id} carries no {name} post id, so there is nothing to ask {name} to delete."),
                "code": "DELETE_NO_RECORD",
            }));
            out.refused.push(name.clone());
            continue;
        }
        let Some(deleter) = xpst_publish::live::build_live_deleter(view, config_dir, name) else {
            out.rows.push(json!({
                "platform": name,
                "outcome": "unsupported",
                "local_outcome": "untouched",
                "message": format!("no credential is configured for {name}, so no delete was attempted and the local record is unchanged."),
                "code": xpst_publish::DELETE_NOT_CONFIGURED,
            }));
            out.unsupported.push(name.clone());
            continue;
        };
        if manager.is_none() {
            match xpst_state::StateManager::open(config_dir) {
                Ok(opened) => manager = Some(opened),
                Err(error) => {
                    out.rows.push(json!({
                    "platform": name,
                    "outcome": "refused",
                    "local_outcome": "untouched",
                    "message": format!("the local state could not be opened, so nothing was deleted: {error}"),
                    "code": "DELETE_STATE_UNAVAILABLE",
                }));
                    out.refused.push(name.clone());
                    continue;
                }
            }
        }
        match xpst_publish::delete_and_settle(
            &*deleter,
            manager.as_mut().expect("manager opened above"),
            record_id,
            name,
            &post_id,
        )
        .await
        {
            Ok((outcome, local)) => {
                use xpst_publish::{CanonicalDeleteOutcome, DeleteRefusal};
                let detail = outcome.detail().to_owned();
                let message = if detail.is_empty() {
                    match &outcome {
                        CanonicalDeleteOutcome::Deleted { already_absent } => {
                            if *already_absent {
                                format!("{record_id} was already gone on {name}.")
                            } else {
                                format!("{record_id} was deleted on {name}.")
                            }
                        }
                        _ => format!("{record_id} on {name}: {}", outcome.word()),
                    }
                } else {
                    detail
                };
                out.rows.push(json!({
                    "platform": name,
                    "outcome": outcome.word(),
                    "local_outcome": local.word(),
                    "message": message,
                }));
                match &outcome {
                    CanonicalDeleteOutcome::Deleted { .. } => out.deleted.push(name.clone()),
                    CanonicalDeleteOutcome::Unconfirmed { .. } => out.pending.push(name.clone()),
                    CanonicalDeleteOutcome::Refused {
                        reason: DeleteRefusal::UnsupportedByPlatform,
                        ..
                    } => out.unsupported.push(name.clone()),
                    CanonicalDeleteOutcome::Refused { .. } => out.refused.push(name.clone()),
                }
            }
            Err(error) => {
                out.rows.push(json!({
                    "platform": name,
                    "outcome": "pending",
                    "local_outcome": "untouched",
                    "message": format!("the local record could not be settled for {name}: {error}"),
                    "code": "DELETE_STATE_ERROR",
                }));
                out.pending.push(name.clone());
            }
        }
    }
    out
}

/// The destinations a record says are live.
fn live_destinations(record: &Value) -> Vec<String> {
    let Some(posted) = record.get("posted_to").and_then(Value::as_object) else {
        return Vec::new();
    };
    posted
        .iter()
        .filter(|(_, entry)| {
            !xpst_state::PostEntry::value_is_empty(entry)
                && xpst_state::PostEntry::value_is_live(entry)
        })
        .map(|(platform, _)| platform.clone())
        .collect()
}

/// The tool's schema, kept next to the handler so the two cannot drift.
#[must_use]
pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "video_id": {
                "type": "string",
                "description": "xPST's internal id, a platform post id, or a full post URL",
            },
            "platform": {
                "type": "string",
                "description": "Platform to delete from (default: every destination the record says is live)",
            },
            "soft": {
                "type": "boolean",
                "description": "Unpublish instead of hard-delete (YouTube: privacyStatus=private)",
                "default": false,
            },
            "visibility": {
                "type": "string",
                "enum": ["private", "unlisted"],
                "description": "Target visibility for soft-delete/unpublish (YouTube only)",
            },
            "dry_run": {
                "type": "boolean",
                "description": "Show what would be deleted without contacting any platform",
                "default": false,
            },
            "confirm": {
                "type": "boolean",
                "description": "Explicit confirmation for a live delete; a live call without it is refused (not needed for dry_run)",
                "default": false,
            },
        },
        "required": ["video_id"],
        "additionalProperties": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with(record: Value) -> Value {
        json!({ "version": 2, "posted_videos": { "tiktok:111": record } })
    }

    #[test]
    fn an_internal_id_resolves_directly() {
        let state = state_with(json!({ "posted_to": {} }));
        let (id, _) = xpst_state::resolve_record(&state, "tiktok:111").expect("the record");
        assert_eq!(id, "tiktok:111");
    }

    #[test]
    fn a_platform_post_id_resolves_through_posted_to() {
        let state = state_with(json!({
            "posted_to": { "youtube": { "id": "abc123XYZ" } }
        }));
        let (id, _) = xpst_state::resolve_record(&state, "abc123XYZ").expect("the record");
        assert_eq!(id, "tiktok:111");
    }

    #[test]
    fn an_unknown_id_resolves_to_nothing() {
        let state = state_with(json!({ "posted_to": {} }));
        assert!(xpst_state::resolve_record(&state, "nope").is_none());
    }

    #[test]
    fn live_destinations_skip_empty_and_deleted_entries() {
        let record = json!({
            "posted_to": {
                "youtube": { "id": "a" },
                "x": {},
                "bluesky": { "id": "b", "deleted": true }
            }
        });
        assert_eq!(live_destinations(&record), vec!["youtube".to_owned()]);
    }
}
