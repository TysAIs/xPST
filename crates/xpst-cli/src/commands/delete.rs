//! `xpst delete` — remove a published post from its destinations.
//!
//! Parity target: `src/xpst/cli.py::delete`. The command resolves the record
//! from `state.json` (an internal id, a platform-side post id, or a full post
//! URL), then asks each destination to remove it.
//!
//! **A delete is a live action, so it is behind the same two locks as a
//! publish.** The posting pause is absolute: a paused deployment deletes
//! nothing, whatever the hour, because "paused" means "this deployment does not
//! touch the platforms". `XPST_ALLOW_LIVE_PUBLISH=1` is the second lock (Gate L)
//! — a delete reaches a real account exactly as a publish does.
//!
//! **What is ported and what is not.** The record resolution, the guard, the
//! dry run and the refusal documents are ported. The per-provider delete call is
//! not: only Bluesky has a delete in this tree
//! (`xpst_provider_bluesky::BlueskyProvider::delete`), and the CLI has no
//! credential-to-adapter path for it yet, so a live delete reports the honest
//! `DELETE_NOT_IMPLEMENTED` per destination rather than claiming a removal it
//! did not perform. The local record is left untouched in that case — a delete
//! that did not happen must not look like one that did.
//!
//! **Exit codes.** `0` when every requested destination was deleted (or the dry
//! run produced its document), `1` for a refusal (paused, no live switch, an
//! unknown record), `2` for a usage error.

use std::io::Write;

use clap::ArgMatches;
use serde_json::{json, Value};
use xpst_config::output::{write_python_json_value, write_text};
use xpst_surface::preflight::Host;

use crate::commands::config_view;
use crate::{exit, flag, leaf_string, GlobalOptions};

/// The code a live delete reports for a destination this engine cannot delete
/// from yet.
pub const DELETE_NOT_IMPLEMENTED: &str = "DELETE_NOT_IMPLEMENTED";

/// The code a delete reports when the record is not in `state.json`.
pub const VIDEO_NOT_FOUND: &str = "VIDEO_NOT_FOUND";

/// Run `xpst delete`.
pub fn run(
    global: &GlobalOptions,
    leaf: Option<&ArgMatches>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json_mode = global.json || leaf.is_some_and(|m| flag(m, "opt:json"));
    let quiet = global.quiet;
    let dry_run = leaf.is_some_and(|m| flag(m, "opt:dry-run"));
    let soft = leaf.is_some_and(|m| flag(m, "opt:soft"));
    let video_id = leaf_string(leaf, "arg:video_id").unwrap_or_default();
    let platform = leaf_string(leaf, "opt:platform").unwrap_or_default();
    let visibility = leaf_string(leaf, "opt:visibility").unwrap_or_default();

    if video_id.trim().is_empty() {
        let _ = write_text(
            err,
            "Usage: xpst delete [OPTIONS] VIDEO_ID\nTry 'xpst delete --help' for help.\n\n\
             Error: Missing argument 'VIDEO_ID'.\n",
        );
        return exit::CONFIG_ERROR;
    }

    let view = match config_view::resolve(global) {
        Ok(view) => view,
        Err(error) => return crate::commands::bootstrap::report(out, err, &error),
    };
    let config_dir = view.config_dir().to_path_buf();
    let env = |name: &str| std::env::var(name).ok();
    let host = Host::new(&view, &config_dir, &env);

    // ── The live guard: the pause first, then the switch ───────────────────
    //
    // A delete is a live action. `--dry-run` is always allowed (it contacts
    // nothing), so the guard is asked with the dry-run flag: a paused deployment
    // can still be inspected, and a live delete needs both the pause cleared and
    // `XPST_ALLOW_LIVE_PUBLISH=1`.
    //
    // `live_delete_guard_for` rather than `live_guard_for` (`C-16`): the decision
    // is the same one, but the sentence names the delete. An operator reading
    // "live publishing is disabled" after typing `xpst delete` has to work out
    // whether the guard understood what they asked for.
    let guard = xpst_publish::guard::live_delete_guard_for(&env, dry_run, &host);
    if let Some(message) = guard.refusal() {
        if json_mode {
            let payload = guard
                .refusal_payload()
                .unwrap_or_else(|| serde_json::json!({}));
            let _ = write_python_json_value(out, &payload);
        } else if !quiet {
            let _ = xpst_surface::wrap::print_error(out, "Error: ", message);
        }
        return exit::GENERAL;
    }

    // ── The record ─────────────────────────────────────────────────────────
    let state = xpst_state::status::effective_state(&config_dir);
    let resolved = resolve_record(&state, &video_id);
    let Some((record_id, record)) = resolved else {
        let message = format!(
            "No record for {video_id:?} in state.json. Pass xPST's internal id, a platform post \
             id, or a full post URL."
        );
        if json_mode {
            let _ = write_python_json_value(
                out,
                &json!({
                    "ok": false,
                    "status": "refused",
                    "error": { "code": VIDEO_NOT_FOUND, "message": message },
                    "blockers": [message],
                    "exit_code": exit::GENERAL,
                }),
            );
        } else if !quiet {
            let _ = xpst_surface::wrap::print_error(out, "Error: ", &message);
        }
        return exit::GENERAL;
    };

    // The destinations: the requested one, else every destination the record
    // says is live. A record with nothing live is a no-op, not a failure.
    let requested: Vec<String> = if platform.trim().is_empty() {
        live_destinations(&record)
    } else {
        vec![platform.trim().to_lowercase()]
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
        let payload = json!({
            "dry_run": true,
            "video_id": record_id,
            "soft": soft,
            "visibility": if visibility.is_empty() { Value::Null } else { json!(visibility) },
            "destinations": rows,
            "network_calls": false,
        });
        if json_mode {
            let _ = write_python_json_value(out, &payload);
        } else if !quiet {
            let _ = write_text(
                out,
                &format!(
                    "Dry run — would {} {record_id} on: {}\n",
                    if soft { "unpublish" } else { "delete" },
                    requested.join(", ")
                ),
            );
        }
        return exit::SUCCESS;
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
                     provider delete call is not wired to the CLI, so nothing was removed and the \
                     local record is unchanged."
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
        "exit_code": exit::GENERAL,
    });
    if json_mode {
        let _ = write_python_json_value(out, &payload);
    } else if !quiet {
        let _ = write_text(
            out,
            &format!(
                "Nothing was deleted: the provider delete call is not ported to this engine yet \
                 (record {record_id}, destinations {}).\n",
                requested.join(", ")
            ),
        );
    }
    exit::GENERAL
}

/// The record a `VIDEO_ID` names: the internal id, a platform post id, or a post
/// URL.
///
/// The shipped command accepts all three; the URL and post-id forms are resolved
/// through `posted_to.<platform>.id`/`post_id`, which is what the engine records
/// when a platform mints the id server-side.
fn resolve_record(state: &Value, video_id: &str) -> Option<(String, Value)> {
    let videos = state.get("posted_videos")?.as_object()?;
    let wanted = video_id.trim();
    if let Some(record) = videos.get(wanted) {
        return Some((wanted.to_owned(), record.clone()));
    }
    // A URL or a bare platform id: match the recorded post id.
    for (key, record) in videos {
        let posted = record.get("posted_to").and_then(Value::as_object);
        let Some(posted) = posted else { continue };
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
            "posted_to": { "youtube": { "id": "abc123XYZ", "url": "https://youtube.com/shorts/abc123XYZ" } }
        }));
        let (id, _) = resolve_record(&state, "abc123XYZ").expect("the record");
        assert_eq!(id, "tiktok:111");
    }

    #[test]
    fn a_full_url_resolves_through_posted_to() {
        let state = state_with(json!({
            "posted_to": { "youtube": { "id": "abc123XYZ", "url": "https://youtube.com/shorts/abc123XYZ" } }
        }));
        let (id, _) =
            resolve_record(&state, "https://youtube.com/shorts/abc123XYZ").expect("the record");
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
