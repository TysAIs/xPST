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
//! **What is ported and what is not.** Everything, as of C10b: the record
//! resolution (shared with the other surfaces through
//! `xpst_state::resolve_record`, anchored matching only), the guard, the dry
//! run, the refusal documents, and the per-provider delete call itself —
//! built from the credential store by
//! `xpst_publish::live::build_live_deleter` and settled through the shared
//! `xpst_publish::delete` orchestration, so the platform outcome and the
//! local outcome are reported separately. A destination with no credential
//! reports `DELETE_NOT_CONFIGURED` and its local record is left untouched —
//! a delete that did not happen must not look like one that did.
//!
//! **Confirmation.** A live delete needs the explicit confirmation flag the
//! shipped command already declares, `--yes`/`-y` ("Skip confirmation"),
//! unless `--dry-run`. This surface has no interactive prompt to fall back
//! on, so without the flag the delete is refused with
//! `DELETE_CONFIRMATION_REQUIRED` before any adapter is built.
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
    let confirmed = leaf.is_some_and(|m| flag(m, "opt:yes"));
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
    let resolved = xpst_state::resolve_record(&state, &video_id);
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

    // ── The confirmation flag ──────────────────────────────────────────
    //
    // LiveGuard said the deployment may touch the platforms; the operator
    // still has to confirm THIS delete (`--yes`), unless it is a dry run.
    if let Some(message) = xpst_publish::confirmation_refusal(confirmed, dry_run) {
        if json_mode {
            let _ = write_python_json_value(
                out,
                &json!({
                    "ok": false,
                    "status": "refused",
                    "error": { "code": xpst_publish::DELETE_CONFIRMATION_REQUIRED, "message": message },
                    "blockers": [message],
                    "exit_code": exit::GENERAL,
                }),
            );
        } else if !quiet {
            let _ = xpst_surface::wrap::print_error(out, "Error: ", message);
        }
        return exit::GENERAL;
    }

    // ── The live delete ────────────────────────────────────────────────────
    //
    // Per destination: build the adapter from the credential store, call
    // the provider delete, settle the local record through the shared
    // orchestration. Platform outcome and local outcome are separate keys
    // in every row, exactly as the C10 contract requires.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = write_text(
                err,
                &format!("xpst delete: cannot start the runtime: {error}"),
            );
            return exit::GENERAL;
        }
    };
    let live = runtime.block_on(run_live_delete(
        &view,
        &config_dir,
        &record_id,
        &record,
        &requested,
        soft,
        &visibility,
    ));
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
        "exit_code": if ok { exit::SUCCESS } else { exit::GENERAL },
    });
    if json_mode {
        let _ = write_python_json_value(out, &payload);
    } else if !quiet {
        let _ = write_text(
            out,
            &format!(
                "{} {record_id}: deleted [{}], soft-hidden [{}], pending [{}], unsupported [{}], refused [{}]\n",
                if ok { "Deleted" } else { "Delete finished with failures on" },
                live.deleted.join(", "),
                live.soft_hidden.join(", "),
                live.pending.join(", "),
                live.unsupported.join(", "),
                live.refused.join(", "),
            ),
        );
    }
    if ok {
        exit::SUCCESS
    } else {
        exit::GENERAL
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

/// The live half of `xpst delete`, async because the adapters are.
async fn run_live_delete(
    view: &xpst_surface::config_view::ConfigView,
    config_dir: &std::path::Path,
    record_id: &str,
    record: &Value,
    requested: &[String],
    soft: bool,
    visibility: &str,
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
            let target = if visibility.is_empty() {
                "private"
            } else {
                visibility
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
            "posted_to": { "youtube": { "id": "abc123XYZ", "url": "https://youtube.com/shorts/abc123XYZ" } }
        }));
        let (id, _) = xpst_state::resolve_record(&state, "abc123XYZ").expect("the record");
        assert_eq!(id, "tiktok:111");
    }

    #[test]
    fn a_full_url_resolves_through_posted_to() {
        let state = state_with(json!({
            "posted_to": { "youtube": { "id": "abc123XYZ", "url": "https://youtube.com/shorts/abc123XYZ" } }
        }));
        let (id, _) = xpst_state::resolve_record(&state, "https://youtube.com/shorts/abc123XYZ")
            .expect("the record");
        assert_eq!(id, "tiktok:111");
    }

    #[test]
    fn a_substring_of_a_post_id_resolves_to_nothing() {
        // The dedupe regression (C10b): the surfaces' old private copies
        // matched with `wanted.ends_with(&id)`, so a substring of a recorded
        // id resolved to the record. The shared anchored resolution must not.
        let state = state_with(json!({
            "posted_to": { "youtube": { "id": "abc123XYZ", "url": "https://youtube.com/shorts/abc123XYZ" } }
        }));
        assert!(xpst_state::resolve_record(&state, "bc123XY").is_none());
        assert!(xpst_state::resolve_record(&state, "abc123").is_none());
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
