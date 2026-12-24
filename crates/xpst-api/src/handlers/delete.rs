//! `POST /api/posts/{video_id}/delete` — remove a published post from its
//! destinations (C10b: the last surface wired to the shared delete
//! orchestration).
//!
//! The same three locks as the CLI and MCP surfaces, in the same order:
//! the LiveGuard (posting pause + `XPST_ALLOW_LIVE_PUBLISH=1`), then the
//! explicit confirmation flag (`confirm: true` in the JSON body — refused
//! without it, the safer reading, since this surface has no interactive
//! prompt), then per destination the credential-to-adapter delete built by
//! `xpst_publish::live::build_live_deleter` and settled through
//! `xpst_publish::delete_and_settle`. Platform outcome and local outcome
//! are separate keys in every row. A `dry_run: true` body contacts nothing
//! and needs neither lock.

use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{json, Value};

use xpst_surface::preflight::Host;

use crate::app::RequestContext;

use super::{api_error, json_response, ok, state_document};

/// Handle the delete route.
///
/// A thin wrapper: the real work runs on a blocking task with its own
/// runtime, because the config view, the preflight host and the state
/// manager are not `Send` — none of them may live inside this handler's
/// future across an await (axum requires `Send` futures). Only owned,
/// `Send` values cross into the task.
pub async fn post_delete(context: &RequestContext<'_>) -> Response {
    let video_id = context.param("video_id").unwrap_or_default().to_owned();
    let body = match context.json_body() {
        Ok(body) => body,
        Err(response) => return response,
    };
    let config_dir = context.state.config_dir().to_path_buf();
    let joined = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime");
        runtime.block_on(post_delete_inner(config_dir, video_id, body))
    })
    .await;
    match joined {
        Ok(response) => response,
        Err(error) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "DELETE_TASK_FAILED",
            format!("the delete task ended without an answer: {error}"),
        ),
    }
}

/// The delete route's real work, run inside the blocking task above.
async fn post_delete_inner(
    config_dir: std::path::PathBuf,
    video_id: String,
    body: Value,
) -> Response {
    let dry_run = body
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let confirmed = body
        .get("confirm")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let soft = body.get("soft").and_then(Value::as_bool).unwrap_or(false);
    let visibility = body
        .get("visibility")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let platform = body
        .get("platform")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);

    let Some(document) = super::config_document(&config_dir) else {
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "DELETE_NO_CONFIG",
            "no readable config.yaml in the config directory, so no delete can be built",
        );
    };
    let env = |name: &str| std::env::var(name).ok();
    let view = match xpst_surface::config_view::ConfigView::load(document.raw(), &config_dir, &env)
    {
        Ok(view) => view,
        Err(error) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "DELETE_NO_CONFIG",
                format!("the config could not be read, so no delete can be built: {error}"),
            );
        }
    };
    let host = Host::new(&view, &config_dir, &env);

    // ── The live guard: the pause first, then the switch ─────────────────
    let guard = xpst_publish::guard::live_delete_guard_for(&env, dry_run, &host);
    if guard.refusal().is_some() {
        let payload = guard.refusal_payload().unwrap_or_else(|| json!({}));
        return json_response(StatusCode::FORBIDDEN, payload);
    }

    // ── The record ───────────────────────────────────────────────────────
    let state = state_document(&config_dir);
    let Some((record_id, record)) = xpst_state::resolve_record(&state, &video_id) else {
        return api_error(
            StatusCode::NOT_FOUND,
            "VIDEO_NOT_FOUND",
            format!(
                "No record for {video_id:?} in state.json. Pass xPST's internal id, a platform post id, or a full post URL."
            ),
        );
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
        return ok(json!({
            "dry_run": true,
            "video_id": record_id,
            "soft": soft,
            "visibility": if visibility.is_empty() { Value::Null } else { json!(visibility) },
            "destinations": rows,
            "network_calls": false,
        }));
    }

    // ── The confirmation flag ────────────────────────────────────────────
    if let Some(message) = xpst_publish::confirmation_refusal(confirmed, dry_run) {
        return api_error(
            StatusCode::FORBIDDEN,
            xpst_publish::DELETE_CONFIRMATION_REQUIRED,
            message,
        );
    }

    // ── The live delete ──────────────────────────────────────────────────
    let (all_settled, payload) = run_live_delete(
        &view,
        &config_dir,
        &record_id,
        &record,
        &requested,
        soft,
        &visibility,
    )
    .await;
    if all_settled {
        ok(payload)
    } else {
        json_response(StatusCode::CONFLICT, payload)
    }
}

/// The live half of the delete route, async because the adapters are.
#[allow(clippy::too_many_arguments)]
async fn run_live_delete(
    view: &xpst_surface::config_view::ConfigView,
    config_dir: &std::path::Path,
    record_id: &str,
    record: &Value,
    requested: &[String],
    soft: bool,
    visibility: &str,
) -> (bool, Value) {
    let mut rows: Vec<Value> = Vec::new();
    let mut deleted: Vec<String> = Vec::new();
    let mut soft_hidden: Vec<String> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let mut unsupported: Vec<String> = Vec::new();
    let mut refused: Vec<String> = Vec::new();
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
                        rows.push(json!({
                    "platform": name,
                    "outcome": "refused",
                    "local_outcome": "untouched",
                    "message": format!("the local state could not be opened, so nothing was deleted: {error}"),
                    "code": "DELETE_STATE_UNAVAILABLE",
                }));
                        refused.push(name.clone());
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
                    rows.push(json!({
                        "platform": name,
                        "outcome": "soft_hidden",
                        "local_outcome": "soft_hidden",
                        "message": format!("{record_id} was unpublished on {name} (visibility {target}); the platform post itself was not deleted."),
                    }));
                    soft_hidden.push(name.clone());
                }
                _ => {
                    rows.push(json!({
                        "platform": name,
                        "outcome": "refused",
                        "local_outcome": "untouched",
                        "message": format!("no live {name} entry on {record_id} to unpublish."),
                        "code": "DELETE_NO_RECORD",
                    }));
                    refused.push(name.clone());
                }
            }
            continue;
        }
        let post_id = xpst_state::PostEntry::value_post_id(&entry);
        if post_id.is_empty() {
            rows.push(json!({
                "platform": name,
                "outcome": "refused",
                "local_outcome": "untouched",
                "message": format!("the record for {record_id} carries no {name} post id, so there is nothing to ask {name} to delete."),
                "code": "DELETE_NO_RECORD",
            }));
            refused.push(name.clone());
            continue;
        }
        let Some(deleter) = xpst_publish::live::build_live_deleter(view, config_dir, name) else {
            rows.push(json!({
                "platform": name,
                "outcome": "unsupported",
                "local_outcome": "untouched",
                "message": format!("no credential is configured for {name}, so no delete was attempted and the local record is unchanged."),
                "code": xpst_publish::DELETE_NOT_CONFIGURED,
            }));
            unsupported.push(name.clone());
            continue;
        };
        if manager.is_none() {
            match xpst_state::StateManager::open(config_dir) {
                Ok(opened) => manager = Some(opened),
                Err(error) => {
                    rows.push(json!({
                    "platform": name,
                    "outcome": "refused",
                    "local_outcome": "untouched",
                    "message": format!("the local state could not be opened, so nothing was deleted: {error}"),
                    "code": "DELETE_STATE_UNAVAILABLE",
                }));
                    refused.push(name.clone());
                    continue;
                }
            }
        }
        // Two steps, not `delete_and_settle`: the platform call first, the
        // local settle after it returns.
        let outcome = deleter.delete_post(&post_id).await;
        match xpst_publish::settle_local(
            manager.as_mut().expect("manager opened above"),
            record_id,
            name,
            &outcome,
        ) {
            Ok(local) => {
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
                rows.push(json!({
                    "platform": name,
                    "outcome": outcome.word(),
                    "local_outcome": local.word(),
                    "message": message,
                }));
                match &outcome {
                    CanonicalDeleteOutcome::Deleted { .. } => deleted.push(name.clone()),
                    CanonicalDeleteOutcome::Unconfirmed { .. } => pending.push(name.clone()),
                    CanonicalDeleteOutcome::Refused {
                        reason: DeleteRefusal::UnsupportedByPlatform,
                        ..
                    } => unsupported.push(name.clone()),
                    CanonicalDeleteOutcome::Refused { .. } => refused.push(name.clone()),
                }
            }
            Err(error) => {
                rows.push(json!({
                    "platform": name,
                    "outcome": "pending",
                    "local_outcome": "untouched",
                    "message": format!("the local record could not be settled for {name}: {error}"),
                    "code": "DELETE_STATE_ERROR",
                }));
                pending.push(name.clone());
            }
        }
    }
    let settled = deleted.len() + soft_hidden.len();
    let all_settled = settled == requested.len();
    (
        all_settled,
        json!({
            "ok": all_settled,
            "video_id": record_id,
            "soft": soft,
            "destinations": rows,
            "deleted": deleted,
            "soft_hidden": soft_hidden,
            "pending": pending,
            "unsupported": unsupported,
            "refused": refused,
        }),
    )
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
