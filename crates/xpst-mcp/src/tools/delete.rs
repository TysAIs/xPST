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
//! **What is ported and what is not.** The record resolution, the guard, the dry
//! run and the refusal documents are ported. The per-provider delete call is
//! not: only Bluesky has a delete in this tree
//! (`xpst_provider_bluesky::BlueskyProvider::delete`), and there is no
//! credential-to-adapter path for it on this surface yet, so a live delete
//! reports the honest `DELETE_NOT_IMPLEMENTED` per destination rather than
//! claiming a removal it did not perform. The local record is left untouched in
//! that case — a delete that did not happen must not look like one that did.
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
    let Some((record_id, record)) = resolve_record(&state, &video_id) else {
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

    // ── The live delete ────────────────────────────────────────────────────
    //
    // No provider adapter is wired for a delete yet, so every destination
    // reports the honest `DELETE_NOT_IMPLEMENTED` and the local record is left
    // alone. Reporting a removal that did not happen is the one thing a delete
    // must never do.
    let rows: Vec<Value> = requested
        .iter()
        .map(|name| {
            json!({
                "platform": name,
                "outcome": "unsupported",
                "message": format!(
                    "deleting a published post on {name} is not ported to this engine yet: the \
                     provider delete call is not wired to this surface, so nothing was removed and \
                     the local record is unchanged."
                ),
                "code": DELETE_NOT_IMPLEMENTED,
            })
        })
        .collect();
    let payload = json!({
        "ok": false,
        "video_id": record_id,
        "soft": soft,
        "destinations": rows,
        "deleted": [],
        "pending": [],
        "unsupported": requested,
    });
    // Nothing was removed, so this is an ERROR result: an agent that only checks
    // `isError` must not read a delete that did not happen as one that did. The
    // document is served verbatim as the error body.
    Err(ToolError::Reported {
        message: xpst_config::output::python_pretty_json(&payload),
    })
}

/// The record a `video_id` names: the internal id, a platform post id, or a post
/// URL.
fn resolve_record(state: &Value, video_id: &str) -> Option<(String, Value)> {
    let videos = state.get("posted_videos")?.as_object()?;
    let wanted = video_id.trim();
    if let Some(record) = videos.get(wanted) {
        return Some((wanted.to_owned(), record.clone()));
    }
    for (key, record) in videos {
        let Some(posted) = record.get("posted_to").and_then(Value::as_object) else {
            continue;
        };
        for entry in posted.values() {
            let id = xpst_state::PostEntry::value_post_id(entry);
            if !id.is_empty() && (id == wanted || wanted.ends_with(&id)) {
                return Some((key.clone(), record.clone()));
            }
        }
    }
    None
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
        let (id, _) = resolve_record(&state, "tiktok:111").expect("the record");
        assert_eq!(id, "tiktok:111");
    }

    #[test]
    fn a_platform_post_id_resolves_through_posted_to() {
        let state = state_with(json!({
            "posted_to": { "youtube": { "id": "abc123XYZ" } }
        }));
        let (id, _) = resolve_record(&state, "abc123XYZ").expect("the record");
        assert_eq!(id, "tiktok:111");
    }

    #[test]
    fn an_unknown_id_resolves_to_nothing() {
        let state = state_with(json!({ "posted_to": {} }));
        assert!(resolve_record(&state, "nope").is_none());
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
