//! `xpst_publish_job` — the unified publish job over MCP.
//!
//! One tool, four actions (`create`, `status`, `list`, `cancel`), one document.
//! The payload builders live in `xpst_surface::publish_job` because the CLI and
//! the HTTP route serve the same documents and `xpst-cli` depends on this crate,
//! so the MCP module is only the projection: the argument shape, the clock, and
//! the error document.
//!
//! Two behaviours worth stating:
//!
//! * **A create that publishes nowhere is an `isError` result carrying every
//!   refusal**, not an empty job. An agent that gets a job id back can rely on it
//!   being publishable.
//! * **The clock is read once, here.** The job model never reads the wall clock,
//!   so a test can pin time by calling the surface builder directly; this module
//!   is the one place that turns "now" into a number.
//!
//! Nothing here publishes, uploads or opens a socket: every action is a local
//! document read or write under the profile directory.

use serde_json::{json, Value};

use xpst_surface::publish_job::{self, JobContext, JobFailure};

use crate::error::ToolError;

use super::ToolContext;

/// The tool's action list, for the schema and the error sentence.
pub const ACTIONS: [&str; 4] = publish_job::ACTIONS;

/// Dispatch one call.
pub fn run(ctx: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|action| !action.is_empty())
        .unwrap_or("status");

    // The action is checked before the config is loaded: an unknown action is a
    // caller error, and reporting it as a broken config would send the caller
    // looking in the wrong place.
    if !ACTIONS.contains(&action) {
        return Err(ToolError::Reported {
            message: format!(
                "`{action}` is not a publish-job action; choose one of {}",
                ACTIONS.join(", ")
            ),
        });
    }

    let view = ctx.config()?;
    let config_dir = ctx.paths.config_dir().to_path_buf();
    let context = JobContext {
        config_dir: &config_dir,
        view,
        now_ms: now_ms(),
    };

    let result = match action {
        "create" => publish_job::create(&context, arguments),
        "status" => publish_job::status(&context, arguments),
        "list" => publish_job::list(&context, arguments),
        "cancel" => publish_job::cancel(&context, arguments),
        // Unreachable: the list above is the same constant the check used.
        other => Err(JobFailure::new(
            "JOB_REQUEST_INVALID",
            format!("`{other}` is not a publish-job action"),
        )),
    };

    result.map_err(failure_to_error)
}

/// A job failure becomes the tool's own error document, served bare (no
/// `Error: ` prefix) because the payload is a document an agent parses.
fn failure_to_error(failure: JobFailure) -> ToolError {
    ToolError::Reported {
        message: failure.to_payload().to_string(),
    }
}

/// Milliseconds since the Unix epoch, from the system clock.
///
/// A clock before the epoch is clamped to zero rather than panicking: a job
/// stamped `0` is obviously wrong and harmless, while a panic inside a tool call
/// is a dead server.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// The tool's schema, kept next to the handler so the two cannot drift.
#[must_use]
pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "confirm": {
                "type": "boolean",
                "description": "Required true when XPST_MCP_REQUIRE_CONFIRM is set",
                "default": false,
            },
            "action": {
                "type": "string",
                "enum": ACTIONS,
                "description": "create a job, read one by id, list the queue, or cancel one",
                "default": "status",
            },
            "job_id": {
                "type": "string",
                "description": "The job id (required for status and cancel)",
            },
            "state": {
                "type": "string",
                "enum": ["queued", "scheduled", "publishing", "published", "failed", "cancelled"],
                "description": "Optional state filter for action=list",
            },
            "content": {
                "type": "object",
                "description": "What to publish (required for action=create)",
                "properties": {
                    "content_type": {
                        "type": "string",
                        "enum": ["video", "image", "carousel", "text"],
                    },
                    "caption": {"type": "string"},
                    "media": {
                        "type": "array",
                        "items": {
                            "oneOf": [
                                {"type": "string"},
                                {
                                    "type": "object",
                                    "properties": {
                                        "kind": {"type": "string", "enum": ["local", "public_url"]},
                                        "path": {"type": "string"},
                                        "url": {"type": "string"},
                                    },
                                },
                            ],
                        },
                    },
                },
                "required": ["content_type"],
                "additionalProperties": false,
            },
            "targets": {
                "type": "array",
                "description": "Destinations to publish to (required for action=create)",
                "items": {
                    "oneOf": [
                        {"type": "string", "enum": publish_job::destination_names()},
                        {
                            "type": "object",
                            "properties": {
                                "destination": {"type": "string", "enum": publish_job::destination_names()},
                                "caption": {"type": "string"},
                                "visibility": {"type": "string", "enum": ["public", "unlisted", "private"]},
                            },
                            "required": ["destination"],
                            "additionalProperties": false,
                        },
                    ],
                },
            },
            "schedule": {
                "description": "now (default), next_free_slot, or {mode: at, at_ms: <epoch ms>}",
                "oneOf": [
                    {"type": "string", "enum": ["now", "next_free_slot"]},
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"type": "string", "enum": ["now", "at", "next_free_slot"]},
                            "at_ms": {"type": "integer"},
                        },
                        "required": ["mode"],
                        "additionalProperties": false,
                    },
                ],
            },
        },
        "required": ["action"],
        "additionalProperties": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_forbids_unknown_arguments() {
        let schema = schema();
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(schema["type"], json!("object"));
    }

    #[test]
    fn the_schema_actions_are_the_handler_actions() {
        assert_eq!(schema()["properties"]["action"]["enum"], json!(ACTIONS));
    }

    #[test]
    fn an_unknown_action_is_a_reported_error() {
        let ctx = ToolContext::new(crate::store::StorePaths::at("/nonexistent-xpst-profile"));
        let err = run(&ctx, &json!({"action": "explode"})).unwrap_err();
        match err {
            ToolError::Reported { message } => assert!(message.contains("explode")),
            other => panic!("expected a reported error, got {other:?}"),
        }
    }
}
